import AppKit
import SwiftUI

struct ReportIssueView: View {
    private static let issuesURL = URL(string: "https://github.com/oana-ffg/catguard/issues")!

    @ObservedObject var model: IssueReportModel
    let collectDiagnostics: () -> String?

    @State private var diagnosticsUnavailable = false
    @State private var clipboardNotice: String?

    var body: some View {
        VStack(spacing: 0) {
            if let reportID = model.submittedID {
                confirmation(reportID)
            } else {
                form
                Divider()
                TimelineView(.explicit(model.availabilityChanges(from: .now))) { context in
                    actions(at: context.date)
                }
            }
        }
        .frame(width: 600, height: 640)
    }

    private var form: some View {
        Form {
            Section("Issue details") {
                TextField("Summary (optional)", text: $model.draft.summary)
                VStack(alignment: .leading, spacing: 6) {
                    Text("Description (required)")
                    TextEditor(text: $model.draft.message)
                        .accessibilityLabel("Description (required)")
                        .frame(minHeight: 115)
                        .overlay {
                            RoundedRectangle(cornerRadius: 4)
                                .strokeBorder(.quaternary)
                                .allowsHitTesting(false)
                        }
                    Text("\(model.descriptionLength.formatted()) / 4,000 UTF-16 code units")
                        .font(.caption)
                        .foregroundStyle(
                            model.descriptionLength > IssueReportDetails.messageLimit ? Color.red : Color.secondary
                        )
                }
                TextField("Reply email (optional)", text: $model.draft.replyTo)
            }
            Section("Diagnostics") {
                Toggle("Include diagnostic logs", isOn: includeDiagnostics)
                Text("Always sent: CatGuard \(model.context.appVersion) · \(model.context.os). Sent to FireFun Games.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let diagnostics = model.draft.diagnostics {
                    Text("Review the exact diagnostic text that will be sent.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    ScrollView {
                        Text(verbatim: diagnostics)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(8)
                    }
                    .frame(height: 126)
                    .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 5))
                } else if diagnosticsUnavailable {
                    Text("Diagnostics couldn’t be prepared. You can still send the report.")
                        .foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .disabled(model.isSubmitting)
    }

    private var includeDiagnostics: Binding<Bool> {
        Binding {
            model.draft.includeLogs
        } set: { enabled in
            let snapshot = enabled ? collectDiagnostics() : nil
            diagnosticsUnavailable = enabled && snapshot == nil
            model.draft.diagnostics = snapshot
            clipboardNotice = nil
        }
    }

    private func actions(at date: Date) -> some View {
        let blockingMessage = model.blockingMessage(at: date)

        return VStack(alignment: .leading, spacing: 9) {
            if let notice = model.notice {
                Text(notice)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let blockingMessage {
                Text(blockingMessage)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if model.showsFallback {
                HStack {
                    Button("Copy Report") { copy(model.reportForClipboard(), confirmation: "Report copied.") }
                    if let diagnostics = model.draft.diagnostics {
                        Button("Copy Diagnostics") { copy(diagnostics, confirmation: "Diagnostics copied.") }
                    }
                    Link("Open Public GitHub Issues", destination: Self.issuesURL)
                }
                .disabled(model.isSubmitting)
            }
            if let clipboardNotice {
                Text(clipboardNotice)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            HStack {
                if model.isSubmitting {
                    ProgressView()
                        .controlSize(.small)
                    Text("Submitting report…")
                    Spacer()
                    Button("Cancel", action: model.cancel)
                } else {
                    if model.canRestorePreviousDetails {
                        Button("Restore Previous Details") {
                            model.restorePreviousDetails()
                            clipboardNotice = nil
                            diagnosticsUnavailable = false
                        }
                    }
                    Spacer()
                    if model.isDuplicateReportBlocked(at: date) {
                        Button("New Report", action: startNewReport)
                            .buttonStyle(.borderedProminent)
                    } else {
                        Button(model.submitTitle) {
                            clipboardNotice = nil
                            model.submit()
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(blockingMessage != nil || model.descriptionLength == 0)
                    }
                }
            }
        }
        .padding(16)
    }

    private func confirmation(_ reportID: UUID) -> some View {
        VStack(spacing: 12) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 36))
                .foregroundStyle(.green)
                .accessibilityHidden(true)
            Text("Report submitted")
                .font(.title2.bold())
            Text("Report ID: \(reportID.uuidString)")
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
            Button("New Report", action: startNewReport)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func startNewReport() {
        diagnosticsUnavailable = false
        clipboardNotice = nil
        model.startNewReport()
    }

    private func copy(_ text: String, confirmation: String) {
        let clipboard = NSPasteboard.general
        clipboard.clearContents()
        clipboardNotice = clipboard.setString(text, forType: .string) ? confirmation : "Couldn’t copy to the clipboard."
    }
}
