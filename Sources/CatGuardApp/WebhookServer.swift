import Foundation
import Network
import OSLog

/// Lightweight LAN HTTP/1.1 webhook listener using Apple's Network framework.
/// Enforces HMAC-SHA256 authentication, replay protection, strict body limits,
/// per-connection timeouts, and safe same-port restarts waiting for `.cancelled`.
final class WebhookServer: @unchecked Sendable {
    struct SecretSnapshot: Sendable {
        let secret: String?
        let generation: UInt64
    }

    struct Handlers: Sendable {
        let secretProvider: @Sendable () -> SecretSnapshot
        let onGuardRequest: @Sendable (WebhookGuardRequest, UInt64) async -> WebhookGuardResponse?
        let onStatusRequest: @Sendable (UInt64) async -> WebhookStatusResponse?
        let onListenerReady: @Sendable (UInt16) -> Void
        let onListenerError: @Sendable (String) -> Void
    }

    private static let connectionTimeoutSeconds: TimeInterval = 5
    private static let maxConcurrentConnections = 16

    private let handlers: Handlers
    private let queue = DispatchQueue(label: "com.firefungames.catguard.webhook-server")
    private let logger = Logger(subsystem: "com.firefungames.catguard", category: "WebhookServer")
    private var listener: NWListener?
    private var cancellingListeners: [ObjectIdentifier: NWListener] = [:]
    private var activePort: UInt16?
    private var pendingStartPort: UInt16?
    private var replayCache = WebhookReplayCache()
    private var activeConnections: [ObjectIdentifier: NWConnection] = [:]
    private var connectionTimeouts: [ObjectIdentifier: DispatchWorkItem] = [:]

    init(handlers: Handlers) {
        self.handlers = handlers
    }

    /// Starts listening on `port`. No-op if already listening/starting on that exact port.
    /// When changing ports or restarting, waits for any cancelling listener to reach
    /// `.cancelled` before binding so the OS never fails with `EADDRINUSE`.
    func start(port: UInt16) {
        queue.async { [weak self] in
            guard let self else { return }
            if self.listener != nil, self.activePort == port, self.pendingStartPort == nil, self.cancellingListeners.isEmpty {
                return
            }
            if let existing = self.listener {
                self.pendingStartPort = port
                self.cancelListenerOnQueue(existing)
                self.closeAllConnectionsOnQueue()
                return
            }
            if !self.cancellingListeners.isEmpty {
                self.pendingStartPort = port
                return
            }
            self.pendingStartPort = nil
            self.startListenerOnQueue(port: port)
        }
    }

    func stop() {
        queue.sync {
            pendingStartPort = nil
            if let existing = listener {
                cancelListenerOnQueue(existing)
            }
            activePort = nil
            closeAllConnectionsOnQueue()
        }
    }

    private func cancelListenerOnQueue(_ target: NWListener) {
        let key = ObjectIdentifier(target)
        cancellingListeners[key] = target
        if listener === target {
            listener = nil
            activePort = nil
        }
        target.cancel()
    }

    private func startListenerOnQueue(port: UInt16) {
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            handlers.onListenerError("Invalid webhook port \(port).")
            return
        }

        let parameters = NWParameters.tcp
        parameters.allowLocalEndpointReuse = true
        let newListener: NWListener
        do {
            newListener = try NWListener(using: parameters, on: nwPort)
        } catch {
            logger.error("Webhook listener creation failed: \(error.localizedDescription, privacy: .public)")
            handlers.onListenerError("Webhook listener could not start on port \(port): \(error.localizedDescription)")
            return
        }

        listener = newListener
        activePort = port

        newListener.stateUpdateHandler = { [weak self, weak newListener] state in
            guard let self, let newListener else { return }
            switch state {
            case .ready:
                guard self.listener === newListener else { return }
                let boundPort = newListener.port?.rawValue ?? port
                self.activePort = boundPort
                self.logger.notice("Webhook server listening on port \(boundPort, privacy: .public)")
                self.handlers.onListenerReady(boundPort)
            case .failed(let error):
                let wasCurrent = (self.listener === newListener)
                self.cancellingListeners.removeValue(forKey: ObjectIdentifier(newListener))
                if wasCurrent {
                    self.logger.error("Webhook listener failed: \(error.localizedDescription, privacy: .public)")
                    self.listener = nil
                    self.activePort = nil
                    self.closeAllConnectionsOnQueue()
                    self.handlers.onListenerError("Webhook listener failed on port \(port): \(error.localizedDescription)")
                }
                if self.listener == nil, self.cancellingListeners.isEmpty, let nextPort = self.pendingStartPort {
                    self.pendingStartPort = nil
                    self.startListenerOnQueue(port: nextPort)
                }
            case .cancelled:
                self.cancellingListeners.removeValue(forKey: ObjectIdentifier(newListener))
                if self.listener === newListener {
                    self.listener = nil
                    self.activePort = nil
                }
                if self.listener == nil, self.cancellingListeners.isEmpty, let nextPort = self.pendingStartPort {
                    self.pendingStartPort = nil
                    self.startListenerOnQueue(port: nextPort)
                }
            default:
                break
            }
        }

        newListener.newConnectionHandler = { [weak self, weak newListener] connection in
            guard let self, let newListener, self.listener === newListener else {
                connection.cancel()
                return
            }
            self.accept(connection)
        }

