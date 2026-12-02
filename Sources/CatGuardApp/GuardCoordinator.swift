import AppKit
import Combine
import CoreGraphics
import Foundation
import OSLog

@MainActor
final class GuardCoordinator: ObservableObject {
    @Published private(set) var protectionState: ProtectionState = .inputActive {
        didSet {
            if protectionState.diagnosticState != oldValue.diagnosticState {
                diagnosticLog.record(.protectionChanged(protectionState.diagnosticState))
            }
            if protectionState != oldValue { replanRecovery() }
        }
    }
    @Published private var activationReasons = GuardActivationReasons()
    @Published private(set) var launchAtLogin = false
    @Published var circleEnabled: Bool {
        didSet {
            defaults.set(circleEnabled, forKey: Keys.circleEnabled)
            if protectionState == .guarded {
                inputGuard.setGuarded(
                    circleEnabled: circleEnabled,
                    rescuePhrase: savedRescuePhrase
                )
            }
        }
    }
    @Published var rescuePhraseDraft = RescuePhrase.default.value
    @Published private(set) var rescuePhraseIssue: String? {
        didSet {
            if rescuePhraseIssue != oldValue { replanRecovery() }
        }
    }
    @Published private(set) var settingsMessage: String?
    @Published private(set) var focusMonitoringIssue: String?
    @Published private(set) var focusMonitoringUnavailable = false
    @Published private(set) var notificationAuthorizationStatus: SessionNotificationAuthorizationStatus =
        .checking

    var focusActive: Bool { activationReasons.focusActive }
    var manualArmActive: Bool { activationReasons.manualArmActive }

    private enum Keys {
        static let circleEnabled = "circleEnabled"
    }

    private let defaults: UserDefaults
    private let keychain: KeychainStore
    private let loginItem = LoginItemController()
    private let notifier = SessionNotifier()
    private lazy var inputGuard = PhysicalInputGuard(
        callbacks: PhysicalInputGuard.Callbacks(
            onBlockedKeyboardInput: { [weak self] in
                Task { @MainActor in self?.recordBlockedKeyboardInput() }
            },
            onBlockedPointerClick: { [weak self] in
                Task { @MainActor in self?.recordBlockedPointerClick() }
            },
            onCircle: { [weak self] in
                Task { @MainActor in self?.beginBypass(trigger: .circle) }
            },
            onRescuePhrase: { [weak self] in
                Task { @MainActor in self?.beginBypass(trigger: .rescuePhrase) }
            },
            onBypassActivity: { [weak self] in
                Task { @MainActor in self?.recordBypassActivity() }
            },
            onHealthChanged: { [weak self] in
                Task { @MainActor in self?.checkGuardHealth() }
            }
        )
    )
    private var session = GuardSessionTracker()
    private var bypassIdleTimer = BypassIdleTimer()
    private var savedRescuePhrase = RescuePhrase.default
    private var diagnosticLog = IssueDiagnostics.Log()
    private let focusLogger = Logger(subsystem: "com.firefungames.catguard", category: "Focus")
    private lazy var focusMonitor = FocusStateMonitor(
        query: { try await FocusGuardIntent.current.isEnabled },
        onUpdate: { [weak self] update in self?.handleFocusUpdate(update) }
    )
    private let maintenance = GuardMaintenanceScheduler()
    private var isRunning = false
    private var focusChangeObserver: NotificationObservation?
    private var wakeObserver: NotificationObservation?
    let updateGate = UpdateInstallationGate()
    var onUpdateSafetyChanged: (() -> Void)?
    private var healthTimer: Timer?
    private static let healthCheckInterval: TimeInterval = 30
    private var lastUnavailableRetry: TimeInterval?

    init(defaults: UserDefaults = .standard, keychain: KeychainStore = KeychainStore()) {
        self.defaults = defaults
        self.keychain = keychain
        LegacySettingsMigration.migrate(defaults: defaults, legacy: defaults.persistentDomain(forName: LegacySettingsMigration.legacyDomain) ?? [:])
        if defaults.object(forKey: Keys.circleEnabled) == nil {
            circleEnabled = true
        } else {
            circleEnabled = defaults.bool(forKey: Keys.circleEnabled)
        }

        loadRescuePhrase()
    }

    func loadRescuePhrase() {
        do {
            savedRescuePhrase = try RescuePhraseLoader.load(read: keychain.read, write: keychain.write)
            setIfChanged(\.rescuePhraseDraft, to: savedRescuePhrase.value)
            setIfChanged(\.rescuePhraseIssue, to: nil)
            if isRunning {
                if activationReasons.shouldGuard {
                    arm()
                } else {
                    do {
                        try inputGuard.start(requestPermissions: false)
                        setIfChanged(\.protectionState, to: .inputActive)
                    } catch {
                        enterRecoverableUnavailable(error)
                    }
                }
            }
        } catch {
            setIfChanged(\.rescuePhraseDraft, to: "")
            let issue = "Protection is unavailable until the saved rescue phrase can be read or explicitly replaced. Retry Keychain access in Settings. \(error.localizedDescription)"
            setIfChanged(\.rescuePhraseIssue, to: issue)
            inputGuard.setInactive()
            setIfChanged(\.protectionState, to: .unavailable(issue))
        }
    }

