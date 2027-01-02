import Foundation
import Security

enum OwnerTokenLookup: Sendable, Equatable {
    case absent
    case present(String)
    case failed
}

struct IssueIntakeFailure: LocalizedError, Equatable {
    enum Reason: Equatable {
        case expiredChallenge, invalidChallenge, invalidReport, unauthorized, credentialError, pending, conflict, tooLarge
        case unsupportedMediaType, rateLimited, duplicateReport, deliveryFailed, unavailable
        case network, unexpectedResponse, retryWindowExpired
    }

    let reason: Reason
    let retryAt: Date?

    init(_ reason: Reason, retryAt: Date? = nil) {
        self.reason = reason
        self.retryAt = retryAt
    }

    var errorDescription: String? {
        switch reason {
        case .expiredChallenge, .invalidChallenge:
            "CatGuard couldn’t complete the submission challenge. Try sending again."
        case .invalidReport:
            "The reporting service rejected the report. Check the fields and try again."
        case .unauthorized:
            "The local reporter token was rejected by the reporting service."
        case .credentialError:
            "Could not read the local reporter token from macOS Keychain."
        case .pending:
            "Your previous submission is still being delivered. Retry when the wait ends."
        case .conflict:
            "This report ID is already in use with different details. You can copy this report or edit it to send a separate report."
        case .tooLarge:
            "This report exceeds the size limit. Shorten the description or turn off diagnostics before retrying."
        case .unsupportedMediaType:
            "The reporting service couldn’t read CatGuard’s report format. You can copy the report and use GitHub Issues."
        case .rateLimited:
            "The reporting service received too many requests. Try again after the wait."
        case .duplicateReport:
            "An identical report was recently submitted or is still being delivered."
        case .deliveryFailed:
            "The reporting service couldn’t deliver your report. Retry when the wait ends."
        case .unavailable:
            "The reporting service is temporarily unavailable. Try again later."
        case .network:
            "CatGuard couldn’t reach the reporting service. Check your connection and try again."
        case .unexpectedResponse:
            "CatGuard received an unexpected reply from the reporting service. Try again later."
        case .retryWindowExpired:
            "The outcome of the previous submission is unknown. Use Copy Report or GitHub Issues to follow up."
        }
    }

    fileprivate init(status: Int, code: String?, retryAt: Date?, now: Date) {
        let reason: Reason
        switch (status, code) {
        case (400, "invalid_challenge"): reason = .invalidChallenge
        case (400, _): reason = .invalidReport
        case (401, _): reason = .unauthorized
        case (409, "report_pending"): reason = .pending
        case (409, "report_id_conflict"): reason = .conflict
        case (413, _): reason = .tooLarge
        case (415, _): reason = .unsupportedMediaType
        case (429, "duplicate_report"): reason = .duplicateReport
        case (429, _): reason = .rateLimited
        case (502, _): reason = .deliveryFailed
        case (503, _): reason = .unavailable
        default: reason = .unexpectedResponse
        }
        let defaultDelay: TimeInterval? = switch reason {
        case .pending, .deliveryFailed: 30
        case .rateLimited: 60
        default: nil
        }
        self.init(reason, retryAt: retryAt ?? defaultDelay.map { now.addingTimeInterval($0) })
    }
}

struct IssueIntakeClient: Sendable {
    private static let baseURL = URL(string: "https://issue-intake.firefungames.workers.dev")!
    private static let ownerTokenService = "com.firefungames.issue-intake"
    private static let ownerTokenAccount = "owner-token"
    // The intake protocol issues five-minute challenges. Leave a margin when the server clock is unavailable.
    private static let challengeLifetime: TimeInterval = 300
    private static let fallbackChallengeLifetime: TimeInterval = 270

    private let send: @Sendable (URLRequest) async throws -> (Data, URLResponse)
    private let now: @Sendable () -> Date
    private let ownerToken: @Sendable () async -> OwnerTokenLookup

