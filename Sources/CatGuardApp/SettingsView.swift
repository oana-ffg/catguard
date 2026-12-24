import AppKit
import SwiftUI

struct SettingsView: View {
    @ObservedObject var coordinator: GuardCoordinator
    let showReportIssue: () -> Void

    @State private var incomingPortDraft = ""
    @State private var incomingSecretDraft = ""
    @State private var newTargetName = ""
    @State private var newTargetURL = ""
    @State private var newTargetSourceID = WebhookURLValidator.defaultSourceID(
        hostName: Host.current().localizedName ?? ProcessInfo.processInfo.hostName
    )
    @State private var newTargetSecret = ""
    @State private var clipboardNotice: String?

    var body: some View {
        Form {
            Section("Status") {
                LabeledContent("Input", value: coordinator.protectionState.label)
                LabeledContent("Focus Filter", value: coordinator.focusActive ? "Active" : "Inactive")
                LabeledContent(
                    "Manual arm",
                    value: coordinator.manualArmActive ? "Latched until bypass" : "Off"
                )
                if !coordinator.activeRemoteSources.isEmpty {
                    LabeledContent(
                        "Remote triggers",
                        value: coordinator.activeRemoteSources.joined(separator: ", ")
                    )
                    Button("Clear remote triggers") {
                        coordinator.clearRemoteSources()
                    }
                }
                if !coordinator.manualArmActive {
                    Button("Arm now — until circle or rescue phrase") {
                        coordinator.activateManualGuard()
                    }
                }
            }

            Section("General") {
                Button("Report Issue…", action: showReportIssue)
                Toggle(
                    "Start CatGuard at login",
                    isOn: Binding(
                        get: { coordinator.launchAtLogin },
                        set: { coordinator.setLaunchAtLogin($0) }
                    )
                )
                Toggle("Allow a pointer circle to bypass", isOn: $coordinator.circleEnabled)
                Text(
                    "A circle works with an ordinary mouse or trackpad. After any bypass, CatGuard waits for five continuous minutes without physical input before re-arming."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
            }

            Section("Input permissions") {
                Text(
                    "CatGuard needs Input Monitoring to distinguish physical keyboard and pointer input, and Accessibility to suppress it while armed."
                )
                .foregroundStyle(.secondary)
                HStack {
                    Button("Open Input Monitoring") {
                        openInputMonitoringSettings()
                    }
                    Button("Open Accessibility") {
                        openAccessibilitySettings()
                    }
                }
            }

            if let issue = coordinator.rescuePhraseIssue {
                Section("Rescue phrase access required") {
                    Text(issue).foregroundStyle(.orange)
                    Button("Retry Keychain access") { coordinator.loadRescuePhrase() }
                }
            }

            Section("Fallback rescue phrase") {
                TextField("Rescue phrase", text: $coordinator.rescuePhraseDraft)
                HStack {
                    Text(
                        "Type 4–32 letters on the guarded keyboard to bypass until idle. A fresh install uses “catguard.”"
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    Spacer()
                    Button("Save") { coordinator.saveRescuePhrase() }
                }
            }

            Section("Webhooks") {
                Toggle(
                    "Accept incoming webhooks (HMAC-SHA256)",
                    isOn: Binding(
                        get: { coordinator.webhookIncomingEnabled },
                        set: { coordinator.setWebhookIncomingEnabled($0) }
                    )
                )

                HStack {
                    TextField("Listen port", text: $incomingPortDraft)
                        .frame(width: 110)
                    Button("Apply Port") {
                        coordinator.setWebhookIncomingPort(incomingPortDraft)
                    }
                    Spacer()
                    Text(incomingSecretStatusLabel)
                        .font(.caption)
                        .foregroundStyle(coordinator.webhookIncomingSecretConfigured ? Color.secondary : Color.orange)
                }

                if coordinator.webhookIncomingSecretLoadFailed {
                    Button("Retry Keychain access for webhook secret") {
                        coordinator.refreshIncomingWebhookSecret()
                    }
                }

                HStack {
                    SecureField("Paste incoming shared secret (min 16 chars)", text: $incomingSecretDraft)
                    Button("Save Secret") {
                        coordinator.saveIncomingWebhookSecret(incomingSecretDraft)
                        incomingSecretDraft = ""
                    }
                    .disabled(incomingSecretDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }

                HStack {
                    Button("Generate & Copy Secret") {
                        if let secret = coordinator.generateIncomingWebhookSecret() {
                            copyToClipboard(secret, notice: "Generated secret copied to clipboard.")
                        }
                    }
                    Button("Copy Secret") {
                        if let secret = coordinator.readIncomingWebhookSecretForCopy() {
                            copyToClipboard(secret, notice: "Incoming webhook secret copied to clipboard.")
                        } else {
                            clipboardNotice = "No incoming webhook secret configured."
                        }
                    }
                    .disabled(!coordinator.webhookIncomingSecretConfigured)
                }

                if let clipboardNotice {
                    Text(clipboardNotice)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                Divider()

                Toggle(
                    "Also send outgoing webhooks on Manual Arm",
                    isOn: Binding(
                        get: { coordinator.webhookSendManualArm },
                        set: { coordinator.setWebhookSendManualArm($0) }
                    )
                )
                Text(
                    "Outgoing webhooks always notify peers when macOS Focus changes, and never re-broadcast incoming webhooks."
                )
                .font(.caption)
                .foregroundStyle(.secondary)

                ForEach(coordinator.webhookTargets) { target in
                    HStack {
                        Toggle(
                            "",
                            isOn: Binding(
                                get: { target.enabled },
                                set: { coordinator.setWebhookTargetEnabled(id: target.id, enabled: $0) }
                            )
                        )
                        .labelsHidden()
                        VStack(alignment: .leading, spacing: 2) {
                            Text(target.name).font(.body.weight(.medium))
                            Text("\(target.baseURL) · source: \(target.sourceID)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if let targetIssue = coordinator.webhookTargetIssues[target.id] {
                                Text(targetIssue)
                                    .font(.caption)
                                    .foregroundStyle(.orange)
                            }
                        }
                        Spacer()
                        Button("Test") {
                            coordinator.testWebhookTarget(id: target.id)
                        }
                        Button("Remove", role: .destructive) {
                            coordinator.removeWebhookTarget(id: target.id)
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text("Add outgoing target").font(.caption.weight(.semibold))
                    HStack {
                        TextField("Name (e.g. Loki)", text: $newTargetName)
                        TextField("Source ID (e.g. focus-brunnr)", text: $newTargetSourceID)
                    }
                    TextField("Base URL (e.g. http://192.168.50.10:38471)", text: $newTargetURL)
                    HStack {
                        SecureField("Target shared secret", text: $newTargetSecret)
                        Button("Add Target") {
                            if coordinator.addWebhookTarget(
                                name: newTargetName,
                                baseURL: newTargetURL,
                                sourceID: newTargetSourceID,
                                secret: newTargetSecret
                            ) {
                                newTargetName = ""
                                newTargetURL = ""
                                newTargetSecret = ""
                            }
                        }
                    }
                }

                if let status = coordinator.webhookStatusMessage {
                    Text(status)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if let issue = coordinator.webhookListenerIssue {
                    Text(issue)
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                if let issue = coordinator.webhookIncomingSecretIssue {
                    Text(issue)
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                if let issue = coordinator.webhookTargetsLoadIssue {
                    HStack {
                        Text(issue)
                            .font(.caption)
                            .foregroundStyle(.orange)
                        Spacer()
                        Button("Reset List") {
                            coordinator.resetCorruptWebhookTargets()
                        }
                    }
                }
                if let issue = coordinator.webhookFormIssue {
                    Text(issue)
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
            }

            Section("Session reports") {
                LabeledContent(
                    "Notifications",
                    value: coordinator.notificationAuthorizationStatus.label
                )
                Text("CatGuard sends a summary when a guarded session ends.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                switch coordinator.notificationAuthorizationStatus {
                case .notRequested:
                    Button("Enable Notifications") {
                        Task {
                            await coordinator.requestNotificationAuthorization()
                        }
                    }
                case .disabled:
                    Button("Open Notification Settings") {
                        openNotificationSettings()
                    }
                case .checking, .enabled:
                    EmptyView()
                }
            }

            Section("Focus") {
                Text(
                    "In System Settings, edit a Focus, choose Focus Filters, add CatGuard, and enable “Guard against cat input.” CatGuard runs in the background and follows that Focus automatically."
                )
                .foregroundStyle(.secondary)
                Button("Open Focus Settings") {
                    openFocusSettings()
                }
            }

            if let message = coordinator.settingsMessage {
                Section {
                    Text(message)
                        .foregroundStyle(.secondary)
                }
            }

            if let issue = coordinator.focusMonitoringIssue {
                Section("Focus monitoring") {
                    Text(issue)
                        .foregroundStyle(coordinator.focusMonitoringUnavailable ? .orange : .secondary)
                }
            }
        }
        .formStyle(.grouped)
        .padding()
        .frame(minWidth: 560, minHeight: 560)
        .onAppear {
            incomingPortDraft = String(coordinator.webhookIncomingPort)
        }
        .onChange(of: coordinator.webhookIncomingPort) { _, newValue in
            incomingPortDraft = String(newValue)
        }
    }

    private var incomingSecretStatusLabel: String {
        if coordinator.webhookIncomingSecretLoadFailed {
            return "Keychain access needed"
        }
        if coordinator.webhookIncomingSecretConfigured {
            return coordinator.webhookListenerReady ? "Listening · Secret in Keychain" : "Secret in Keychain"
        }
        if !coordinator.webhookIncomingEnabled && !coordinator.webhookIncomingSecretProbed {
            return "Not checked while disabled"
        }
        return "No secret set"
    }

    private func copyToClipboard(_ value: String, notice: String) {
        let pasteboard = NSPasteboard.general
        pasteboard.prepareForNewContents(with: .currentHostOnly)
        let item = NSPasteboardItem()
        item.setString(value, forType: .string)
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType"))
        item.setData(Data(), forType: NSPasteboard.PasteboardType("org.nspasteboard.TransientType"))
        clipboardNotice = pasteboard.writeObjects([item]) ? notice : "Could not copy to clipboard."
    }

    private func openFocusSettings() {
        guard let url = URL(string: "x-apple.systempreferences:com.apple.Focus-Settings.extension") else {
            return
        }
        NSWorkspace.shared.open(url)
    }

    private func openNotificationSettings() {
        guard
            let url = URL(
                string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension"
            )
        else {
            return
        }
        NSWorkspace.shared.open(url)
    }

    private func openInputMonitoringSettings() {
        guard
            let url = URL(
                string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
            )
        else {
            return
        }
        NSWorkspace.shared.open(url)
    }

    private func openAccessibilitySettings() {
        guard
            let url = URL(
                string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            )
        else {
            return
        }
        NSWorkspace.shared.open(url)
    }
}