    func start(requestNotificationAuthorization: Bool) {
        guard !isRunning else { return }
        isRunning = true
        setIfChanged(\.launchAtLogin, to: loginItem.isEnabled)
        focusMonitor.start()
        observeFocusChanges()

        if let rescuePhraseIssue {
            setIfChanged(\.protectionState, to: .unavailable(rescuePhraseIssue))
        } else {
            do {
                try inputGuard.start()
            } catch {
                enterRecoverableUnavailable(error)
            }
        }

        Task { [weak self] in
            await self?.prepareNotifications(requestAuthorizationIfNeeded: requestNotificationAuthorization)
        }

        replanRecovery()
    }

    /// Writes a published property only when its value changes. `@Published`
    /// emits `objectWillChange` on every assignment, even an equal one, and each
    /// emission invalidates every observing view. Polling paths reassign the same
    /// values repeatedly, so unconditional writes cause needless SwiftUI work.
    private func setIfChanged<Value: Equatable>(
        _ keyPath: ReferenceWritableKeyPath<GuardCoordinator, Value>,
        to newValue: Value
    ) {
        guard self[keyPath: keyPath] != newValue else { return }
        self[keyPath: keyPath] = newValue
    }

    /// Both recovery drivers depend on `protectionState` and `rescuePhraseIssue`.
    private func replanRecovery() {
        scheduleMaintenance()
        updateHealthTimer()
    }

    /// Independent of the maintenance scheduler, which waits on Focus queries.
    /// Runs only while the tap is supposed to guard, or is being retried.
    private func updateHealthTimer() {
        let needed = isRunning && GuardRecoveryPolicy.needsHealthTimer(
            protectionState,
            rescuePhraseBlocked: rescuePhraseIssue != nil
        )
        guard needed != (healthTimer != nil) else { return }
        healthTimer?.invalidate()
        healthTimer = nil
        guard needed else { return }
        let timer = Timer(timeInterval: Self.healthCheckInterval, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.isRunning else { return }
                self.checkGuardHealth()
                self.retryUnavailableGuardIfNeeded()
            }
        }
        timer.tolerance = 5
        healthTimer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    private func scheduleMaintenance() {
        guard isRunning else { return }
        maintenance.schedule(
            focusRefreshDelay: focusMonitor.nextRefreshDelay,
            guardRetryDelay: GuardRecoveryPolicy.unavailableRetryDelay(
                protectionState,
                rescuePhraseBlocked: rescuePhraseIssue != nil,
                lastRetry: lastUnavailableRetry,
                now: ProcessInfo.processInfo.systemUptime
            ),
            isBypassed: protectionState.isBypassed
        ) { [weak self] in
            guard let self, self.isRunning else { return }
            self.retryUnavailableGuardIfNeeded()
            self.evaluateBypassIdleTimer()
            await self.focusMonitor.refreshIfNeeded()
            self.scheduleMaintenance()
        }
    }

    func stop() async {
        isRunning = false
        healthTimer?.invalidate()
        healthTimer = nil
        maintenance.cancel()
        focusMonitor.stop()
        stopObservingFocusChanges()
        inputGuard.stop()
    }

    func issueDiagnostics(context: IssueReportContext) -> IssueDiagnostics {
        #if arch(arm64)
        let architecture = IssueDiagnostics.Architecture.arm64
        #elseif arch(x86_64)
        let architecture = IssueDiagnostics.Architecture.x86_64
        #else
        let architecture = IssueDiagnostics.Architecture.unknown
        #endif

        return IssueDiagnostics(
            context: context,
            architecture: architecture,
            accessibilityGranted: CGPreflightPostEventAccess(),
            inputMonitoringGranted: CGPreflightListenEventAccess(),
            focusActive: focusActive,
            focusStateKnown: updateGate.focusStateKnown,
            focusMonitoringUnavailable: focusMonitoringUnavailable,
            manualArmActive: manualArmActive,
            protection: protectionState.diagnosticState,
            eventTap: inputGuard.diagnosticTapStatus,
            log: diagnosticLog
        )
    }

    func reportUpdateIssue(_ message: String) { setIfChanged(\.settingsMessage, to: message) }

