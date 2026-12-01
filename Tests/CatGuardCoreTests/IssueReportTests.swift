import CryptoKit
import Foundation
import Testing

@testable import CatGuardCore

struct IssueProofOfWorkTests {
    @Test(arguments: [
        (0, [0xff, 0xff], true),
        (8, [0x00, 0xff], true),
        (8, [0x01, 0x00], false),
        (12, [0x00, 0x0f], true),
        (12, [0x00, 0x10], false),
        (12, [0x00], false),
        (24, [0x00, 0x00, 0x00], true),
        (24, [0x00, 0x00, 0x01], false),
    ])
    func leadingBits(difficulty: Int, bytes: [Int], expected: Bool) {
        #expect(IssueProofOfWork.hasLeadingZeroBits(bytes.map(UInt8.init), count: difficulty) == expected)
    }

    @Test(arguments: [0, 8, 12])
    func solvesWithPrintableNonce(difficulty: Int) async throws {
        let token = "opaque.challenge"
        let now = Date(timeIntervalSince1970: 0)
        let nonce = try await IssueProofOfWork.solve(
            token: token, difficulty: difficulty, deadline: now.addingTimeInterval(30), now: { now }
        )
        #expect(nonce.utf8.count <= 64)
        #expect(nonce.utf8.allSatisfy { (32...126).contains($0) })
        let hash = Array(SHA256.hash(data: Data("\(token):\(nonce)".utf8)))
        if difficulty == 0 { #expect(nonce == "0") }
        if difficulty >= 8 { #expect(hash[0] == 0) }
        if difficulty == 12 { #expect(hash[1] < 16) }
    }

    @Test func expiredChallengeStopsWork() async {
        let deadline = Date.distantFuture
        await #expect(throws: IssueIntakeFailure(.expiredChallenge)) {
            _ = try await IssueProofOfWork.solve(token: "expired", difficulty: 0, deadline: deadline, now: { deadline })
        }
    }

    @Test func parentCancellationStopsWork() async {
        let task = Task {
            // Gate the call until the test has cancelled the parent.
            while !Task.isCancelled { await Task.yield() }
            return try await IssueProofOfWork.solve(
                token: "cancelled", difficulty: 24, deadline: .distantFuture, now: { Date() }
            )
        }
        task.cancel()
        await #expect(throws: CancellationError.self) { _ = try await task.value }
    }
}

struct IssueReportTests {
    private let context = IssueReportContext(appVersion: " v0.2.0 ", os: "macOS 26.1.0")

    @Test func serializesOnlyProtocolFieldsWithDiagnosticsOffByDefault() throws {
        let draft = IssueReportDraft(message: "  An issue\nwith a detail.  ")
        #expect(!draft.includeLogs)
        let report = IssueReport(id: UUID(), details: try IssueReportDetails(draft: draft, context: context))
        let data = try report.body(token: "test-token", nonce: "0")
        let json = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(Set(json.keys) == Set([
            "reportId", "challengeToken", "challengeNonce", "project", "appVersion", "os", "message", "includeLogs",
        ]))
        let id = try #require(json["reportId"] as? String)
        #expect(id.range(of: #"^[0-9A-F]{8}-[0-9A-F]{4}-4[0-9A-F]{3}-[89AB][0-9A-F]{3}-[0-9A-F]{12}$"#,
                         options: .regularExpression) != nil)
        #expect(json["project"] as? String == "catguard")
        #expect(json["appVersion"] as? String == "0.2.0")
        #expect(json["os"] as? String == "macOS 26.1.0")
        #expect(json["message"] as? String == "An issue\nwith a detail.")
        #expect(json["includeLogs"] as? Bool == false)
    }

