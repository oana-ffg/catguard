import Combine
import Foundation

@MainActor
final class IssueReportModel: ObservableObject {
    private static let retryWindow: TimeInterval = 23 * 60 * 60

    @Published var draft = IssueReportDraft()
    @Published private(set) var isSubmitting = false
    @Published private(set) var submittedID: UUID?
    @Published private(set) var notice: String?
    @Published private var showsSubmissionFallback = false

    private struct Attempt {
        let report: IssueReport
        var firstPostAt: Date?
        var failure: IssueIntakeFailure?
    }

    let context: IssueReportContext
    private let client: IssueIntakeClient
    private let now: @Sendable () -> Date
    private var task: Task<Void, Never>?
    private var attempts: [Attempt] = []
    private var lastAttemptIndex: Int?
    private var newReportID = UUID()
    private var retryNotBefore: Date?

    init(
        context: IssueReportContext,
        client: IssueIntakeClient,
        now: @escaping @Sendable () -> Date = { Date() }
    ) {
        self.context = context
        self.client = client
        self.now = now
    }

    var descriptionLength: Int {
        draft.trimmedMessage.utf16.count
    }

    var submitTitle: String {
        if currentAttempt?.firstPostAt != nil { return "Retry" }
        if attempts.contains(where: { $0.firstPostAt != nil }), currentAttempt == nil {
            return "Send as New Report"
        }
        return "Send Report"
    }

    func isDuplicateReportBlocked(at date: Date) -> Bool {
        activeDuplicateFailure(for: currentAttempt, at: date) != nil
    }

    var showsFallback: Bool {
        showsSubmissionFallback || currentAttempt?.failure?.reason == .duplicateReport
    }

    var canRestorePreviousDetails: Bool {
        guard let lastAttemptIndex, attempts[lastAttemptIndex].firstPostAt != nil else { return false }
        let previous = attempts[lastAttemptIndex].report
        return currentAttempt?.report.id != previous.id && (previous.details.logs == nil || draft.includeLogs)
    }

    func restorePreviousDetails() {
        guard canRestorePreviousDetails, let lastAttemptIndex, !isSubmitting else { return }
        let details = attempts[lastAttemptIndex].report.details
        draft = IssueReportDraft(
            summary: details.summary ?? "", message: details.message,
            replyTo: details.replyTo ?? "", diagnostics: details.logs
        )
    }

    func availabilityChanges(from date: Date) -> [Date] {
        let attempt = currentAttempt
        let upcoming = [retryNotBefore, attempt?.failure?.retryAt, attempt.flatMap(retryDeadline(for:))]
            .compactMap { $0 }
            .filter { $0 > date }
        return [date] + Set(upcoming).sorted()
    }

    func blockingMessage(at date: Date) -> String? {
        if let attempt = currentAttempt {
            if let duplicate = activeDuplicateFailure(for: attempt, at: date) {
                return duplicate.localizedDescription
            }
            if let deadline = retryDeadline(for: attempt), date >= deadline {
                return IssueIntakeFailure(.retryWindowExpired).localizedDescription
            }
            if attempt.failure?.reason == .conflict {
                return attempt.failure?.localizedDescription
            }
        }
        let waitUntil = [retryNotBefore, currentAttempt?.failure?.retryAt].compactMap { $0 }.max()
        if let waitUntil, date < waitUntil {
            return "Retry available \(waitUntil.formatted(date: .abbreviated, time: .standard))."
        }
        return nil
    }

    @discardableResult
    func submit() -> Task<Void, Never>? {
        guard task == nil, submittedID == nil, blockingMessage(at: now()) == nil else { return nil }

        let details: IssueReportDetails
        do {
            details = try IssueReportDetails(draft: draft, context: context)
        } catch {
            notice = error.localizedDescription
            switch error as? IssueReportValidation {
            case .appVersion, .os: showsSubmissionFallback = true
            default: break
            }
            return nil
        }

        let index: Int
        if let existing = attemptIndex(for: details) {
            index = existing
        } else {
            index = attempts.endIndex
            attempts.append(Attempt(report: IssueReport(id: newReportID, details: details)))
            newReportID = UUID()
        }
        lastAttemptIndex = index
        let report = attempts[index].report
        let deadline = retryDeadline(for: attempts[index])
        isSubmitting = true
        notice = nil

        let task = Task {
            defer {
                self.task = nil
                isSubmitting = false
            }

            do {
                try await client.submit(report) { postTime in
                    if let deadline, postTime >= deadline {
                        throw IssueIntakeFailure(.retryWindowExpired)
                    }
                    if self.attempts[index].firstPostAt == nil {
                        self.attempts[index].firstPostAt = postTime
                    }
                }
                submittedID = report.id
            } catch is CancellationError {
                notice = attempts[index].firstPostAt == nil
                    ? "Submission was cancelled. Your draft is still here."
                    : "Submission was cancelled. Retry this report to check whether it went through."
                showsSubmissionFallback = true
            } catch let failure as IssueIntakeFailure {
                attempts[index].failure = failure
                if failure.reason != .duplicateReport, let retryAt = failure.retryAt {
                    retryNotBefore = max(retryAt, retryNotBefore ?? .distantPast)
                }
                // These failures are already shown by blockingMessage.
                if ![.conflict, .duplicateReport, .retryWindowExpired].contains(failure.reason) {
                    notice = failure.localizedDescription
                }
                showsSubmissionFallback = true
            } catch {
                notice = "CatGuard couldn’t prepare the report. Your draft is still here."
                showsSubmissionFallback = true
            }
        }
        self.task = task
        return task
    }

    func cancel() {
        task?.cancel()
    }

    func startNewReport() {
        guard task == nil, submittedID != nil || currentAttempt?.failure?.reason == .duplicateReport else { return }
        if submittedID != nil { attempts.removeAll() }
        draft = IssueReportDraft()
        lastAttemptIndex = nil
        submittedID = nil
        notice = nil
        showsSubmissionFallback = false
    }

    func reportForClipboard() -> String {
        let summary = draft.summary.trimmingCharacters(in: .issueReportWhitespace)
        var lines = [
            "Project: \(IssueReportContext.project)",
            "Version: \(context.appVersion)",
            "OS: \(context.os)",
            "Report ID: \((currentAttempt?.report.id ?? newReportID).uuidString)",
        ]
        if !summary.isEmpty { lines.append("Summary: \(summary)") }
        lines.append("")
        lines.append(draft.message)
        return lines.joined(separator: "\n")
    }

    private var currentAttempt: Attempt? {
        guard let details = try? IssueReportDetails(draft: draft, context: context),
            let index = attemptIndex(for: details)
        else { return nil }
        return attempts[index]
    }

    private func attemptIndex(for details: IssueReportDetails) -> Int? {
        attempts.lastIndex { $0.report.details == details }
    }

    private func retryDeadline(for attempt: Attempt) -> Date? {
        attempt.firstPostAt?.addingTimeInterval(Self.retryWindow)
    }

    // A duplicate response blocks only the matching payload during the server's cooldown.
    private func activeDuplicateFailure(for attempt: Attempt?, at date: Date) -> IssueIntakeFailure? {
        guard let failure = attempt?.failure, failure.reason == .duplicateReport,
            date < (failure.retryAt ?? .distantFuture)
        else { return nil }
        return failure
    }
}