    func setLaunchAtLogin(_ enabled: Bool) {
        do {
            try loginItem.setEnabled(enabled)
            setIfChanged(\.settingsMessage, to: nil)
        } catch {
            setIfChanged(\.settingsMessage, to: error.localizedDescription)
        }
        // Publish even an unchanged value: the toggle has already flipped and must
        // snap back when registration fails or still awaits approval.
        launchAtLogin = loginItem.isEnabled
    }

    func requestNotificationAuthorization() async {
        do {
            _ = try await notifier.requestAuthorization()
            setIfChanged(\.settingsMessage, to: nil)
        } catch {
            setIfChanged(
                \.settingsMessage,
                to: "Notification permission could not be requested: \(error.localizedDescription)"
            )
        }
        await refreshNotificationAuthorizationStatus()
    }

    func saveRescuePhrase() {
        guard let phrase = RescuePhrase(rescuePhraseDraft) else {
            setIfChanged(\.settingsMessage, to: "The rescue phrase must contain 4–32 English letters with no spaces.")
            return
        }

        do {
            try keychain.write(phrase.value)
            savedRescuePhrase = phrase
            setIfChanged(\.rescuePhraseIssue, to: nil)
            setIfChanged(\.rescuePhraseDraft, to: phrase.value)
            if protectionState == .guarded {
                inputGuard.setGuarded(
                    circleEnabled: circleEnabled,
                    rescuePhrase: savedRescuePhrase
                )
            }
            setIfChanged(\.settingsMessage, to: "Rescue phrase saved in Keychain.")
            if activationReasons.shouldGuard { arm() }
        } catch {
            setIfChanged(\.settingsMessage, to: error.localizedDescription)
        }
    }

    func beginBypass(trigger: BypassTrigger = .menu) {
        defer { updateSafetyChanged() }
        guard activationReasons.shouldGuard, protectionState == .guarded else { return }
        session.recordBypass(at: Date())
        _ = updateActivationReasons { $0.clearManualArm() }

        if focusActive {
            inputGuard.setBypassed()
            bypassIdleTimer.begin(at: Date())
            setIfChanged(\.protectionState, to: .bypassed(trigger))
        } else {
            inputGuard.setInactive()
            setIfChanged(\.protectionState, to: .inputActive)
            endSession()
        }
    }

    func activateManualGuard() {
        defer { updateSafetyChanged() }
        let transition = updateActivationReasons { $0.latchManualArm() }
        setIfChanged(\.settingsMessage, to: "Manual arm latched until a circle or the rescue phrase bypasses it.")
        if transition == .activated {
            session.begin()
        }
        guard protectionState != .guarded else { return }
        bypassIdleTimer.reset()
        arm()
    }

    func rearmFocusNow() {
        guard focusActive else { return }
        bypassIdleTimer.reset()
        arm()
    }

    private func handleFocusUpdate(_ update: FocusStateMonitor.Update) {
        defer {
            updateSafetyChanged()
            scheduleMaintenance()
        }
        switch update {
        case .state(let enabled):
            updateGate.focusStateKnown = true
            setIfChanged(\.focusMonitoringIssue, to: nil)
            setIfChanged(\.focusMonitoringUnavailable, to: false)
            applyFocusState(enabled)
        case .failure(_, let shouldFailOpen, let message):
            diagnosticLog.record(.focusCheckFailed(unavailable: shouldFailOpen))
            updateGate.focusStateKnown = false
            setIfChanged(\.focusMonitoringUnavailable, to: shouldFailOpen)
            if shouldFailOpen {
                applyFocusState(false)
                let protectionSummary =
                    manualArmActive
                    ? "The manual-arm latch remains in effect."
                    : "Input is being left active until Focus monitoring recovers."
                setIfChanged(
                    \.focusMonitoringIssue,
                    to: "CatGuard could not determine the Focus state after repeated attempts. \(protectionSummary) \(message)"
                )
            } else {
                setIfChanged(
                    \.focusMonitoringIssue,
                    to: "A Focus status check failed. CatGuard is preserving the last known state and will retry. \(message)"
                )
            }
        }
    }

    private func applyFocusState(_ enabled: Bool) {
        guard enabled != focusActive else { return }
        diagnosticLog.record(.focusChanged(active: enabled))
        let transition = updateActivationReasons { $0.setFocusActive(enabled) }
        switch transition {
        case .activated:
            session.begin()
            arm()
        case .deactivated:
            endSession()
        case .unchanged:
            break
        }
        focusLogger.notice("Focus state changed: active=\(enabled, privacy: .public), protection=\(self.protectionState.label, privacy: .public)")
    }

    private func arm() {
        guard activationReasons.shouldGuard else { return }
        if let rescuePhraseIssue {
            inputGuard.setInactive()
            setIfChanged(\.protectionState, to: .unavailable(rescuePhraseIssue))
            return
        }
        do {
            try inputGuard.start()
            inputGuard.setGuarded(
                circleEnabled: circleEnabled,
                rescuePhrase: savedRescuePhrase
            )
            setIfChanged(\.protectionState, to: .guarded)
        } catch {
            inputGuard.setInactive()
            enterRecoverableUnavailable(error)
        }
    }

