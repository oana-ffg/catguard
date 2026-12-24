import Foundation
import OSLog

/// Sends HMAC-SHA256 signed outgoing webhooks with per-target desired/acknowledged
/// tracking, leased `on` refreshes (300s TTL refreshed every 120s), bounded retries,
/// and best-effort `off` cleanup on target removal, disable, or app shutdown.
actor WebhookDispatcher {
    struct TargetDelivery: Equatable, Sendable {
        let id: UUID
        let name: String
        let baseURL: String
        let sourceID: String
        let secret: String
    }

    private struct TargetState {
        var delivery: TargetDelivery
        var desiredActive: Bool
        /// True from the moment an `on` delivery begins until an `off` is acknowledged.
        /// Guarantees that a lost or slow `on` response never skips sending `off`.
        var mayHoldLease: Bool
        var task: Task<Void, Never>?
    }

    private static let retryDelays: [Duration] = [.seconds(2), .seconds(5), .seconds(15)]
    private static let refreshInterval: Duration = .seconds(Int64(WebhookGuardRequest.defaultLeaseRefreshInterval))
    private static let shutdownTimeoutSeconds: TimeInterval = 1.5

    private let logger = Logger(subsystem: "com.firefungames.catguard", category: "WebhookClient")
    private let onTargetStatus: @Sendable (UUID, String?) -> Void
    private var states: [UUID: TargetState] = [:]
    private var isShutDown = false

    private static let session: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.httpCookieStorage = nil
        configuration.urlCredentialStorage = nil
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = 5
        configuration.timeoutIntervalForResource = 10
        return URLSession(configuration: configuration, delegate: NoRedirects(), delegateQueue: nil)
    }()

    private static let shutdownSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.httpShouldSetCookies = false
        configuration.httpCookieStorage = nil
        configuration.urlCredentialStorage = nil
        configuration.urlCache = nil
        configuration.timeoutIntervalForRequest = shutdownTimeoutSeconds
        configuration.timeoutIntervalForResource = shutdownTimeoutSeconds
        return URLSession(configuration: configuration, delegate: NoRedirects(), delegateQueue: nil)
    }()

    init(onTargetStatus: @escaping @Sendable (UUID, String?) -> Void) {
        self.onTargetStatus = onTargetStatus
    }

    /// Reconciles all active targets with the current desired local guard state.
    /// Any target removed or disabled while previously sent `on` receives a cleanup `off`.
    func reconcile(active: Bool, enabledTargets: [TargetDelivery]) {
        guard !isShutDown else { return }
        let nextByID = Dictionary(uniqueKeysWithValues: enabledTargets.map { ($0.id, $0) })

        // Targets that were removed or disabled: cancel pending work and send `off` if needed.
        for (id, existing) in states where nextByID[id] == nil {
            existing.task?.cancel()
            states.removeValue(forKey: id)
            onTargetStatus(id, nil)
            if existing.mayHoldLease {
                let delivery = existing.delivery
                Task { [weak self] in
                    await self?.sendOnce(action: .off, target: delivery, session: Self.session)
                }
            }
        }

        for target in enabledTargets {
            if var existing = states[target.id] {
                let configChanged = existing.delivery != target
                let desiredChanged = existing.desiredActive != active
                existing.delivery = target
                existing.desiredActive = active

                if configChanged || desiredChanged || (existing.task == nil && (active || existing.mayHoldLease)) {
                    existing.task?.cancel()
                    if active || existing.mayHoldLease {
                        if active { existing.mayHoldLease = true }
                        existing.task = makeWorkerTask(for: target, active: active)
                    } else {
                        existing.task = nil
                    }
                }
                states[target.id] = existing
            } else {
                var newState = TargetState(
                    delivery: target,
                    desiredActive: active,
                    mayHoldLease: active,
                    task: nil
                )
                if active {
                    newState.task = makeWorkerTask(for: target, active: true)
                }
                states[target.id] = newState
            }
        }
    }

    /// Best-effort bounded `off` to any peers that may hold an active lease before quitting.
    func shutdown() async {
        isShutDown = true
        var activeDeliveries: [TargetDelivery] = []
        for state in states.values {
            state.task?.cancel()
            if state.mayHoldLease {
                activeDeliveries.append(state.delivery)
            }
        }
        states.removeAll()

        guard !activeDeliveries.isEmpty else { return }
        await withTaskGroup(of: Void.self) { group in
            for target in activeDeliveries {
                group.addTask { [weak self] in
                    await self?.sendOnce(action: .off, target: target, session: Self.shutdownSession)
                }
            }
        }
    }

    static func testConnection(baseURL: String, secret: String) async throws -> WebhookStatusResponse {
        guard !secret.isEmpty else {
            throw ClientError.missingSecret
        }
        guard let url = WebhookURLValidator.endpointURL(baseURL: baseURL, path: "/v1/status") else {
            throw ClientError.invalidURL
        }
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        for (key, value) in WebhookAuth.signedHeaders(
            method: "GET",
            path: "/v1/status",
            body: Data(),
            secret: secret
        ) {
            request.setValue(value, forHTTPHeaderField: key)
        }
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw ClientError.unexpectedResponse
        }
        guard http.statusCode == 200 else {
            let apiError = (try? JSONDecoder().decode(WebhookErrorResponse.self, from: data))?.error
            throw ClientError.httpError(statusCode: http.statusCode, apiError: apiError)
        }
        return try JSONDecoder().decode(WebhookStatusResponse.self, from: data)
    }

    private func makeWorkerTask(for target: TargetDelivery, active: Bool) -> Task<Void, Never> {
        Task { [weak self] in
            await self?.runDeliveryLoop(target: target, active: active)
        }
    }

    private enum DeliveryResult {
        case delivered
        case retryLater
        case permanentFailure
    }

    private func runDeliveryLoop(target: TargetDelivery, active: Bool) async {
        let action: WebhookAction = active ? .on : .off
        while !Task.isCancelled {
            let result = await deliverWithRetry(action: action, target: target)
            if Task.isCancelled { return }
            switch result {
            case .delivered:
                markAcknowledged(id: target.id, active: active)
                onTargetStatus(target.id, nil)
                guard active else {
                    clearTask(id: target.id)
                    return
                }
                // Lease refresh keeps peers in sync while active without breaking bypasses.
                do {
                    try await Task.sleep(for: Self.refreshInterval)
                } catch {
                    return
                }
            case .retryLater:
                // Retry periodically while desired state still needs reconciliation.
                do {
                    try await Task.sleep(for: .seconds(60))
                } catch {
                    return
                }
            case .permanentFailure:
                clearTask(id: target.id)
                return
            }
        }
    }

    private func markAcknowledged(id: UUID, active: Bool) {
        if !active {
            states[id]?.mayHoldLease = false
        }
    }

    private func clearTask(id: UUID) {
        states[id]?.task = nil
    }

    private func deliverWithRetry(action: WebhookAction, target: TargetDelivery) async -> DeliveryResult {
        let maxAttempts = Self.retryDelays.count + 1
        var lastError: String?

        for attempt in 0..<maxAttempts {
            if Task.isCancelled { return .permanentFailure }
            switch await sendOnce(action: action, target: target, session: Self.session) {
            case .success:
                return .delivered
            case .nonRetryable(let message):
                if !Task.isCancelled {
                    logger.error("Outgoing webhook \(target.name, privacy: .public) rejected: \(message, privacy: .public)")
                    onTargetStatus(target.id, "Webhook “\(target.name)” failed: \(message)")
                }
                return .permanentFailure
            case .retryable(let message):
                lastError = message
                if attempt < Self.retryDelays.count {
                    do {
                        try await Task.sleep(for: Self.retryDelays[attempt])
                    } catch {
                        return .permanentFailure
                    }
                }
            }
        }

        if let lastError, !Task.isCancelled {
            logger.error("Outgoing webhook \(target.name, privacy: .public) failed: \(lastError, privacy: .public)")
            onTargetStatus(target.id, "Webhook “\(target.name)” failed: \(lastError)")
        }
        return .retryLater
    }

    private enum SendOutcome {
        case success
        case retryable(String)
        case nonRetryable(String)
    }

    @discardableResult
    private func sendOnce(action: WebhookAction, target: TargetDelivery, session: URLSession) async -> SendOutcome {
        let requestModel = WebhookGuardRequest(
            source: target.sourceID,
            action: action,
            overrideBypass: action == .on ? true : nil,
            ttlSeconds: action == .on ? WebhookGuardRequest.defaultLeaseTTLSeconds : nil
        )
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        guard let body = try? encoder.encode(requestModel),
            let url = WebhookURLValidator.endpointURL(baseURL: target.baseURL, path: "/v1/guard")
        else {
            return .nonRetryable("Invalid URL.")
        }

        do {
            var request = URLRequest(url: url)
            request.httpMethod = "POST"
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = body
            for (key, value) in WebhookAuth.signedHeaders(
                method: "POST",
                path: "/v1/guard",
                body: body,
                secret: target.secret
            ) {
                request.setValue(value, forHTTPHeaderField: key)
            }

            let (data, response) = try await session.data(for: request)
            guard let http = response as? HTTPURLResponse else {
                return .retryable(ClientError.unexpectedResponse.localizedDescription)
            }
            if http.statusCode == 200 {
                return .success
            }
            let apiError = (try? JSONDecoder().decode(WebhookErrorResponse.self, from: data))?.error
            let error = ClientError.httpError(statusCode: http.statusCode, apiError: apiError)
            if (400..<500).contains(http.statusCode) {
                return .nonRetryable(error.localizedDescription)
            }
            return .retryable(error.localizedDescription)
        } catch is CancellationError {
            return .nonRetryable("Cancelled")
        } catch {
            return .retryable(error.localizedDescription)
        }
    }

    enum ClientError: LocalizedError {
        case missingSecret
        case invalidURL
        case unexpectedResponse
        case httpError(statusCode: Int, apiError: String?)

        var errorDescription: String? {
            switch self {
            case .missingSecret:
                "Shared secret is empty."
            case .invalidURL:
                "Enter an https:// URL or a local http:// IP, single-label, or .local host."
            case .unexpectedResponse:
                "Peer returned an unexpected response."
            case .httpError(let code, let apiError):
                if let apiError {
                    "HTTP \(code) (\(apiError))."
                } else {
                    "HTTP \(code)."
                }
            }
        }
    }

    private final class NoRedirects: NSObject, URLSessionTaskDelegate {
        func urlSession(
            _ session: URLSession,
            task: URLSessionTask,
            willPerformHTTPRedirection response: HTTPURLResponse,
            newRequest request: URLRequest,
            completionHandler: @escaping @Sendable (URLRequest?) -> Void
        ) {
            completionHandler(nil)
        }
    }
}
