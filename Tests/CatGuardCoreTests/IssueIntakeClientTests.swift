import Foundation
import os
import Testing

@testable import CatGuardCore

struct IssueIntakeClientTests {
    @Test(arguments: [200, 201])
    func refreshesRejectedChallengeAndAcceptsReceipt(status: Int) async throws {
        let wire = IntakeStub([
            .challenge("old"),
            .problem(400, "invalid_challenge"),
            .challenge("fresh"),
            .receipt(status),
        ])
        let report = try sampleReport()
        try await wire.client().submit(report)

        let requests = await wire.requests
        #expect(requests.compactMap { $0.url?.path } == [
            "/v1/challenge", "/v1/reports", "/v1/challenge", "/v1/reports",
        ])
        #expect(requests.allSatisfy { $0.url?.host == "issue-intake.firefungames.workers.dev" })
        #expect(requests.map(\.httpMethod) == ["GET", "POST", "GET", "POST"])
        let first = try reportPayload(requests[1])
        let second = try reportPayload(requests[3])
        #expect(requests[3].value(forHTTPHeaderField: "Content-Type") == "application/json")
        #expect(first["challengeToken"] as? String == "old")
        #expect(second["challengeToken"] as? String == "fresh")
        #expect(second["challengeNonce"] as? String == "0")
        #expect(first["reportId"] as? String == report.id.uuidString)
        #expect(second["reportId"] as? String == report.id.uuidString)
        #expect(first["message"] as? String == second["message"] as? String)
    }

    @Test func replacesAnExpiredTokenBeforePosting() async throws {
        let wire = IntakeStub([
            .challenge("expired", expiresAt: .distantPast, date: serverDateHeader),
            .challenge("fresh"), .receipt(201),
        ])
        try await wire.client().submit(sampleReport())
        let requests = await wire.requests
        #expect(requests.map(\.httpMethod) == ["GET", "GET", "POST"])
        let posted = try reportPayload(requests[2])
        #expect(posted["challengeToken"] as? String == "fresh")
    }

    @Test(arguments: [-86_400.0, 86_400.0])
    func submitsWithASkewedClock(offset: TimeInterval) async throws {
        let clock = serverDate.addingTimeInterval(offset)
        let wire = IntakeStub([
            .challenge("token", expiresAt: serverDate.addingTimeInterval(300), date: serverDateHeader),
            .receipt(201),
        ])
        try await wire.client(now: { clock }).submit(sampleReport())
        #expect(await wire.requests.map(\.httpMethod) == ["GET", "POST"])
    }

    @Test(arguments: [
        (serverDateHeader as String?, 42.0, 42.0),
        (serverDateHeader as String?, 900.0, 300.0),
        (nil, 900.0, 270.0),
    ], [false, true])
    func honorsLocalDeadline(
        scenario: (date: String?, lifetime: TimeInterval, expected: TimeInterval), atDeadline: Bool
    ) async throws {
        let (date, lifetime, expected) = scenario
        let clock = TestIntakeClock(initial: serverDate.addingTimeInterval(86_400))
        let initialTime = clock.now()
        var replies: [IntakeStub.Reply] = [
            .challenge("first", expiresAt: serverDate.addingTimeInterval(lifetime), date: date),
        ]
        if atDeadline { replies.append(.challenge("fresh")) }
        replies.append(.receipt(201))
        let wire = IntakeStub(replies)
        try await wire.client(now: clock.now).submit(sampleReport()) { postTime in
            if postTime == initialTime { clock.advance(expected - (atDeadline ? 0 : 1)) }
        }
        let requests = await wire.requests
        #expect(requests.map(\.httpMethod) == (atDeadline ? ["GET", "GET", "POST"] : ["GET", "POST"]))
        #expect(try reportPayload(#require(requests.last))["challengeToken"] as? String == (atDeadline ? "fresh" : "first"))
    }

    @Test func acceptsLowercaseReportIDInReceipt() async throws {
        let report = try sampleReport()
        let wire = IntakeStub([.challenge("token"), .receipt(201, reportID: report.id.uuidString.lowercased())])
        try await wire.client().submit(report)
    }

    @Test func retriesInvalidChallengeOnlyOnce() async throws {
        let wire = IntakeStub([
            .challenge("old"), .problem(400, "invalid_challenge"),
            .challenge("fresh"), .problem(400, "invalid_challenge"),
        ])
        let report = try sampleReport()
        await #expect(throws: IssueIntakeFailure(.invalidChallenge)) {
            try await wire.client().submit(report)
        }
        #expect(await wire.requests.count == 4)
    }

    @Test(arguments: [
        (400, "invalid_report", IssueIntakeFailure.Reason.invalidReport),
        (400, "invalid_json", .invalidReport),
        (409, "report_pending", .pending),
        (409, "report_id_conflict", .conflict),
        (413, "body_too_large", .tooLarge),
        (415, "unsupported_media_type", .unsupportedMediaType),
        (429, "rate_limited", .rateLimited),
        (429, "duplicate_report", .duplicateReport),
        (502, "delivery_failed", .deliveryFailed),
        (503, "service_unavailable", .unavailable),
    ])
    func reportsProtocolErrorsWithoutResubmitting(
        status: Int, code: String, reason: IssueIntakeFailure.Reason
    ) async throws {
        let clock = Date()
        let wire = IntakeStub([.challenge("token"), .problem(status, code, retryAfter: "30")])
        let report = try sampleReport()
        await #expect(throws: IssueIntakeFailure(reason, retryAt: clock.addingTimeInterval(30))) {
            try await wire.client(now: { clock }).submit(report)
        }
        #expect(await wire.requests.count == 2)
    }

    @Test func handlesRateLimitDuringChallengeAndUsesRetrySecondsFromJSON() async throws {
        let clock = Date()
        let wire = IntakeStub([.problem(429, "rate_limited", retryAfterSeconds: 42)])
        let report = try sampleReport()
        await #expect(throws: IssueIntakeFailure(.rateLimited, retryAt: clock.addingTimeInterval(42))) {
            try await wire.client(now: { clock }).submit(report)
        }
        let requests = await wire.requests
        #expect(requests.map(\.httpMethod) == ["GET"])
    }

    @Test func parsesRetryAfterHTTPDateBeforeJSONDelay() async throws {
        let wire = IntakeStub([
            .problem(429, "rate_limited", retryAfter: "Thu, 01 Jan 1970 00:00:37 GMT", retryAfterSeconds: 100),
        ])
        let report = try sampleReport()
        await #expect(throws: IssueIntakeFailure(.rateLimited, retryAt: serverDate.addingTimeInterval(37))) {
            try await wire.client(now: { serverDate }).submit(report)
        }
        #expect(await wire.requests.map(\.httpMethod) == ["GET"])
    }

    @Test func rejectsInvalidDifficultyOrMismatchedReceipt() async throws {
        let report = try sampleReport()
        let malformed = IntakeStub([.challenge("token", difficulty: 25)])
        await #expect(throws: IssueIntakeFailure(.unexpectedResponse)) {
            try await malformed.client().submit(report)
        }
        #expect(await malformed.requests.count == 1)

        let wrongReceipt = IntakeStub([.challenge("token"), .receipt(201, reportID: UUID().uuidString)])
        await #expect(throws: IssueIntakeFailure(.unexpectedResponse)) {
            try await wrongReceipt.client().submit(report)
        }
    }

    @Test func checksActualChallengeSizeBeforePosting() async throws {
        let padding = String(repeating: "t", count: 6_000)
        let wire = IntakeStub([.challenge(padding)])
        let report = try sampleReport(diagnostics: String(repeating: "\\", count: 30_000))
        await #expect(throws: IssueIntakeFailure(.tooLarge)) {
            try await wire.client().submit(report)
        }
        #expect(await wire.requests.count == 1)

        let oversized = try sampleReport(diagnostics: String(repeating: "\\", count: 50_000))
        let noRequests = IntakeStub([])
        await #expect(throws: IssueIntakeFailure(.tooLarge)) {
            try await noRequests.client().submit(oversized)
        }
        #expect(await noRequests.requests.isEmpty)
    }
}