    init(
        send: @escaping @Sendable (URLRequest) async throws -> (Data, URLResponse),
        now: @escaping @Sendable () -> Date = { Date() },
        ownerToken: @escaping @Sendable () async -> OwnerTokenLookup = { .absent }
    ) {
        self.send = send
        self.now = now
        self.ownerToken = ownerToken
    }

    /// A session retains its delegate until invalidated, so every client shares
    /// one app-lifetime session instead of leaking one per `live()` call.
    private static let liveSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.httpCookieStorage = nil
        configuration.urlCredentialStorage = nil
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 30
        configuration.timeoutIntervalForResource = 45
        return URLSession(configuration: configuration, delegate: NoRedirects(), delegateQueue: nil)
    }()

    static func live() -> Self {
        Self(
            send: { request in try await liveSession.data(for: request) },
            ownerToken: Self.readOwnerToken
        )
    }

    func submit(
        _ report: IssueReport,
        willPost: @MainActor @Sendable (Date) throws -> Void = { _ in }
    ) async throws {
        // Catch a body that cannot fit even without a challenge before using a token.
        _ = try report.body(token: "", nonce: "")
        var refreshedExpiredChallenge = false
        var retriedInvalidChallenge = false

        while true {
            try Task.checkCancellation()
            do {
                let (challenge, deadline) = try await fetchChallenge()
                let nonce = try await IssueProofOfWork.solve(
                    token: challenge.token, difficulty: challenge.difficulty, deadline: deadline, now: now
                )
                let body = try report.body(token: challenge.token, nonce: nonce)
                let postTime = now()
                guard postTime < deadline else { throw IssueIntakeFailure(.expiredChallenge) }
                try Task.checkCancellation()
                try await willPost(postTime)
                try Task.checkCancellation()
                guard now() < deadline else { throw IssueIntakeFailure(.expiredChallenge) }
                try await post(reportID: report.id, body: body)
                return
            } catch let failure as IssueIntakeFailure {
                switch failure.reason {
                case .expiredChallenge where !refreshedExpiredChallenge:
                    refreshedExpiredChallenge = true
                case .invalidChallenge
                    where !retriedInvalidChallenge && (failure.retryAt ?? .distantPast) <= now():
                    retriedInvalidChallenge = true
                default:
                    throw failure
                }
            }
        }
    }

    private func fetchChallenge() async throws -> (Challenge, deadline: Date) {
        let request = URLRequest(url: Self.baseURL.appending(path: "/v1/challenge"))
        let (data, response) = try await response(for: request)
        guard response.statusCode == 200 else { throw failure(data, response) }
        let receivedAt = now()

        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom { decoder in
            let value = try decoder.singleValueContainer().decode(String.self)
            let formatter = ISO8601DateFormatter()
            formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            if let date = formatter.date(from: value) { return date }
            formatter.formatOptions = [.withInternetDateTime]
            guard let date = formatter.date(from: value) else {
                throw IssueIntakeFailure(.unexpectedResponse)
            }
            return date
        }
        guard let challenge = try? decoder.decode(Challenge.self, from: data),
            !challenge.token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
            (0...24).contains(challenge.difficulty)
        else { throw IssueIntakeFailure(.unexpectedResponse) }

        let serverDate = Self.httpDate(response.value(forHTTPHeaderField: "Date"))
        let lifetime = serverDate.map {
            min(max(0, challenge.expiresAt.timeIntervalSince($0)), Self.challengeLifetime)
        } ?? Self.fallbackChallengeLifetime
        return (challenge, receivedAt.addingTimeInterval(lifetime))
    }

    private func post(reportID: UUID, body: Data) async throws {
        var request = URLRequest(url: Self.baseURL.appending(path: "/v1/reports"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if request.url?.scheme == "https",
           request.url?.host == Self.baseURL.host {
            switch await ownerToken() {
            case .absent:
                break
            case .present(let raw):
                guard let token = Self.validatedToken(raw) else { throw IssueIntakeFailure(.credentialError) }
                request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
            case .failed:
                throw IssueIntakeFailure(.credentialError)
            }
        }
        request.httpBody = body
        let (data, response) = try await response(for: request)
        guard response.statusCode == 201 || response.statusCode == 200 else {
            throw failure(data, response)
        }
        guard let receipt = try? JSONDecoder().decode(Receipt.self, from: data),
            receipt.ok, receipt.reportId.lowercased() == reportID.uuidString.lowercased(),
            response.statusCode != 200 || receipt.duplicate == true
        else { throw IssueIntakeFailure(.unexpectedResponse) }
    }

    private func response(for request: URLRequest) async throws -> (Data, HTTPURLResponse) {
        let result: (Data, URLResponse)
        do {
            result = try await send(request)
        } catch {
            if Task.isCancelled || error is CancellationError { throw CancellationError() }
            throw IssueIntakeFailure(.network)
        }
        guard let response = result.1 as? HTTPURLResponse else {
            throw IssueIntakeFailure(.unexpectedResponse)
        }
        return (result.0, response)
    }

    private func failure(_ data: Data, _ response: HTTPURLResponse) -> IssueIntakeFailure {
        let error = try? JSONDecoder().decode(Problem.self, from: data)
        let receivedAt = now()
        let retryAt = retryDate(response.value(forHTTPHeaderField: "Retry-After"), receivedAt: receivedAt)
            ?? error?.retryAfterSeconds.flatMap { $0 >= 0 ? receivedAt.addingTimeInterval(Double($0)) : nil }
        return IssueIntakeFailure(status: response.statusCode, code: error?.error, retryAt: retryAt, now: receivedAt)
    }

    private func retryDate(_ header: String?, receivedAt: Date) -> Date? {
        guard let header else { return nil }
        let value = header.trimmingCharacters(in: .whitespaces)
        if let seconds = Int(value), seconds >= 0 {
            return receivedAt.addingTimeInterval(Double(seconds))
        }
        return Self.httpDate(value)
    }

    private static func httpDate(_ header: String?) -> Date? {
        guard let header else { return nil }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = "EEE, dd MMM yyyy HH:mm:ss 'GMT'"
        return formatter.date(from: header.trimmingCharacters(in: .whitespaces))
    }

    private struct Challenge: Decodable {
        let token: String
        let difficulty: Int
        let expiresAt: Date
    }

    private struct Receipt: Decodable {
        let ok: Bool
        let reportId: String
        let duplicate: Bool?
    }

    private struct Problem: Decodable {
        let error: String
        let retryAfterSeconds: Int?
    }

    private final class NoRedirects: NSObject, URLSessionTaskDelegate {
        func urlSession(
            _ session: URLSession, task: URLSessionTask,
            willPerformHTTPRedirection response: HTTPURLResponse,
            newRequest request: URLRequest,
            completionHandler: @escaping @Sendable (URLRequest?) -> Void
        ) {
            completionHandler(nil)
        }
    }

    static func validatedToken(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .newlines)
        guard !trimmed.isEmpty,
              trimmed.unicodeScalars.allSatisfy({ $0.value >= 0x21 && $0.value <= 0x7E }) else { return nil }
        return trimmed
    }

    private static func readOwnerToken() async -> OwnerTokenLookup {
        await Task.detached(priority: .utility) { readOwnerTokenSync() }.value
    }

    private static func readOwnerTokenSync() -> OwnerTokenLookup {
        let existsQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: ownerTokenService,
            kSecAttrAccount as String: ownerTokenAccount,
            kSecReturnAttributes as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var attrOut: CFTypeRef?
        let existsStatus = SecItemCopyMatching(existsQuery as CFDictionary, &attrOut)
        if existsStatus == errSecItemNotFound { return .absent }
        guard existsStatus == errSecSuccess else { return .failed }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/security")
        process.arguments = ["find-generic-password", "-s", ownerTokenService, "-a", ownerTokenAccount, "-w"]
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        let done = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in done.signal() }
        do { try process.run() } catch { return .failed }
        if done.wait(timeout: .now() + .seconds(3)) == .timedOut {
            process.terminate()
            return .failed
        }
        if process.terminationStatus == 44 { return .absent }
        guard process.terminationStatus == 0,
              let text = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8),
              let token = validatedToken(text) else {
            return .failed
        }
        return .present(token)
    }
}
