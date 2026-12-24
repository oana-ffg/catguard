import CryptoKit
import Foundation

public enum WebhookAction: String, Codable, Equatable, Sendable {
    case on
    case off
}

public struct WebhookGuardRequest: Codable, Equatable, Sendable {
    public static let maxSourceLength = 64
    public static let maxTTLSeconds = 86_400
    public static let defaultLeaseTTLSeconds = 300
    public static let defaultLeaseRefreshInterval: TimeInterval = 120

    public let source: String
    public let action: WebhookAction
    public let overrideBypass: Bool?
    public let forceRearm: Bool?
    public let ttlSeconds: Int?

    public init(
        source: String,
        action: WebhookAction,
        overrideBypass: Bool? = nil,
        forceRearm: Bool? = nil,
        ttlSeconds: Int? = nil
    ) {
        self.source = source
        self.action = action
        self.overrideBypass = overrideBypass
        self.forceRearm = forceRearm
        self.ttlSeconds = ttlSeconds
    }

    /// Returns whether this request should cancel an active bypass.
    /// `overrideBypass` (default true) only triggers when a source transitions
    /// from inactive to active; TTL refreshes and retries keep an active bypass
    /// intact unless `forceRearm` is explicitly true.
    public func shouldOverrideBypass(becameActive: Bool) -> Bool {
        guard action == .on else { return false }
        if forceRearm == true { return true }
        return becameActive && (overrideBypass ?? true)
    }

    public var effectiveTTLSeconds: Int? {
        guard action == .on, let ttl = ttlSeconds, ttl > 0 else { return nil }
        return ttl
    }

    public func validate() -> String? {
        guard Self.isValidSource(source) else {
            return "invalid_source"
        }
        if let ttlSeconds, !(0...Self.maxTTLSeconds).contains(ttlSeconds) {
            return "invalid_ttl"
        }
        return nil
    }

    public static func isValidSource(_ value: String) -> Bool {
        let bytes = Array(value.utf8)
        guard (1...maxSourceLength).contains(bytes.count), let first = bytes.first else {
            return false
        }
        guard isASCIIAlphaNum(first) else { return false }
        return bytes.allSatisfy {
            isASCIIAlphaNum($0) || $0 == 0x2E || $0 == 0x5F || $0 == 0x2D // . _ -
        }
    }

    private static func isASCIIAlphaNum(_ byte: UInt8) -> Bool {
        (0x30...0x39).contains(byte) || (0x41...0x5A).contains(byte) || (0x61...0x7A).contains(byte)
    }
}

public struct WebhookGuardResponse: Codable, Equatable, Sendable {
    public let ok: Bool
    public let source: String
    public let action: WebhookAction
    public let protection: String
    public let activeSources: [String]

    public init(
        ok: Bool = true,
        source: String,
        action: WebhookAction,
        protection: String,
        activeSources: [String]
    ) {
        self.ok = ok
        self.source = source
        self.action = action
        self.protection = protection
        self.activeSources = activeSources
    }
}

public struct WebhookStatusResponse: Codable, Equatable, Sendable {
    public let ok: Bool
    public let platform: String
    public let appVersion: String
    public let protection: String
    public let focusActive: Bool
    public let manualArmActive: Bool
    public let activeSources: [String]

    public init(
        ok: Bool = true,
        platform: String,
        appVersion: String,
        protection: String,
        focusActive: Bool,
        manualArmActive: Bool,
        activeSources: [String]
    ) {
        self.ok = ok
        self.platform = platform
        self.appVersion = appVersion
        self.protection = protection
        self.focusActive = focusActive
        self.manualArmActive = manualArmActive
        self.activeSources = activeSources
    }
}

public struct WebhookErrorResponse: Codable, Equatable, Sendable {
    public let ok: Bool
    public let error: String

    public init(error: String) {
        self.ok = false
        self.error = error
    }
}

public enum WebhookAuthError: String, Error, Equatable, Sendable {
    case notConfigured = "webhook_secret_unavailable"
    case missingHeaders = "missing_auth_headers"
    case invalidTimestamp = "invalid_timestamp"
    case timestampOutOfRange = "timestamp_out_of_range"
    case invalidNonce = "invalid_nonce"
    case invalidSignature = "invalid_signature"
    case replayedNonce = "replayed_nonce"
}