@MainActor
struct IssueReportModelTests {
    @Test func preservesDraftAndRespectsCooldownBeforeFetchingFreshChallenge() async throws {
        let clock = TestIntakeClock()
        let wire = IntakeStub([
            .challenge("one"),
            .problem(409, "report_pending", retryAfter: "37"),
            .challenge("two"),
            .receipt(200),
        ])
        let model = makeModel(wire, clock: clock)
        #expect(!model.draft.includeLogs)
        model.draft = IssueReportDraft(summary: "Printer on desk", message: "Tap stopped.", replyTo: "someone@example.org")

        await model.submit()?.value
        #expect(model.showsFallback)
        #expect(model.notice?.contains("still being delivered") == true)
        #expect(model.draft.message == "Tap stopped.")
        #expect(model.draft.replyTo == "someone@example.org")
        #expect(model.submit() == nil)
        #expect(await wire.requests.count == 2)

        clock.advance(36)
        #expect(model.blockingMessage(at: clock.now()) != nil)
        #expect(model.submit() == nil)
        clock.advance(1)
        #expect(model.blockingMessage(at: clock.now()) == nil)
        await model.submit()?.value

        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts.count == 2)
        #expect(posts[0]["reportId"] as? String == posts[1]["reportId"] as? String)
        #expect(posts[0]["challengeToken"] as? String != posts[1]["challengeToken"] as? String)
        #expect(model.submittedID?.uuidString == posts[0]["reportId"] as? String)
        model.startNewReport()
        #expect(model.draft.message.isEmpty)
        #expect(!model.draft.includeLogs)
    }

    @Test func keepsRetryIDAndExcludesPrivateFieldsFromCopy() async throws {
        let wire = IntakeStub([.challenge("one"), .offline, .challenge("two"), .receipt(201)])
        let model = makeModel(wire)
        let diagnostics = "Protection: unavailable"
        model.draft = IssueReportDraft(
            summary: "Tap health", message: "Tap stopped.", replyTo: "private@example.org", diagnostics: diagnostics
        )
        let before = model.reportForClipboard()
        #expect(before.contains("Summary: Tap health"))
        #expect(before.contains("Project: catguard"))
        #expect(before.contains("Version: 0.2.0"))
        #expect(before.contains("OS: macOS 26.1.0"))
        #expect(before.contains("Tap stopped."))
        #expect(!before.contains("private@example.org"))
        #expect(!before.contains(diagnostics))

        await model.submit()?.value
        #expect(model.reportForClipboard() == before)
        #expect(model.notice?.contains("Check your connection") == true)
        #expect(model.draft.diagnostics == diagnostics)

        model.draft.diagnostics = nil
        #expect(!model.draft.includeLogs)
        #expect(model.reportForClipboard() != before)
        #expect(!model.canRestorePreviousDetails)
        model.restorePreviousDetails()
        #expect(!model.draft.includeLogs)

        model.draft.diagnostics = "New state"
        #expect(model.canRestorePreviousDetails)
        model.restorePreviousDetails()
        #expect(model.draft.diagnostics == diagnostics)
        #expect(model.reportForClipboard() == before)
        await model.submit()?.value

        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts[0]["reportId"] as? String == posts[1]["reportId"] as? String)
        #expect(posts[1]["logs"] as? String == diagnostics)
    }

    @Test func changedDetailsGetANewIDAndOriginalUncertainAttemptExpires() async throws {
        let clock = TestIntakeClock()
        let wire = IntakeStub([.challenge("one"), .offline, .challenge("two"), .offline])
        let model = makeModel(wire, clock: clock)
        model.draft.message = "First issue."
        await model.submit()?.value
        let firstCopy = model.reportForClipboard()
        model.draft.message = "Another issue."
        #expect(model.submitTitle == "Send as New Report")
        await model.submit()?.value

        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts[0]["reportId"] as? String != posts[1]["reportId"] as? String)
        model.draft.message = "First issue."
        #expect(model.reportForClipboard() == firstCopy)
        clock.advance(23 * 60 * 60)
        #expect(model.blockingMessage(at: clock.now())?.contains("outcome") == true)
        #expect(model.submit() == nil)
        #expect(await wire.requests.count == 4)
    }

    @Test func conflictBlocksOnlyThatPayloadAndAllowsSeparateReport() async throws {
        let wire = IntakeStub([
            .challenge("one"), .problem(409, "report_id_conflict"),
            .challenge("two"), .receipt(201),
        ])
        let model = makeModel(wire)
        model.draft.message = "First issue."
        await model.submit()?.value
        #expect(model.submit() == nil)
        #expect(model.blockingMessage(at: Date())?.contains("already in use") == true)
        model.draft.message = "Another issue."
        #expect(model.blockingMessage(at: Date()) == nil)
        await model.submit()?.value
        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts[0]["reportId"] as? String != posts[1]["reportId"] as? String)
    }

    @Test func inputValidationRunsBeforeNetwork() async {
        let wire = IntakeStub([])
        let model = makeModel(wire)
        model.draft.message = "Tap stopped."
        model.draft.replyTo = "invalid"
        #expect(model.submit() == nil)
        #expect(model.notice?.contains("email address") == true)
        #expect(!model.showsFallback)
        #expect(await wire.requests.isEmpty)
    }

    @Test func invalidInputKeepsFallbackAfterSubmissionFailure() async {
        let wire = IntakeStub([.offline])
        let model = makeModel(wire)
        model.draft.message = "Tap stopped."
        await model.submit()?.value
        #expect(model.showsFallback)

        model.draft.replyTo = "invalid"
        #expect(model.submit() == nil)
        #expect(model.notice?.contains("email address") == true)
        #expect(model.showsFallback)
        #expect(await wire.requests.count == 1)
    }

    @Test(arguments: [
        ("", "macOS 26.1.0", IssueReportValidation.appVersion),
        ("0.2.0", "macOS\n26.1.0", .os),
    ])
    func unavailableAppMetadataOffersFallback(appVersion: String, os: String, error: IssueReportValidation) async {
        let wire = IntakeStub([])
        let model = IssueReportModel(
            context: IssueReportContext(appVersion: appVersion, os: os), client: wire.client()
        )
        model.draft.message = "Tap stopped."

        #expect(model.submit() == nil)
        #expect(model.notice == error.localizedDescription)
        #expect(model.showsFallback)
        #expect(await wire.requests.isEmpty)
    }

    @Test func duplicateBlocksOnlyTheSameDetailsAndOffersNewReport() async throws {
        let clock = TestIntakeClock()
        let wire = IntakeStub([
            .challenge("one"), .problem(429, "duplicate_report", retryAfter: "30"),
            .challenge("two"), .receipt(201),
        ])
        let model = makeModel(wire, clock: clock)
        model.draft.message = "Tap stopped."
        await model.submit()?.value
        #expect(model.isDuplicateReportBlocked(at: clock.now()))
        #expect(model.showsFallback)
        #expect(model.blockingMessage(at: clock.now())?.contains("identical report") == true)
        #expect(model.submit() == nil)
        #expect(await wire.requests.count == 2)

        model.startNewReport()
        #expect(model.draft.message.isEmpty)
        #expect(!model.showsFallback)
        model.draft.message = "Tap stopped."
        #expect(model.isDuplicateReportBlocked(at: clock.now()))
        #expect(model.showsFallback)
        #expect(model.submit() == nil)
        model.draft.message = "Another issue."
        #expect(!model.isDuplicateReportBlocked(at: clock.now()))
        #expect(model.blockingMessage(at: clock.now()) == nil)
        await model.submit()?.value

        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts.count == 2)
        #expect(posts[0]["reportId"] as? String != posts[1]["reportId"] as? String)
    }

    @Test func duplicateCanBeRetriedManuallyAfterCooldown() async throws {
        let clock = TestIntakeClock()
        let wire = IntakeStub([
            .challenge("one"), .problem(429, "duplicate_report", retryAfter: "30"),
            .challenge("two"), .receipt(201),
        ])
        let model = makeModel(wire, clock: clock)
        model.draft.message = "Tap stopped."
        await model.submit()?.value

        #expect(model.availabilityChanges(from: clock.now()).contains(clock.now().addingTimeInterval(30)))
        clock.advance(29)
        #expect(model.isDuplicateReportBlocked(at: clock.now()))
        #expect(model.submit() == nil)
        clock.advance(1)
        #expect(!model.isDuplicateReportBlocked(at: clock.now()))
        #expect(model.blockingMessage(at: clock.now()) == nil)
        #expect(await wire.requests.count == 2)

        await model.submit()?.value
        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts.count == 2)
        #expect(posts[0]["reportId"] as? String == posts[1]["reportId"] as? String)
        #expect(posts[1]["challengeToken"] as? String == "two")
    }

    @Test func cancellingAnInFlightPostPreservesDraftAndRetryID() async throws {
        let (started, signal) = AsyncStream<Void>.makeStream()
        let wire = IntakeStub([.challenge("one"), .waitForCancellation(signal), .challenge("two"), .receipt(201)])
        let model = makeModel(wire)
        model.draft.message = "Tap stopped."

        let task = try #require(model.submit())
        let completion = Task {
            await task.value
            signal.finish()
        }
        var iterator = started.makeAsyncIterator()
        try #require(await iterator.next() != nil)
        model.cancel()
        await completion.value

        #expect(!model.isSubmitting)
        #expect(model.submittedID == nil)
        #expect(model.draft.message == "Tap stopped.")
        #expect(model.notice?.contains("check whether it went through") == true)
        #expect(model.submitTitle == "Retry")
        #expect(await wire.requests.count == 2)
        await model.submit()?.value

        let posts = try await wire.requests.filter { $0.httpMethod == "POST" }.map(reportPayload)
        #expect(posts.count == 2)
        #expect(posts[0]["reportId"] as? String == posts[1]["reportId"] as? String)
    }

    @Test func attachesOwnerBearerTokenOnlyToReportPostAndSurfacesUnauthorized() async throws {
        let wire = IntakeStub([.challenge("tok"), .receipt(201)])
        let authed = wire.client(ownerToken: { .present("catguard_owner_token\n") })
        try await authed.submit(try sampleReport())
        let requests = await wire.requests
        #expect(requests.count == 2)
        #expect(requests[0].value(forHTTPHeaderField: "Authorization") == nil)
        #expect(requests[1].value(forHTTPHeaderField: "Authorization") == "Bearer catguard_owner_token")

        let rejected = IntakeStub([.challenge("tok2"), .problem(401, "unauthorized")])
        let rejectingClient = rejected.client(ownerToken: { .present("revoked_token") })
        await #expect(throws: IssueIntakeFailure(.unauthorized)) {
            try await rejectingClient.submit(try sampleReport())
        }

        let credFailWire = IntakeStub([.challenge("tok3")])
        let credFailClient = credFailWire.client(ownerToken: { .failed })
        await #expect(throws: IssueIntakeFailure(.credentialError)) {
            try await credFailClient.submit(try sampleReport())
        }
        #expect(await credFailWire.requests.map(\.httpMethod) == ["GET"])
        #expect(IssueIntakeClient.validatedToken("bad space") == nil)
    }

    private func makeModel(_ wire: IntakeStub, clock: TestIntakeClock = TestIntakeClock()) -> IssueReportModel {
        IssueReportModel(
            context: reportContext, client: wire.client(now: clock.now), now: clock.now
        )
    }
}