    @Test func serializesTheExactPreviewWhenOptedIn() throws {
        let preview = "CatGuard version: 0.2.0\nReport preview with Unicode 🐾\n"
        let draft = IssueReportDraft(summary: "  Paused  ", message: "Tap stopped.", replyTo: " name+tag@example.org ", diagnostics: preview)
        let report = IssueReport(id: UUID(), details: try IssueReportDetails(draft: draft, context: context))
        let json = try #require(
            JSONSerialization.jsonObject(with: report.body(token: "test-token", nonce: "0")) as? [String: Any]
        )
        #expect(json["summary"] as? String == "Paused")
        #expect(json["replyTo"] as? String == "name+tag@example.org")
        #expect(json["includeLogs"] as? Bool == true)
        #expect((json["logs"] as? String)?.utf8.elementsEqual(preview.utf8) == true)
    }

    @Test func validatesTrimmedUTF16LimitsAndEmail() throws {
        var draft = IssueReportDraft(message: String(repeating: "🐈", count: 2_000))
        _ = try IssueReportDetails(draft: draft, context: context)
        draft.message += "a"
        #expect(throws: IssueReportValidation.message) { try IssueReportDetails(draft: draft, context: context) }
        draft.message = "\u{FEFF} "
        #expect(throws: IssueReportValidation.message) { try IssueReportDetails(draft: draft, context: context) }

        draft.message = "Tap stopped."
        draft.summary = "line\n"
        #expect(throws: IssueReportValidation.summary) { try IssueReportDetails(draft: draft, context: context) }
        draft.summary = String(repeating: "🐈", count: 81)
        #expect(throws: IssueReportValidation.summary) { try IssueReportDetails(draft: draft, context: context) }

        draft.summary = ""
        for invalid in ["Name <name@example.org>", "é@example.org", "foo..bar@example.org", "a@localhost", "a@example.org\r", String(repeating: "a", count: 65) + "@example.org"] {
            draft.replyTo = invalid
            #expect(throws: IssueReportValidation.replyTo) { try IssueReportDetails(draft: draft, context: context) }
        }
        draft.replyTo = ""
        let longOS = IssueReportContext(appVersion: "0.2.0", os: String(repeating: "a", count: 121))
        #expect(throws: IssueReportValidation.os) { try IssueReportDetails(draft: draft, context: longOS) }
        let noVersion = IssueReportContext(appVersion: " ", os: "")
        #expect(throws: IssueReportValidation.appVersion) { try IssueReportDetails(draft: draft, context: noVersion) }
    }

    @Test func checksUTF8LogCapBeforeEncoding() throws {
        var draft = IssueReportDraft(message: "Tap stopped.", diagnostics: String(repeating: "🐾", count: 12_500))
        _ = try IssueReportDetails(draft: draft, context: context)
        draft.diagnostics?.append("!")
        #expect(throws: IssueReportValidation.logs) { try IssueReportDetails(draft: draft, context: context) }
    }

    @Test func enforcesExactSerializedByteCapIncludingEscapesAndToken() throws {
        let draft = IssueReportDraft(message: "Escapes \" \\ \n 🐾", diagnostics: String(repeating: "\\", count: 30_000))
        let report = IssueReport(id: UUID(), details: try IssueReportDetails(draft: draft, context: context))
        let base = try report.body(token: "", nonce: "0")
        let padding = String(repeating: "t", count: IssueReport.bodyByteLimit - base.count)
        #expect(try report.body(token: padding, nonce: "0").count == 65_536)
        #expect(throws: IssueIntakeFailure(.tooLarge)) { try report.body(token: padding + "t", nonce: "0") }
    }

    @Test func matchesRetryDetailsByteForByte() throws {
        let first = try IssueReportDetails(draft: IssueReportDraft(message: " café "), context: context)
        let same = try IssueReportDetails(draft: IssueReportDraft(message: "café"), context: context)
        let changed = try IssueReportDetails(draft: IssueReportDraft(message: "cafe\u{301}"), context: context)
        #expect(first == same)
        #expect(first != changed)
    }

    @Test func diagnosticsExcludeErrorsAndBypassTriggersAndBoundHistory() throws {
        let sensitiveError = "token=abc /Users/name/mail camera-image keystrokes typed-secret"
        let unavailable = ProtectionState.unavailable(sensitiveError).diagnosticState
        let bypassed = ProtectionState.bypassed(.rescuePhrase).diagnosticState
        var log = IssueDiagnostics.Log()
        log.record(.focusChanged(active: true))
        for _ in 0..<62 { log.record(.focusChanged(active: false)) }
        log.record(.protectionChanged(unavailable))
        log.record(.protectionChanged(bypassed))

        let diagnostics = IssueDiagnostics(
            context: context, architecture: .arm64, accessibilityGranted: true, inputMonitoringGranted: false,
            focusActive: false, focusStateKnown: false, focusMonitoringUnavailable: false, manualArmActive: false,
            protection: unavailable, eventTap: .stopped, log: log
        )
        let text = try #require(diagnostics.preview())
        #expect(log.events.count == 64)
        #expect(text.contains("CatGuard version: 0.2.0"))
        #expect(text.contains("Accessibility: granted"))
        #expect(text.contains("Input Monitoring: not granted"))
        #expect(text.contains("Event tap: stopped"))
        #expect(text.contains("Focus filter: unknown"))
        #expect(text.contains("Protection changed to unavailable.\nProtection changed to bypassed."))
        #expect(!text.contains("Focus filter became active."))
        for secret in ["token=", "/Users/", "camera-image", "keystrokes", "typed-secret", "rescue phrase"] {
            #expect(!text.contains(secret))
        }
        #expect(text.utf8.count < IssueReportDetails.logByteLimit)
    }
}