public enum WebhookAuthVerification: Equatable, Sendable {
    case valid
    case failed(WebhookAuthError)
}

public struct WebhookReplayCache: Sendable {
    public static let defaultRetention: TimeInterval = 120
    public static let defaultCapacity = 2_048

    private let retention: TimeInterval
    private let capacity: Int
    private var entries: [String: Date] = [:]

    public init(retention: TimeInterval = defaultRetention, capacity: Int = defaultCapacity) {
        precondition(retention > 0 && capacity > 0)
        self.retention = retention
        self.capacity = capacity
    }

    public mutating func prune(at now: Date) {
        let cutoff = now.addingTimeInterval(-retention)
        entries = entries.filter { $0.value > cutoff }
    }

    public func contains(_ nonce: String, at now: Date) -> Bool {
        guard let seenAt = entries[nonce] else { return false }
        return seenAt > now.addingTimeInterval(-retention)
    }

    public mutating func insert(_ nonce: String, at now: Date) {
        prune(at: now)
        if entries.count >= capacity, let oldest = entries.min(by: { $0.value < $1.value })?.key {
            entries.removeValue(forKey: oldest)
        }
        entries[nonce] = now
    }
}

public enum WebhookAuth {
    public static let timestampHeader = "X-CatGuard-Timestamp"
    public static let nonceHeader = "X-CatGuard-Nonce"
    public static let signatureHeader = "X-CatGuard-Signature"
    public static let defaultPort: UInt16 = 38_471
    public static let maxClockSkewSeconds: TimeInterval = 60
    public static let maxBodyBytes = 4_096
    public static let maxHeaderBytes = 8_192

    public static func sha256Hex(_ data: Data) -> String {
        let digest = SHA256.hash(data: data)
        return hexEncode(digest)
    }

    public static func canonicalData(
        method: String,
        path: String,
        timestamp: String,
        nonce: String,
        body: Data
    ) -> Data {
        let normalizedMethod = method.uppercased()
        let canonical = "\(normalizedMethod)\n\(path)\n\(timestamp)\n\(nonce)\n\(sha256Hex(body))"
        return Data(canonical.utf8)
    }

    public static func sign(
        method: String,
        path: String,
        timestamp: Int64,
        nonce: String,
        body: Data,
        secret: String
    ) -> String {
        let key = SymmetricKey(data: Data(secret.utf8))
        let message = canonicalData(
            method: method,
            path: path,
            timestamp: String(timestamp),
            nonce: nonce,
            body: body
        )
        let mac = HMAC<SHA256>.authenticationCode(for: message, using: key)
        return "v1=\(hexEncode(mac))"
    }

    public static func signedHeaders(
        method: String,
        path: String,
        body: Data,
        secret: String,
        now: Date = Date(),
        nonce: String = generateNonce()
    ) -> [String: String] {
        let timestamp = Int64(now.timeIntervalSince1970.rounded(.towardZero))
        let signature = sign(
            method: method,
            path: path,
            timestamp: timestamp,
            nonce: nonce,
            body: body,
            secret: secret
        )
        return [
            timestampHeader: String(timestamp),
            nonceHeader: nonce,
            signatureHeader: signature,
        ]
    }

    public static func verify(
        method: String,
        path: String,
        headers: [String: String],
        body: Data,
        secret: String,
        now: Date,
        replayCache: inout WebhookReplayCache
    ) -> WebhookAuthVerification {
        guard !secret.isEmpty else { return .failed(.notConfigured) }

        let lowered = Dictionary(
            headers.map { ($0.key.lowercased(), $0.value.trimmingCharacters(in: .whitespaces)) },
            uniquingKeysWith: { _, latest in latest }
        )

        guard
            let timestampString = lowered[timestampHeader.lowercased()],
            let nonce = lowered[nonceHeader.lowercased()],
            let signatureHeaderValue = lowered[signatureHeader.lowercased()],
            !timestampString.isEmpty,
            !nonce.isEmpty,
            !signatureHeaderValue.isEmpty
        else {
            return .failed(.missingHeaders)
        }

        guard let timestamp = Int64(timestampString) else {
            return .failed(.invalidTimestamp)
        }

        let requestDate = Date(timeIntervalSince1970: TimeInterval(timestamp))
        guard abs(now.timeIntervalSince(requestDate)) <= maxClockSkewSeconds else {
            return .failed(.timestampOutOfRange)
        }

        guard isValidNonce(nonce) else {
            return .failed(.invalidNonce)
        }

        guard signatureHeaderValue.hasPrefix("v1="),
            let signatureBytes = hexDecode(String(signatureHeaderValue.dropFirst(3))),
            signatureBytes.count == 32
        else {
            return .failed(.invalidSignature)
        }

        let key = SymmetricKey(data: Data(secret.utf8))
        let message = canonicalData(
            method: method,
            path: path,
            timestamp: timestampString,
            nonce: nonce,
            body: body
        )

        guard HMAC<SHA256>.isValidAuthenticationCode(signatureBytes, authenticating: message, using: key) else {
            return .failed(.invalidSignature)
        }

        if replayCache.contains(nonce, at: now) {
            return .failed(.replayedNonce)
        }
        replayCache.insert(nonce, at: now)
        return .valid
    }

