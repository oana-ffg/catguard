import Foundation

struct IssueDiagnostics {
    enum Architecture: String {
        case arm64, x86_64, unknown
    }

    enum EventTap: String {
        case stopped, invalid, disabled, enabled
    }

    enum Event {
        case focusChanged(active: Bool)
        case focusCheckFailed(unavailable: Bool)
        case remoteTriggerChanged(activeCount: Int)
        case protectionChanged(ProtectionState.DiagnosticState)

        var text: String {
            switch self {
            case .focusChanged(let active):
                "Focus filter became \(active ? "active" : "inactive")."
            case .focusCheckFailed(let unavailable):
                "Focus check failed. \(unavailable ? "Focus monitoring unavailable." : "Retry scheduled.")"
            case .remoteTriggerChanged(let activeCount):
                "Remote triggers active: \(activeCount)."
            case .protectionChanged(let state):
                "Protection changed to \(state.rawValue)."
            }
        }
    }

    struct Log {
        private static let capacity = 64
        private(set) var events: [Event] = []

        // Events can only contain allowlisted values. Never import free-form
        // unified logs, error messages, or input/session records.
        mutating func record(_ event: Event) {
            if events.count == Self.capacity { events.removeFirst() }
            events.append(event)
        }
    }

    let context: IssueReportContext
    let architecture: Architecture
    let accessibilityGranted: Bool
    let inputMonitoringGranted: Bool
    let focusActive: Bool
    let focusStateKnown: Bool
    let focusMonitoringUnavailable: Bool
    let manualArmActive: Bool
    let webhookListenerEnabled: Bool
    let activeRemoteSourceCount: Int
    let protection: ProtectionState.DiagnosticState
    let eventTap: EventTap
    let log: Log

    init(
        context: IssueReportContext,
        architecture: Architecture,
        accessibilityGranted: Bool,
        inputMonitoringGranted: Bool,
        focusActive: Bool,
        focusStateKnown: Bool,
        focusMonitoringUnavailable: Bool,
        manualArmActive: Bool,
        webhookListenerEnabled: Bool = false,
        activeRemoteSourceCount: Int = 0,
        protection: ProtectionState.DiagnosticState,
        eventTap: EventTap,
        log: Log
    ) {
        self.context = context
        self.architecture = architecture
        self.accessibilityGranted = accessibilityGranted
        self.inputMonitoringGranted = inputMonitoringGranted
        self.focusActive = focusActive
        self.focusStateKnown = focusStateKnown
        self.focusMonitoringUnavailable = focusMonitoringUnavailable
        self.manualArmActive = manualArmActive
        self.webhookListenerEnabled = webhookListenerEnabled
        self.activeRemoteSourceCount = activeRemoteSourceCount
        self.protection = protection
        self.eventTap = eventTap
        self.log = log
    }

    func preview() -> String? {
        let focus = focusStateKnown ? (focusActive ? "active" : "inactive") : "unknown"
        let fields = [
            "CatGuard version: \(context.appVersion)",
            "macOS version: \(context.os)",
            "Architecture: \(architecture.rawValue)",
            "Accessibility: \(accessibilityGranted ? "granted" : "not granted")",
            "Input Monitoring: \(inputMonitoringGranted ? "granted" : "not granted")",
            "Focus filter: \(focusMonitoringUnavailable ? "unavailable" : focus)",
            "Manual arm: \(manualArmActive ? "active" : "inactive")",
            "Webhook listener: \(webhookListenerEnabled ? "enabled" : "disabled")",
            "Active remote triggers: \(activeRemoteSourceCount)",
            "Protection: \(protection.rawValue)",
            "Event tap: \(eventTap.rawValue)",
            "",
            "Recent CatGuard events",
        ]
        let entries = log.events.isEmpty ? ["No events recorded."] : log.events.map(\.text)
        let text = (fields + entries).joined(separator: "\n")
        // The fixed vocabulary and bounded history leave room for JSON
        // escaping even with a maximum-length report description.
        return text.utf8.count <= IssueReportDetails.logByteLimit ? text : nil
    }
}