    /// A permission or event-tap failure. The retry clock starts first because
    /// the state change replans maintenance from it.
    private func enterRecoverableUnavailable(_ error: Error) {
        lastUnavailableRetry = ProcessInfo.processInfo.systemUptime
        setIfChanged(\.protectionState, to: .unavailable(error.localizedDescription))
    }

    /// Mutates a copy so a no-op change does not publish.
    private func updateActivationReasons(
        _ change: (inout GuardActivationReasons) -> GuardActivationReasons.Transition
    ) -> GuardActivationReasons.Transition {
        var reasons = activationReasons
        let transition = change(&reasons)
        setIfChanged(\.activationReasons, to: reasons)
        return transition
    }

    private func endSession() {
        inputGuard.setInactive()
        bypassIdleTimer.reset()
        if let rescuePhraseIssue {
            setIfChanged(\.protectionState, to: .unavailable(rescuePhraseIssue))
        } else {
            setIfChanged(\.protectionState, to: .inputActive)
        }

        guard let report = session.end() else { return }
        Task { [weak self] in
            guard let self else { return }
            let authorizationStatus = await notifier.authorizationStatus()
            setIfChanged(\.notificationAuthorizationStatus, to: authorizationStatus)
            guard authorizationStatus == .enabled else { return }

            do {
                try await notifier.notify(report: report)
            } catch {
                setIfChanged(
                    \.settingsMessage,
                    to: "The session report could not be delivered: \(error.localizedDescription)"
                )
            }
        }
    }

    private func prepareNotifications(requestAuthorizationIfNeeded: Bool) async {
        await refreshNotificationAuthorizationStatus()
        guard requestAuthorizationIfNeeded, notificationAuthorizationStatus == .notRequested else {
            return
        }
        await requestNotificationAuthorization()
    }

    private func refreshNotificationAuthorizationStatus() async {
        setIfChanged(\.notificationAuthorizationStatus, to: await notifier.authorizationStatus())
    }

    private func retryUnavailableGuardIfNeeded() {
        guard GuardRecoveryPolicy.unavailableRetryDelay(
            protectionState,
            rescuePhraseBlocked: rescuePhraseIssue != nil,
            lastRetry: lastUnavailableRetry,
            now: ProcessInfo.processInfo.systemUptime
        ) == 0 else { return }

        do {
            try inputGuard.start(requestPermissions: false)
            if activationReasons.shouldGuard {
                inputGuard.setGuarded(
                    circleEnabled: circleEnabled,
                    rescuePhrase: savedRescuePhrase
                )
                setIfChanged(\.protectionState, to: .guarded)
            } else {
                setIfChanged(\.protectionState, to: .inputActive)
            }
        } catch {
            enterRecoverableUnavailable(error)
        }
    }

    private func updateSafetyChanged() {
        updateGate.protectionRequested = activationReasons.shouldGuard
        onUpdateSafetyChanged?()
    }

    private func checkGuardHealth() {
        guard rescuePhraseIssue == nil else { return }
        if case .unavailable = protectionState { return }
        do {
            try inputGuard.checkHealth()
        } catch {
            inputGuard.stop()
            enterRecoverableUnavailable(error)
        }
    }

    private func evaluateBypassIdleTimer() {
        guard focusActive,
            protectionState.isBypassed,
            bypassIdleTimer.shouldRearm(at: Date())
        else { return }
        rearmFocusNow()
    }

    private func recordBlockedKeyboardInput() {
        session.recordBlockedKeyboardInputs()
    }

    private func recordBlockedPointerClick() {
        session.recordBlockedPointerClick()
    }

    private func recordBypassActivity() {
        guard protectionState.isBypassed else { return }
        bypassIdleTimer.recordActivity(at: Date())
    }

    private func observeFocusChanges() {
        guard focusChangeObserver == nil else { return }
        focusChangeObserver = NotificationObservation(
            name: FocusGuardIntentNotification.didPerform
        ) { [weak self] notification in
            guard let enabled = notification.userInfo?[FocusGuardIntentNotification.enabledKey] as? Bool else {
                return
            }
            MainActor.assumeIsolated {
                guard let self else { return }
                self.focusLogger.notice("Focus callback: enabled=\(enabled, privacy: .public)")
                self.focusMonitor.receive(enabled)
            }
        }
        wakeObserver = NotificationObservation(
            center: NSWorkspace.shared.notificationCenter,
            name: NSWorkspace.didWakeNotification
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                await self.focusMonitor.refresh()
                self.scheduleMaintenance()
            }
        }
    }

    private func stopObservingFocusChanges() {
        focusChangeObserver = nil
        wakeObserver = nil
    }
}
