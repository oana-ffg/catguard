import Foundation
import Testing

@testable import CatGuardCore

@Suite("Guard activation reasons")
struct GuardActivationReasonsTests {
    @Test("Manual arm survives Focus changes")
    func manualArmSurvivesFocusChanges() {
        var reasons = GuardActivationReasons()

        let manualArmTransition = reasons.latchManualArm()
        let focusActivationTransition = reasons.setFocusActive(true)
        let focusDeactivationTransition = reasons.setFocusActive(false)

        #expect(manualArmTransition == .activated)
        #expect(focusActivationTransition == .unchanged)
        #expect(focusDeactivationTransition == .unchanged)
        #expect(reasons.shouldGuard)
        #expect(reasons.manualArmActive)
    }

    @Test("Clearing manual arm disarms without Focus")
    func clearingManualArmDisarmsWithoutFocus() {
        var reasons = GuardActivationReasons()
        _ = reasons.latchManualArm()

        let transition = reasons.clearManualArm()

        #expect(transition == .deactivated)
        #expect(!reasons.shouldGuard)
    }

    @Test("Clearing manual arm leaves Focus protection active")
    func clearingManualArmLeavesFocusProtectionActive() {
        var reasons = GuardActivationReasons()
        _ = reasons.setFocusActive(true)
        _ = reasons.latchManualArm()

        let transition = reasons.clearManualArm()

        #expect(transition == .unchanged)
        #expect(reasons.shouldGuard)
        #expect(reasons.focusActive)
        #expect(!reasons.manualArmActive)
    }

    @Test("Independent remote sources do not disarm Focus or each other")
    func independentRemoteSourcesDoNotInterfere() {
        var reasons = GuardActivationReasons()

        #expect(reasons.setFocusActive(true) == .activated)
        let addDetector = reasons.setRemoteSource("cat-desk-detector", active: true)
        #expect(addDetector == .init(transition: .unchanged, becameActive: true, sourcesChanged: true))
        #expect(reasons.activeRemoteSources == ["cat-desk-detector"])

        // Refreshing an already-active source does NOT mark becameActive or sourcesChanged.
        let refreshDetector = reasons.setRemoteSource("cat-desk-detector", active: true)
        #expect(refreshDetector == .init(transition: .unchanged, becameActive: false, sourcesChanged: false))

        // Turning off detector leaves Focus active.
        let removeDetector = reasons.setRemoteSource("cat-desk-detector", active: false)
        #expect(removeDetector == .init(transition: .unchanged, becameActive: false, sourcesChanged: true))
        #expect(reasons.shouldGuard)
        #expect(reasons.focusActive)

        // Two remote sources: turning off one leaves the other active.
        #expect(reasons.setFocusActive(false) == .deactivated)
        #expect(reasons.setRemoteSource("focus-brunnr", active: true).transition == .activated)
        #expect(reasons.setRemoteSource("cat-desk-detector", active: true).transition == .unchanged)
        #expect(reasons.hasAutoRearmSource)

        #expect(reasons.setRemoteSource("cat-desk-detector", active: false).transition == .unchanged)
        #expect(reasons.shouldGuard)
        #expect(reasons.activeRemoteSources == ["focus-brunnr"])

        #expect(reasons.setRemoteSource("focus-brunnr", active: false).transition == .deactivated)
        #expect(!reasons.shouldGuard)
        #expect(!reasons.hasAutoRearmSource)
    }

    @Test("Remote source TTL expires cleanly and reports next delay")
    func remoteSourceTTLExpiry() {
        var reasons = GuardActivationReasons()
        let start = Date(timeIntervalSince1970: 1_000)

        #expect(
            reasons.setRemoteSource("cat-desk-detector", active: true, expiresAt: start.addingTimeInterval(30)).transition
                == .activated
        )
        #expect(reasons.nextRemoteExpiryDelay(at: start.addingTimeInterval(10)) == 20)

        let early = reasons.expireRemoteSources(at: start.addingTimeInterval(29))
        #expect(early.transition == .unchanged)
        #expect(early.expiredSources.isEmpty)
        #expect(reasons.shouldGuard)

        let expired = reasons.expireRemoteSources(at: start.addingTimeInterval(30))
        #expect(expired.transition == .deactivated)
        #expect(expired.expiredSources == ["cat-desk-detector"])
        #expect(!reasons.shouldGuard)
        #expect(reasons.nextRemoteExpiryDelay(at: start.addingTimeInterval(31)) == nil)
    }

    @Test("Clear all remote sources preserves Focus and Manual Arm")
    func clearAllRemoteSources() {
        var reasons = GuardActivationReasons()
        #expect(reasons.setRemoteSource("a", active: true).transition == .activated)
        #expect(reasons.setRemoteSource("b", active: true).transition == .unchanged)
        #expect(reasons.clearAllRemoteSources() == .deactivated)
        #expect(reasons.activeRemoteSources.isEmpty)

        #expect(reasons.latchManualArm() == .activated)
        #expect(reasons.setRemoteSource("a", active: true).transition == .unchanged)
        #expect(reasons.clearAllRemoteSources() == .unchanged)
        #expect(reasons.shouldGuard)
        #expect(reasons.manualArmActive)
    }
}
