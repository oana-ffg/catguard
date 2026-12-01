import Foundation

struct IssueReportDraft {
    var summary = ""
    var message = ""
    var replyTo = ""
    var diagnostics: String?

    var includeLogs: Bool { diagnostics != nil }
    var trimmedMessage: String { message.trimmingCharacters(in: .issueReportWhitespace) }
}

struct IssueReportContext: Sendable {
    static let project = "catguard"

    let appVersion: String
    let os: String

    init(appVersion: String, os: String) {
        let version = appVersion.trimmingCharacters(in: .issueReportWhitespace)
        self.appVersion = String(version.drop(while: { $0 == "v" || $0 == "V" }))
        self.os = os
    }
}

struct IssueReportDetails: Equatable, Sendable {
    static let messageLimit = 4_000
    static let logByteLimit = 50_000

    let appVersion: String
    let os: String?
    let summary: String?
    let message: String
    let replyTo: String?
    let logs: String?

    init(draft: IssueReportDraft, context: IssueReportContext) throws {
        appVersion = try Self.line(context.appVersion, limit: 64, error: .appVersion)
        guard !appVersion.isEmpty else { throw IssueReportValidation.appVersion }
        os = try Self.optionalLine(context.os, limit: 120, error: .os)
        summary = try Self.optionalLine(draft.summary, limit: 160, error: .summary)
        message = draft.trimmedMessage
        guard !message.isEmpty, message.utf16.count <= Self.messageLimit else {
            throw IssueReportValidation.message
        }
        replyTo = try Self.optionalLine(draft.replyTo, limit: 254, error: .replyTo)
        if let replyTo {
            let at = replyTo.firstIndex(of: "@")
            guard replyTo.utf8.allSatisfy({ $0 < 128 }),
                let at, replyTo.distance(from: replyTo.startIndex, to: at) <= 64,
                replyTo.range(of: Self.emailPattern, options: .regularExpression) != nil
            else { throw IssueReportValidation.replyTo }
        }
        logs = draft.diagnostics
        guard (logs?.utf8.count ?? 0) <= Self.logByteLimit else {
            throw IssueReportValidation.logs
        }
    }

    private static let emailPattern =
        #"\A[A-Za-z0-9!#$%&'*+/=?^_`{|}~-]+(?:\.[A-Za-z0-9!#$%&'*+/=?^_`{|}~-]+)*@(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\z"#

    private static func line(_ value: String, limit: Int, error: IssueReportValidation) throws -> String {
        let trimmed = value.trimmingCharacters(in: .issueReportWhitespace)
        guard trimmed.utf16.count <= limit, !value.utf8.contains(10), !value.utf8.contains(13) else {
            throw error
        }
        return trimmed
    }

    private static func optionalLine(_ value: String, limit: Int, error: IssueReportValidation) throws -> String? {
        let trimmed = try line(value, limit: limit, error: error)
        return trimmed.isEmpty ? nil : trimmed
    }

    // Swift String equality folds canonically equivalent Unicode. Retry identity
    // must match the exact bytes previously handed to the intake service.
    static func == (lhs: Self, rhs: Self) -> Bool {
        let left = [lhs.appVersion, lhs.os, lhs.summary, lhs.message, lhs.replyTo, lhs.logs]
        let right = [rhs.appVersion, rhs.os, rhs.summary, rhs.message, rhs.replyTo, rhs.logs]
        return zip(left, right).allSatisfy { first, second in
            guard let first, let second else { return first == nil && second == nil }
            return first.utf8.elementsEqual(second.utf8)
        }
    }
}

enum IssueReportValidation: LocalizedError, Equatable {
    case appVersion, os, summary, message, replyTo, logs

    var errorDescription: String? {
        switch self {
        case .appVersion: "CatGuard’s version is unavailable or invalid."
        case .os: "The macOS version could not be included."
        case .summary: "Enter a single-line summary of up to 160 UTF-16 code units."
        case .message: "Enter a description of 1–4,000 UTF-16 code units."
        case .replyTo: "Enter one valid email address or leave it blank."
        case .logs: "The diagnostics exceed 50,000 bytes. Turn them off to send the report."
        }
    }
}

struct IssueReport: Sendable {
    static let bodyByteLimit = 65_536

    let id: UUID
    let details: IssueReportDetails

    func body(token: String, nonce: String) throws -> Data {
        let payload = Payload(
            reportId: id.uuidString,
            challengeToken: token,
            challengeNonce: nonce,
            project: IssueReportContext.project,
            appVersion: details.appVersion,
            os: details.os,
            summary: details.summary,
            message: details.message,
            replyTo: details.replyTo,
            includeLogs: details.logs != nil,
            logs: details.logs
        )
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        let body = try encoder.encode(payload)
        guard body.count <= Self.bodyByteLimit else {
            throw IssueIntakeFailure(.tooLarge)
        }
        return body
    }

    private struct Payload: Encodable {
        let reportId: String
        let challengeToken: String
        let challengeNonce: String
        let project: String
        let appVersion: String
        let os: String?
        let summary: String?
        let message: String
        let replyTo: String?
        let includeLogs: Bool
        let logs: String?
    }
}

extension CharacterSet {
    // Match ECMAScript String.trim() on the intake service.
    static let issueReportWhitespace = CharacterSet(
        charactersIn: "\u{0009}\u{000A}\u{000B}\u{000C}\u{000D}\u{0020}\u{00A0}\u{1680}"
            + "\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200A}"
            + "\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}"
    )
}