private let reportContext = IssueReportContext(appVersion: "0.2.0", os: "macOS 26.1.0")
private let serverDate = Date(timeIntervalSince1970: 0)
private let serverDateHeader = "Thu, 01 Jan 1970 00:00:00 GMT"

private func sampleReport(diagnostics: String? = nil) throws -> IssueReport {
    let details = try IssueReportDetails(
        draft: IssueReportDraft(message: "Tap stopped.", diagnostics: diagnostics), context: reportContext
    )
    return IssueReport(id: UUID(), details: details)
}

private func reportPayload(_ request: URLRequest) throws -> [String: Any] {
    let data = try #require(request.httpBody)
    return try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
}

private struct TestIntakeClock: Sendable {
    private let time: OSAllocatedUnfairLock<Date>

    init(initial: Date = Date()) {
        time = OSAllocatedUnfairLock(initialState: initial)
    }

    func now() -> Date { time.withLock { $0 } }

    func advance(_ seconds: TimeInterval) {
        time.withLock { $0.addTimeInterval(seconds) }
    }
}

private actor IntakeStub {
    enum Reply {
        case challenge(String, difficulty: Int = 0, expiresAt: Date = .distantFuture, date: String? = nil)
        case problem(Int, String, retryAfter: String? = nil, retryAfterSeconds: Int? = nil)
        case receipt(Int, reportID: String? = nil)
        case offline
        case waitForCancellation(AsyncStream<Void>.Continuation)
    }

    private var replies: [Reply]
    private(set) var requests: [URLRequest] = []

    init(_ replies: [Reply]) {
        self.replies = replies
    }

    nonisolated func client(
        now: @escaping @Sendable () -> Date = { Date() },
        ownerToken: @escaping @Sendable () async -> OwnerTokenLookup = { .absent }
    ) -> IssueIntakeClient {
        IssueIntakeClient(send: { request in try await self.send(request) }, now: now, ownerToken: ownerToken)
    }

    private func send(_ request: URLRequest) async throws -> (Data, URLResponse) {
        requests.append(request)
        try #require(!replies.isEmpty, "Unexpected request: \(request)")
        let status: Int
        let json: [String: Any]
        var headers: [String: String] = [:]
        switch replies.removeFirst() {
        case .challenge(let token, let difficulty, let expiresAt, let date):
            status = 200
            headers["Date"] = date
            let formatter = ISO8601DateFormatter()
            formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
            json = ["token": token, "difficulty": difficulty, "expiresAt": formatter.string(from: expiresAt)]
        case .problem(let code, let error, let retryAfter, let retryAfterSeconds):
            status = code
            headers["Retry-After"] = retryAfter
            var problem: [String: Any] = ["ok": false, "error": error, "message": "Test failure"]
            problem["retryAfterSeconds"] = retryAfterSeconds
            json = problem
        case .receipt(let code, let reportID):
            status = code
            let submitted = try reportPayload(request)
            let id = try #require(reportID ?? submitted["reportId"] as? String)
            var receipt: [String: Any] = ["ok": true, "reportId": id]
            if status == 200 { receipt["duplicate"] = true }
            json = receipt
        case .offline:
            throw URLError(.notConnectedToInternet)
        case .waitForCancellation(let signal):
            signal.yield()
            signal.finish()
            try await Task.sleep(for: .seconds(10))
            Issue.record("The request was not cancelled")
            throw URLError(.timedOut)
        }

        let url = try #require(request.url)
        let response = try #require(HTTPURLResponse(
            url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers
        ))
        return (try JSONSerialization.data(withJSONObject: json), response)
    }
}