    public static func generateNonce() -> String {
        randomHex(byteCount: 16)
    }

    public static func generateSecret() -> String {
        randomHex(byteCount: 32)
    }

    public static func isValidNonce(_ value: String) -> Bool {
        let bytes = Array(value.utf8)
        guard (16...64).contains(bytes.count) else { return false }
        return bytes.allSatisfy { byte in
            (0x30...0x39).contains(byte)
                || (0x41...0x5A).contains(byte)
                || (0x61...0x7A).contains(byte)
                || byte == 0x2E || byte == 0x5F || byte == 0x2D
        }
    }

    private static func randomHex(byteCount: Int) -> String {
        var bytes = [UInt8](repeating: 0, count: byteCount)
        var rng = SystemRandomNumberGenerator()
        for i in 0..<byteCount {
            bytes[i] = UInt8.random(in: 0...255, using: &rng)
        }
        return hexEncode(bytes)
    }

    private static func hexEncode<S: Sequence>(_ bytes: S) -> String where S.Element == UInt8 {
        let digits = Array("0123456789abcdef".utf8)
        var output: [UInt8] = []
        for byte in bytes {
            output.append(digits[Int(byte >> 4)])
            output.append(digits[Int(byte & 0x0F)])
        }
        return String(decoding: output, as: UTF8.self)
    }

    private static func hexDecode(_ hex: String) -> Data? {
        let bytes = Array(hex.utf8)
        guard bytes.count.isMultiple(of: 2) else { return nil }
        var decoded = Data(capacity: bytes.count / 2)
        var index = 0
        while index < bytes.count {
            guard let hi = nibble(bytes[index]), let lo = nibble(bytes[index + 1]) else {
                return nil
            }
            decoded.append((hi << 4) | lo)
            index += 2
        }
        return decoded
    }

    private static func nibble(_ byte: UInt8) -> UInt8? {
        switch byte {
        case 0x30...0x39: byte - 0x30
        case 0x61...0x66: byte - 0x61 + 10
        case 0x41...0x46: byte - 0x41 + 10
        default: nil
        }
    }
}

public struct WebhookHTTPRequest: Equatable, Sendable {
    public let method: String
    public let path: String
    public let headers: [String: String]
    public let body: Data
}

public enum WebhookHTTPParseResult: Equatable, Sendable {
    case incomplete
    case complete(WebhookHTTPRequest)
    case invalid(statusCode: Int, error: String)
}

public enum WebhookHTTPParser {
    private static let headerDelimiter = Data([0x0D, 0x0A, 0x0D, 0x0A])

    public static func parse(_ buffer: Data) -> WebhookHTTPParseResult {
        guard let delimiterRange = buffer.range(of: headerDelimiter) else {
            if buffer.count > WebhookAuth.maxHeaderBytes {
                return .invalid(statusCode: 431, error: "headers_too_large")
            }
            return .incomplete
        }

        let headerData = buffer[..<delimiterRange.lowerBound]
        if headerData.count > WebhookAuth.maxHeaderBytes {
            return .invalid(statusCode: 431, error: "headers_too_large")
        }

        guard let headerString = String(data: headerData, encoding: .utf8) else {
            return .invalid(statusCode: 400, error: "invalid_headers")
        }

        let lines = headerString.components(separatedBy: "\r\n")
        guard let requestLine = lines.first, !requestLine.isEmpty else {
            return .invalid(statusCode: 400, error: "invalid_request_line")
        }

        let parts = requestLine.split(separator: " ", omittingEmptySubsequences: false)
        guard parts.count == 3, parts[2] == "HTTP/1.1" || parts[2] == "HTTP/1.0" else {
            return .invalid(statusCode: 400, error: "invalid_request_line")
        }

        let method = String(parts[0])
        let rawTarget = String(parts[1])
        guard rawTarget.hasPrefix("/") else {
            return .invalid(statusCode: 400, error: "invalid_target")
        }
        let path = String(rawTarget.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false)[0])

