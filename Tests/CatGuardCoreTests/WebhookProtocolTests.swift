import Foundation
import Testing

@testable import CatGuardCore

@Suite("Webhook protocol and authentication")
struct WebhookProtocolTests {
    private let vectorSecret = "test-secret-0123456789abcdef"

    @Test("Matches documented canonical HMAC-SHA256 test vectors")
    func matchesDocumentedTestVectors() {
        let postBody = Data(#"{"source":"cat-desk-detector","action":"on"}"#.utf8)
        #expect(
            WebhookAuth.sha256Hex(postBody)
                == "2341c1dfe45def612f7667d19e9211eeaf2021f9a7d61445ffac3d586ae0f68f"
        )
        let postSig = WebhookAuth.sign(
            method: "POST",
            path: "/v1/guard",
            timestamp: 1_798_142_400,
            nonce: "0123456789abcdef0123456789abcdef",
            body: postBody,
            secret: vectorSecret
        )
        #expect(postSig == "v1=dbcdae772e74b647d08014c0c011b668a36c60a0e76660efabd712cbe03d52ef")

        #expect(
            WebhookAuth.sha256Hex(Data())
                == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        )
        let statusSig = WebhookAuth.sign(
            method: "GET",
            path: "/v1/status",
            timestamp: 1_798_142_400,
            nonce: "fedcba9876543210fedcba9876543210",
            body: Data(),
            secret: vectorSecret
        )
        #expect(statusSig == "v1=728cb673c226742de49cd3d6581a2941a766ef126b1495002dc7ea4ff5fe8677")
    }

    @Test("Verifies valid request and rejects replays, skew, and tampering")
    func verifiesAndRejectsInvalidRequests() {
        let now = Date(timeIntervalSince1970: 1_798_142_400)
        let body = Data(#"{"source":"cat-desk-detector","action":"on"}"#.utf8)
        let headers = WebhookAuth.signedHeaders(
            method: "POST",
            path: "/v1/guard",
            body: body,
            secret: vectorSecret,
            now: now,
            nonce: "0123456789abcdef0123456789abcdef"
        )

        var cache = WebhookReplayCache()
        #expect(
            WebhookAuth.verify(
                method: "POST",
                path: "/v1/guard",
                headers: headers,
                body: body,
                secret: vectorSecret,
                now: now.addingTimeInterval(5),
                replayCache: &cache
            ) == .valid
        )

        // Exact replay must fail.
        #expect(
            WebhookAuth.verify(
                method: "POST",
                path: "/v1/guard",
                headers: headers,
                body: body,
                secret: vectorSecret,
                now: now.addingTimeInterval(6),
                replayCache: &cache
            ) == .failed(.replayedNonce)
        )

        // Tampered body must fail without polluting replay cache for a fresh nonce.
        let freshHeaders = WebhookAuth.signedHeaders(
            method: "POST",
            path: "/v1/guard",
            body: body,
            secret: vectorSecret,
            now: now,
            nonce: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        )
        #expect(
            WebhookAuth.verify(
                method: "POST",
                path: "/v1/guard",
                headers: freshHeaders,
                body: Data(#"{"source":"cat-desk-detector","action":"off"}"#.utf8),
                secret: vectorSecret,
                now: now,
                replayCache: &cache
            ) == .failed(.invalidSignature)
        )
        // Because invalid signature did not insert the nonce, the genuine request still succeeds.
        #expect(
            WebhookAuth.verify(
                method: "POST",
                path: "/v1/guard",
                headers: freshHeaders,
                body: body,
                secret: vectorSecret,
                now: now,
                replayCache: &cache
            ) == .valid
        )

        // Clock skew beyond 60 seconds fails.
        let skewHeaders = WebhookAuth.signedHeaders(
            method: "POST",
            path: "/v1/guard",
            body: body,
            secret: vectorSecret,
            now: now.addingTimeInterval(-61),
            nonce: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        )
        #expect(
            WebhookAuth.verify(
                method: "POST",
                path: "/v1/guard",
                headers: skewHeaders,
                body: body,
                secret: vectorSecret,
                now: now,
                replayCache: &cache
            ) == .failed(.timestampOutOfRange)
        )
    }

    @Test("Validates guard request source and TTL")
    func validatesGuardRequest() {
        #expect(WebhookGuardRequest(source: "focus-brunnr", action: .on).validate() == nil)
        #expect(WebhookGuardRequest(source: "cat_desk.1", action: .off, ttlSeconds: 0).validate() == nil)
        #expect(WebhookGuardRequest(source: "bad source", action: .on).validate() == "invalid_source")
        #expect(WebhookGuardRequest(source: "-leading-dash", action: .on).validate() == "invalid_source")
        #expect(WebhookGuardRequest(source: "", action: .on).validate() == "invalid_source")
        #expect(WebhookGuardRequest(source: "ok", action: .on, ttlSeconds: -1).validate() == "invalid_ttl")
        #expect(WebhookGuardRequest(source: "ok", action: .on, ttlSeconds: 86_401).validate() == "invalid_ttl")

        // overrideBypass applies only when transitioning from inactive -> active,
        // so TTL refreshes do not defeat an active bypass unless forceRearm is true.
        let defaultOn = WebhookGuardRequest(source: "ok", action: .on)
        #expect(defaultOn.shouldOverrideBypass(becameActive: true))
        #expect(!defaultOn.shouldOverrideBypass(becameActive: false))

        let noOverride = WebhookGuardRequest(source: "ok", action: .on, overrideBypass: false)
        #expect(!noOverride.shouldOverrideBypass(becameActive: true))
        #expect(!noOverride.shouldOverrideBypass(becameActive: false))

        let forced = WebhookGuardRequest(source: "ok", action: .on, overrideBypass: false, forceRearm: true)
        #expect(forced.shouldOverrideBypass(becameActive: false))
        #expect(forced.shouldOverrideBypass(becameActive: true))

        let offRequest = WebhookGuardRequest(source: "ok", action: .off, overrideBypass: true, forceRearm: true)
        #expect(!offRequest.shouldOverrideBypass(becameActive: true))
    }

    @Test("Parses split and complete HTTP requests and rejects oversized or chunked payloads")
    func parsesHTTPRequests() {
        let body = #"{"source":"cat-desk-detector","action":"on"}"#
        let raw =
            "POST /v1/guard?ignored=1 HTTP/1.1\r\n"
            + "Host: 192.168.50.122:38471\r\n"
            + "Content-Length: \(body.utf8.count)\r\n"
            + "X-CatGuard-Nonce: abcdef0123456789\r\n\r\n"
            + body
        let rawData = Data(raw.utf8)

        #expect(WebhookHTTPParser.parse(Data(rawData.prefix(20))) == .incomplete)
        #expect(WebhookHTTPParser.parse(Data(rawData.dropLast(5))) == .incomplete)

        guard case .complete(let parsed) = WebhookHTTPParser.parse(rawData) else {
            Issue.record("Expected complete HTTP request")
            return
        }
        #expect(parsed.method == "POST")
        #expect(parsed.path == "/v1/guard")
        #expect(parsed.headers["x-catguard-nonce"] == "abcdef0123456789")
        #expect(parsed.body == Data(body.utf8))

        let chunked = Data("POST /v1/guard HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".utf8)
        #expect(WebhookHTTPParser.parse(chunked) == .invalid(statusCode: 415, error: "unsupported_transfer_encoding"))

        let tooLarge = Data("POST /v1/guard HTTP/1.1\r\nContent-Length: 5000\r\n\r\n".utf8)
        #expect(WebhookHTTPParser.parse(tooLarge) == .invalid(statusCode: 413, error: "payload_too_large"))
    }

    @Test("Normalizes and validates webhook target URLs")
    func validatesTargetURLs() {
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://192.168.50.10:38471/")?.absoluteString
                == "http://192.168.50.10:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://10.0.0.5:38471")?.absoluteString
                == "http://10.0.0.5:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://172.16.4.2:38471")?.absoluteString
                == "http://172.16.4.2:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://172.31.255.1:38471")?.absoluteString
                == "http://172.31.255.1:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://169.254.10.20:38471")?.absoluteString
                == "http://169.254.10.20:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://127.0.0.1:38471")?.absoluteString
                == "http://127.0.0.1:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://[::1]:38471")?.absoluteString
                == "http://[::1]:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://[fe80::1]:38471")?.absoluteString
                == "http://[fe80::1]:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://[fd00::1]:38471")?.absoluteString
                == "http://[fd00::1]:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://loki:38471")?.absoluteString
                == "http://loki:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("http://loki.local:38471")?.absoluteString
                == "http://loki.local:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("https://cat.home.arpa:38471/v1/guard")?.absoluteString
                == "https://cat.home.arpa:38471"
        )
        #expect(
            WebhookURLValidator.normalizedBaseURL("https://100.64.0.10:38471")?.absoluteString
                == "https://100.64.0.10:38471"
        )
        #expect(
            WebhookURLValidator.endpointURL(baseURL: "http://192.168.50.10:38471", path: "/v1/status")?.absoluteString
                == "http://192.168.50.10:38471/v1/status"
        )
        // Multi-label non-.local HTTP hosts, public IPs, Tailscale/CGNAT HTTP IPs, and numeric/octal IP forms are rejected.
        #expect(WebhookURLValidator.normalizedBaseURL("http://cat.home.arpa:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://100.64.0.10:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://172.15.0.1:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://172.32.0.1:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://8.8.8.8:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://134744072:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://0x08080808:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://010.0.0.1:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://[2001:db8::1]:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("ftp://192.168.50.10:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://user:pass@192.168.50.10:38471") == nil)
        #expect(WebhookURLValidator.normalizedBaseURL("http://192.168.50.10:38471/unexpected/path") == nil)

        #expect(WebhookURLValidator.defaultSourceID(hostName: "Brunnr-2.local") == "focus-brunnr-2")
        #expect(WebhookURLValidator.defaultSourceID(hostName: "Oana's Mac Studio") == "focus-oana-s-mac-studio")
        #expect(WebhookURLValidator.defaultSourceID(hostName: "!!!") == "focus-mac")
    }

    @Test("Webhook protection state values match WEBHOOKS.md")
    func webhookProtectionValuesMatchSpec() {
        #expect(ProtectionState.inputActive.diagnosticState.webhookValue == "input_active")
        #expect(ProtectionState.guarded.diagnosticState.webhookValue == "guarded")
        #expect(ProtectionState.bypassed(.circle).diagnosticState.webhookValue == "bypassed")
        #expect(ProtectionState.unavailable("err").diagnosticState.webhookValue == "unavailable")
    }
}
