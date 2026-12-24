import Foundation

enum BypassTrigger: Equatable {
    case circle
    case rescuePhrase
    case menu

    var label: String {
        switch self {
        case .circle:
            "pointer circle"
        case .rescuePhrase:
            "rescue phrase"
        case .menu:
            "menu command"
        }
    }
}

enum ProtectionState: Equatable {
    case inputActive
    case guarded
    case bypassed(BypassTrigger)
    case unavailable(String)

    var label: String {
        switch self {
        case .inputActive:
            "Input active"
        case .guarded:
            "CatGuard armed"
        case .bypassed(let trigger):
            "Bypassed by \(trigger.label) until 5 minutes idle"
        case .unavailable(let message):
            "Protection unavailable: \(message)"
        }
    }

    enum DiagnosticState: String {
        case inputActive = "input active"
        case guarded
        case bypassed
        case unavailable

        var webhookValue: String {
            switch self {
            case .inputActive: "input_active"
            case .guarded: "guarded"
            case .bypassed: "bypassed"
            case .unavailable: "unavailable"
            }
        }
    }

    var diagnosticState: DiagnosticState {
        switch self {
        case .inputActive: .inputActive
        case .guarded: .guarded
        case .bypassed: .bypassed
        case .unavailable: .unavailable
        }
    }

    var isBypassed: Bool {
        if case .bypassed = self { return true }
        return false
    }
}