        newListener.start(queue: queue)
    }

    private func closeAllConnectionsOnQueue() {
        for timeout in connectionTimeouts.values {
            timeout.cancel()
        }
        connectionTimeouts.removeAll()
        for connection in activeConnections.values {
            connection.cancel()
        }
        activeConnections.removeAll()
    }

    private func accept(_ connection: NWConnection) {
        let key = ObjectIdentifier(connection)
        if activeConnections.count >= Self.maxConcurrentConnections {
            connection.cancel()
            return
        }
        activeConnections[key] = connection

        let timeoutWork = DispatchWorkItem { [weak self, weak connection] in
            guard let self, let connection else { return }
            self.close(connection)
        }
        connectionTimeouts[key] = timeoutWork
        queue.asyncAfter(deadline: .now() + Self.connectionTimeoutSeconds, execute: timeoutWork)

        connection.stateUpdateHandler = { [weak self, weak connection] state in
            guard let self, let connection else { return }
            switch state {
            case .ready:
                self.receiveLoop(connection: connection, buffer: Data())
            case .failed, .cancelled:
                self.cleanupConnection(connection)
            default:
                break
            }
        }
        connection.start(queue: queue)
    }

    private func receiveLoop(connection: NWConnection, buffer: Data) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 4096) { [weak self] data, _, isComplete, error in
            guard let self else { return }
            if error != nil {
                self.close(connection)
                return
            }

            var updatedBuffer = buffer
            if let data {
                updatedBuffer.append(data)
            }

            if updatedBuffer.count > WebhookAuth.maxHeaderBytes + WebhookAuth.maxBodyBytes + 64 {
                self.cancelTimeout(for: connection)
                self.sendError(connection: connection, statusCode: 413, error: "payload_too_large")
                return
            }

            switch WebhookHTTPParser.parse(updatedBuffer) {
            case .incomplete:
                if isComplete {
                    self.cancelTimeout(for: connection)
                    self.sendError(connection: connection, statusCode: 400, error: "incomplete_request")
                } else {
                    self.receiveLoop(connection: connection, buffer: updatedBuffer)
                }
            case .invalid(let statusCode, let errorCode):
                self.cancelTimeout(for: connection)
                self.sendError(connection: connection, statusCode: statusCode, error: errorCode)
            case .complete(let request):
                self.cancelTimeout(for: connection)
                self.handle(request: request, on: connection)
            }
        }
    }

    private func handle(request: WebhookHTTPRequest, on connection: NWConnection) {
        if request.path == "/v1/health" {
            guard request.method == "GET" else {
                sendError(connection: connection, statusCode: 405, error: "method_not_allowed")
                return
            }
            sendJSON(connection: connection, statusCode: 200, body: Data("{\"ok\":true}".utf8))
            return
        }

        guard request.path == "/v1/guard" || request.path == "/v1/status" else {
            sendError(connection: connection, statusCode: 404, error: "not_found")
            return
        }

        if request.path == "/v1/guard", request.method != "POST" {
            sendError(connection: connection, statusCode: 405, error: "method_not_allowed")
            return
        }
        if request.path == "/v1/status", request.method != "GET" {
            sendError(connection: connection, statusCode: 405, error: "method_not_allowed")
            return
        }

        let snapshot = handlers.secretProvider()
        let secret = snapshot.secret ?? ""
        let verification = WebhookAuth.verify(
            method: request.method,
            path: request.path,
            headers: request.headers,
            body: request.body,
            secret: secret,
            now: Date(),
            replayCache: &replayCache
        )
        if case .failed(let authError) = verification {
            let status = authError == .notConfigured ? 503 : 401
            sendError(connection: connection, statusCode: status, error: authError.rawValue)
            return
        }

        if request.path == "/v1/status" {
            Task { [weak self] in
                guard let self else { return }
                let status = await self.handlers.onStatusRequest(snapshot.generation)
                self.queue.async {
                    if let status {
                        self.sendEncodable(connection: connection, statusCode: 200, value: status)
                    } else {
                        self.sendError(connection: connection, statusCode: 401, error: WebhookAuthError.invalidSignature.rawValue)
                    }
                }
            }
            return
        }

        guard let guardRequest = try? JSONDecoder().decode(WebhookGuardRequest.self, from: request.body) else {
            sendError(connection: connection, statusCode: 400, error: "invalid_json")
            return
        }
        if let validationError = guardRequest.validate() {
            sendError(connection: connection, statusCode: 400, error: validationError)
            return
        }

        Task { [weak self] in
            guard let self else { return }
            let response = await self.handlers.onGuardRequest(guardRequest, snapshot.generation)
            self.queue.async {
                if let response {
                    self.sendEncodable(connection: connection, statusCode: 200, value: response)
                } else {
                    self.sendError(connection: connection, statusCode: 401, error: WebhookAuthError.invalidSignature.rawValue)
                }
            }
        }
    }

    private func sendError(connection: NWConnection, statusCode: Int, error: String) {
        sendEncodable(connection: connection, statusCode: statusCode, value: WebhookErrorResponse(error: error))
    }

    private func sendEncodable<T: Encodable>(connection: NWConnection, statusCode: Int, value: T) {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        let body = (try? encoder.encode(value)) ?? Data("{\"ok\":false,\"error\":\"encode_failed\"}".utf8)
        sendJSON(connection: connection, statusCode: statusCode, body: body)
    }

    private func sendJSON(connection: NWConnection, statusCode: Int, body: Data) {
        let wire = WebhookHTTPParser.formatResponse(statusCode: statusCode, jsonBody: body)
        connection.send(content: wire, completion: .contentProcessed { [weak self] _ in
            self?.close(connection)
        })
    }

    private func cancelTimeout(for connection: NWConnection) {
        connectionTimeouts.removeValue(forKey: ObjectIdentifier(connection))?.cancel()
    }

    private func cleanupConnection(_ connection: NWConnection) {
        cancelTimeout(for: connection)
        activeConnections.removeValue(forKey: ObjectIdentifier(connection))
    }

    private func close(_ connection: NWConnection) {
        cleanupConnection(connection)
        connection.cancel()
    }
}