        var headers: [String: String] = [:]
        var contentLength: Int?
        for line in lines.dropFirst() {
            guard !line.isEmpty else { continue }
            guard let colon = line.firstIndex(of: ":") else {
                return .invalid(statusCode: 400, error: "invalid_header")
            }
            let name = String(line[..<colon]).trimmingCharacters(in: .whitespaces)
            let value = String(line[line.index(after: colon)...]).trimmingCharacters(in: .whitespaces)
            guard !name.isEmpty else {
                return .invalid(statusCode: 400, error: "invalid_header")
            }
            let loweredName = name.lowercased()
            if loweredName == "transfer-encoding" {
                return .invalid(statusCode: 415, error: "unsupported_transfer_encoding")
            }
            if loweredName == "content-length" {
                guard let parsedLength = Int(value), parsedLength >= 0 else {
                    return .invalid(statusCode: 400, error: "invalid_content_length")
                }
                if let existing = contentLength, existing != parsedLength {
                    return .invalid(statusCode: 400, error: "conflicting_content_length")
                }
                contentLength = parsedLength
            }
            headers[loweredName] = value
        }

        let expectedBodyLength = contentLength ?? 0
        guard expectedBodyLength <= WebhookAuth.maxBodyBytes else {
            return .invalid(statusCode: 413, error: "payload_too_large")
        }

        let bodyStart = delimiterRange.upperBound
        let availableBodyBytes = buffer.count - bodyStart
        if availableBodyBytes < expectedBodyLength {
            return .incomplete
        }

        let body = Data(buffer[bodyStart..<(bodyStart + expectedBodyLength)])
        return .complete(WebhookHTTPRequest(method: method, path: path, headers: headers, body: body))
    }

    public static func formatResponse(statusCode: Int, jsonBody: Data) -> Data {
        let reason: String = switch statusCode {
        case 200: "OK"
        case 400: "Bad Request"
        case 401: "Unauthorized"
        case 404: "Not Found"
        case 405: "Method Not Allowed"
        case 413: "Payload Too Large"
        case 415: "Unsupported Media Type"
        case 431: "Request Header Fields Too Large"
        case 503: "Service Unavailable"
        default: "Error"
        }
        let header =
            "HTTP/1.1 \(statusCode) \(reason)\r\n"
            + "Content-Type: application/json; charset=utf-8\r\n"
            + "Content-Length: \(jsonBody.count)\r\n"
            + "Connection: close\r\n\r\n"
        var response = Data(header.utf8)
        response.append(jsonBody)
        return response
    }
}

public struct WebhookTargetConfig: Codable, Equatable, Identifiable, Sendable {
    public let id: UUID
    public var name: String
    public var baseURL: String
    public var sourceID: String
    public var enabled: Bool

    public init(
        id: UUID = UUID(),
        name: String,
        baseURL: String,
        sourceID: String,
        enabled: Bool = true
    ) {
        self.id = id
        self.name = name
        self.baseURL = baseURL
        self.sourceID = sourceID
        self.enabled = enabled
    }
}

public enum WebhookURLValidator {
    /// Normalizes a user-provided webhook base URL (accepting either `http://host:38471`
    /// or `http://host:38471/v1/guard`) and rejects credentials, unsupported schemes,
    /// and multi-label non-`.local` HTTP hosts that macOS App Transport Security blocks.
    public static func normalizedBaseURL(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, var components = URLComponents(string: trimmed) else {
            return nil
        }
        guard let scheme = components.scheme?.lowercased(), scheme == "http" || scheme == "https" else {
            return nil
        }
        guard let host = components.host, !host.isEmpty else { return nil }
        guard components.user == nil, components.password == nil else { return nil }
        guard components.query == nil, components.fragment == nil else { return nil }
        if scheme == "http", !isATSAllowedHTTPHost(host) {
            return nil
        }

        var path = components.path
        while path.hasSuffix("/") {
            path.removeLast()
        }
        if path == "/v1/guard" || path == "/v1/status" || path == "/v1/health" {
            path = ""
        }
        guard path.isEmpty else { return nil }
        components.path = ""
        return components.url
    }

    /// macOS ATS permits cleartext HTTP to `.local` mDNS names, single-label LAN
    /// hostnames (such as `localhost` or `loki`), and RFC 1918 / loopback / link-local
    /// / ULA private IP literals. Public IPs, CGNAT/Tailscale (`100.64.0.0/10`), and
    /// multi-label non-`.local` DNS names require HTTPS under ATS.
    public static func isATSAllowedHTTPHost(_ host: String) -> Bool {
        let lowered = host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        guard !lowered.isEmpty else { return false }
        if lowered.hasSuffix(".local") {
            return true
        }
        if !lowered.contains(".") && !lowered.contains(":") {
            // Reject integer/hex IP encodings like 134744072 or 0x08080808.
            if lowered.allSatisfy(\.isASCII) && lowered.allSatisfy(\.isNumber) { return false }
            if lowered.hasPrefix("0x") { return false }
            return true
        }
        if let ipv4 = parseIPv4(lowered) {
            return isATSAllowedIPv4(ipv4)
        }
        if lowered.contains(":"), let ipv6 = parseIPv6(lowered) {
            return isATSAllowedIPv6(ipv6)
        }
        return false
    }

    private static func parseIPv4(_ host: String) -> (UInt8, UInt8, UInt8, UInt8)? {
        let parts = host.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 4 else { return nil }
        var octets: [UInt8] = []
        for part in parts {
            // Reject empty, '+', or leading-zero octets (ambiguous octal notation).
            guard !part.isEmpty, part.allSatisfy({ $0.isASCII && $0.isNumber }),
                part.count == 1 || part.first != "0",
                let value = UInt8(part)
            else { return nil }
            octets.append(value)
        }
        return (octets[0], octets[1], octets[2], octets[3])
    }

    private static func isATSAllowedIPv4(_ ip: (UInt8, UInt8, UInt8, UInt8)) -> Bool {
        switch ip.0 {
        case 10, 127: return true
        case 172: return (16...31).contains(ip.1)
        case 192: return ip.1 == 168
        case 169: return ip.1 == 254
        default: return false
        }
    }

    private static func parseIPv6(_ host: String) -> [UInt8]? {
        var addr = in6_addr()
        let result = host.withCString { inet_pton(AF_INET6, $0, &addr) }
        guard result == 1 else { return nil }
        return withUnsafeBytes(of: &addr) { Array($0) }
    }

    private static func isATSAllowedIPv6(_ bytes: [UInt8]) -> Bool {
        guard bytes.count == 16 else { return false }
        // Loopback ::1
        if bytes[0..<15].allSatisfy({ $0 == 0 }) && bytes[15] == 1 { return true }
        // Link-local fe80::/10
        if bytes[0] == 0xFE && (bytes[1] & 0xC0) == 0x80 { return true }
        // Unique local fc00::/7 (includes fd00::/8)
        if (bytes[0] & 0xFE) == 0xFC { return true }
        return false
    }

    public static func defaultSourceID(hostName: String) -> String {
        let base = hostName
            .lowercased()
            .replacingOccurrences(of: ".local", with: "")
            .map { char -> Character in
                let scalars = char.unicodeScalars
                guard scalars.count == 1, let first = scalars.first else { return "-" }
                let value = first.value
                let allowed = (0x30...0x39).contains(value)
                    || (0x61...0x7A).contains(value)
                    || value == 0x2E || value == 0x5F || value == 0x2D
                return allowed ? char : "-"
            }
        let collapsed = String(base)
            .split(separator: "-")
            .joined(separator: "-")
        let candidate = collapsed.isEmpty ? "focus-mac" : "focus-\(collapsed)"
        let truncated = String(candidate.prefix(WebhookGuardRequest.maxSourceLength))
        return WebhookGuardRequest.isValidSource(truncated) ? truncated : "focus-mac"
    }

    public static func endpointURL(baseURL: String, path: String) -> URL? {
        guard let base = normalizedBaseURL(baseURL),
            var components = URLComponents(url: base, resolvingAgainstBaseURL: false)
        else {
            return nil
        }
        components.path = path
        return components.url
    }
}
