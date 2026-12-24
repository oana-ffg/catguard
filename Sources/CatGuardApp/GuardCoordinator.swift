import AppKit
import Combine
import CoreGraphics
import Foundation
import OSLog

/// Thread-safe holder for the incoming webhook shared secret and its rotation
/// generation so in-flight requests verified under an old secret or before
/// disabling incoming webhooks can never be applied after clearing.
private final class AtomicSecretBox: @unchecked Sendable {
    private let lock = NSLock()
    private var secret: String?
    private var generation: UInt64 = 0

    func snapshot() -> WebhookServer.SecretSnapshot {
        lock.withLock {
            WebhookServer.SecretSnapshot(secret: secret, generation: generation)
        }
    }

    func currentGeneration() -> UInt64 {
        lock.withLock { generation }
    }

    func get() -> String? {
        lock.withLock { secret }
    }

    func set(_ newValue: String?) {
        lock.withLock {
            if secret != newValue {
                generation &+= 1
            }
            secret = newValue
        }
    }

    func bumpGeneration() {
        lock.withLock { generation &+= 1 }
    }
}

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

    // MARK: - Webhooks
    @Published private(set) var webhookIncomingEnabled = false
    @Published private(set) var webhookIncomingPort: UInt16 = WebhookAuth.defaultPort
    @Published private(set) var webhookIncomingSecretConfigured = false
    @Published private(set) var webhookIncomingSecretProbed = false
    @Published private(set) var webhookIncomingSecretIssue: String?
    @Published private(set) var webhookTargetsLoadIssue: String?
    @Published private(set) var webhookListenerReady = false
    @Published private(set) var webhookSendManualArm = false
    @Published private(set) var webhookTargets: [WebhookTargetConfig] = []
    @Published private(set) var webhookStatusMessage: String?
    /// Transient Settings form validation feedback; never shown in the status bar menu.
    @Published private(set) var webhookFormIssue: String?
    @Published private(set) var webhookListenerIssue: String?
    @Published private(set) var webhookTargetIssues: [UUID: String] = [:]

    var focusActive: Bool { activationReasons.focusActive }
    var manualArmActive: Bool { activationReasons.manualArmActive }
    var shouldGuard: Bool { activationReasons.shouldGuard }
    var activeRemoteSources: [String] { activationReasons.activeRemoteSources }
    var hasAutoRearmSource: Bool { activationReasons.hasAutoRearmSource }
    var webhookIncomingSecretLoadFailed: Bool { webhookIncomingSecretIssue != nil }

    var webhookIssueSummary: String? {
        if let webhookListenerIssue { return webhookListenerIssue }
        if webhookIncomingEnabled, let webhookIncomingSecretIssue { return webhookIncomingSecretIssue }
        if let webhookTargetsLoadIssue { return webhookTargetsLoadIssue }
        return webhookTargets.compactMap { webhookTargetIssues[$0.id] }.first
    }

    private enum Keys {
        static let circleEnabled = "circleEnabled"
    }

    private let defaults: UserDefaults
    private let keychain: KeychainStore
    private let webhookStore: WebhookSettingsStore
    private let incomingSecretBox = AtomicSecretBox()
    private var targetSecretCache: [UUID: String] = [:]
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
    private lazy var webhookServer = WebhookServer(
        handlers: WebhookServer.Handlers(
            secretProvider: { [incomingSecretBox] in incomingSecretBox.snapshot() },
            onGuardRequest: { [weak self] request, generation in
                await MainActor.run {
                    guard let self else { return nil }
                    return self.handleIncomingWebhook(request, secretGeneration: generation)
                }
            },
            onStatusRequest: { [weak self] generation in
                await MainActor.run {
                    guard let self else { return nil }
                    guard self.isRunning, self.webhookIncomingEnabled,
                        generation == self.incomingSecretBox.currentGeneration()
                    else { return nil }
                    return self.webhookStatusSnapshot()
                }
            },
            onListenerReady: { [weak self] _ in
                Task { @MainActor [weak self] in
                    guard let self else { return }
                    self.listenerRetryAttempt = 0
                    self.listenerRetryTimer?.invalidate()
                    self.listenerRetryTimer = nil
                    self.setIfChanged(\.webhookListenerReady, to: true)
                    self.setIfChanged(\.webhookListenerIssue, to: nil)
                }
            },
            onListenerError: { [weak self] message in
                Task { @MainActor [weak self] in
                    guard let self else { return }
                    self.setIfChanged(\.webhookListenerReady, to: false)
                    self.setIfChanged(\.webhookListenerIssue, to: message)
                    self.scheduleWebhookListenerRetry()
                }
            }
        )
    )
    private lazy var webhookDispatcher = WebhookDispatcher { [weak self] targetID, errorMessage in
        Task { @MainActor [weak self] in
            guard let self else { return }
            guard self.webhookTargets.contains(where: { $0.id == targetID }) else { return }
            self.setTargetIssue(errorMessage, for: targetID)
        }
    }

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
    private var remoteExpiryTimer: Timer?
    private var listenerRetryTimer: Timer?
    private var listenerRetryAttempt = 0
    private static let healthCheckInterval: TimeInterval = 30
    private var lastUnavailableRetry: TimeInterval?

    init(defaults: UserDefaults = .standard, keychain: KeychainStore = KeychainStore()) {
        self.defaults = defaults
        self.keychain = keychain
        self.webhookStore = WebhookSettingsStore(defaults: defaults)
        LegacySettingsMigration.migrate(
            defaults: defaults,
            legacy: defaults.persistentDomain(forName: LegacySettingsMigration.legacyDomain) ?? [:]
        )
        if defaults.object(forKey: Keys.circleEnabled) == nil {
            circleEnabled = true
        } else {
            circleEnabled = defaults.bool(forKey: Keys.circleEnabled)
        }

        loadRescuePhrase()
        loadWebhookSettings()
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
            let issue =
                "Protection is unavailable until the saved rescue phrase can be read or explicitly replaced. Retry Keychain access in Settings. \(error.localizedDescription)"
            setIfChanged(\.rescuePhraseIssue, to: issue)
            inputGuard.setInactive()
            setIfChanged(\.protectionState, to: .unavailable(issue))
        }
    }

    private func loadWebhookSettings() {
        webhookIncomingEnabled = webhookStore.incomingEnabled
        webhookIncomingPort = webhookStore.incomingPort
        webhookSendManualArm = webhookStore.sendManualArm
        do {
            webhookTargets = try webhookStore.loadTargets()
            webhookTargetsLoadIssue = nil
        } catch {
            webhookTargets = []
            webhookTargetsLoadIssue = "Saved webhook targets could not be read: \(error.localizedDescription)"
        }

        // Only probe webhook Keychain items at startup when webhooks are actively configured,
        // avoiding unexpected Keychain prompts for users who don't use webhooks.
        if webhookIncomingEnabled {
            refreshIncomingWebhookSecret()
        }
        preloadEnabledTargetSecrets()
    }

    func refreshIncomingWebhookSecret() {
        setIfChanged(\.webhookIncomingSecretProbed, to: true)
        do {
            let secret = try webhookStore.readIncomingSecret()
            let valid = secret.flatMap { $0.isEmpty ? nil : $0 }
            incomingSecretBox.set(valid)
            setIfChanged(\.webhookIncomingSecretConfigured, to: valid != nil)
            setIfChanged(\.webhookIncomingSecretIssue, to: nil)
            reconcileWebhookListener()
        } catch {
            incomingSecretBox.set(nil)
            setIfChanged(\.webhookIncomingSecretConfigured, to: false)
            setIfChanged(
                \.webhookIncomingSecretIssue,
                to: "Incoming webhook secret could not be read from Keychain. Use Retry Keychain Access in Settings. \(error.localizedDescription)"
            )
        }
    }

    private func setTargetIssue(_ issue: String?, for id: UUID) {
        if let issue {
            guard webhookTargetIssues[id] != issue else { return }
            webhookTargetIssues[id] = issue
        } else {
            guard webhookTargetIssues[id] != nil else { return }
            webhookTargetIssues.removeValue(forKey: id)
        }
    }

    private func preloadEnabledTargetSecrets() {
        for target in webhookTargets where target.enabled {
            loadTargetSecretIntoCache(target)
        }
    }

    @discardableResult
    private func loadTargetSecretIntoCache(_ target: WebhookTargetConfig) -> String? {
        if let cached = targetSecretCache[target.id], !cached.isEmpty {
            return cached
        }
        do {
            guard let secret = try webhookStore.readTargetSecret(id: target.id), !secret.isEmpty else {
                setTargetIssue("Webhook “\(target.name)” is missing its Keychain secret.", for: target.id)
                return nil
            }
            targetSecretCache[target.id] = secret
            if webhookTargetIssues[target.id]?.contains("Keychain") == true {
                setTargetIssue(nil, for: target.id)
            }
            return secret
        } catch {
            setTargetIssue(
                "Webhook “\(target.name)” secret could not be read from Keychain: \(error.localizedDescription)",
                for: target.id
            )
            return nil
        }
    }

    func start(requestNotificationAuthorization: Bool) {
        guard !isRunning else { return }
        isRunning = true
        setIfChanged(\.launchAtLogin, to: loginItem.isEnabled)
        focusMonitor.start()
        observeFocusChanges()
        reconcileWebhookListener()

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
        scheduleRemoteExpiryTimer()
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
                self.expireRemoteSourcesIfNeeded()
            }
        }
        timer.tolerance = 5
        healthTimer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    /// Dedicated one-shot timer for remote webhook TTL expiry so expiration can
    /// never stall behind a hung Focus query.
    private func scheduleRemoteExpiryTimer() {
        remoteExpiryTimer?.invalidate()
        remoteExpiryTimer = nil
        guard isRunning, let delay = activationReasons.nextRemoteExpiryDelay(at: Date()) else {
            return
        }
        let timer = Timer(timeInterval: max(0.05, delay), repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.isRunning else { return }
                self.expireRemoteSourcesIfNeeded()
                self.scheduleRemoteExpiryTimer()
            }
        }
        remoteExpiryTimer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    private func scheduleWebhookListenerRetry() {
        listenerRetryTimer?.invalidate()
        listenerRetryTimer = nil
        guard isRunning, webhookIncomingEnabled, !webhookIncomingSecretLoadFailed,
            incomingSecretBox.get() != nil
        else { return }
        listenerRetryAttempt += 1
        let delay = min(60.0, 2.0 * pow(2.0, Double(min(listenerRetryAttempt - 1, 5))))
        let timer = Timer(timeInterval: delay, repeats: false) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.isRunning else { return }
                self.reconcileWebhookListener()
            }
        }
        listenerRetryTimer = timer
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
            remoteExpiryDelay: activationReasons.nextRemoteExpiryDelay(at: Date()),
            isBypassed: protectionState.isBypassed
        ) { [weak self] in
            guard let self, self.isRunning else { return }
            self.retryUnavailableGuardIfNeeded()
            self.expireRemoteSourcesIfNeeded()
            self.evaluateBypassIdleTimer()
            await self.focusMonitor.refreshIfNeeded()
            self.scheduleMaintenance()
        }
    }

    func stop() async {
        isRunning = false
        // Restore physical input immediately before any bounded network shutdown.
        inputGuard.stop()
        healthTimer?.invalidate()
        healthTimer = nil
        remoteExpiryTimer?.invalidate()
        remoteExpiryTimer = nil
        listenerRetryTimer?.invalidate()
        listenerRetryTimer = nil
        maintenance.cancel()
        focusMonitor.stop()
        stopObservingFocusChanges()
        incomingSecretBox.bumpGeneration()
        webhookServer.stop()
        setIfChanged(\.webhookListenerReady, to: false)
        await webhookDispatcher.shutdown()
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
            webhookListenerEnabled: webhookIncomingEnabled,
            activeRemoteSourceCount: activeRemoteSources.count,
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

    // MARK: - Webhook Configuration

    func setWebhookIncomingEnabled(_ enabled: Bool) {
        if enabled, !webhookIncomingSecretConfigured {
            refreshIncomingWebhookSecret()
        }
        webhookIncomingEnabled = enabled
        webhookStore.incomingEnabled = enabled
        setIfChanged(\.webhookStatusMessage, to: nil)
        setIfChanged(\.webhookFormIssue, to: nil)
        if !enabled {
            incomingSecretBox.bumpGeneration()
            listenerRetryTimer?.invalidate()
            listenerRetryTimer = nil
            setIfChanged(\.webhookListenerIssue, to: nil)
            setIfChanged(\.webhookListenerReady, to: false)
            clearRemoteSources()
        }
        reconcileWebhookListener()
    }

    func setWebhookIncomingPort(_ portString: String) {
        let trimmed = portString.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let parsed = UInt16(trimmed), parsed >= 1024 else {
            setIfChanged(\.webhookFormIssue, to: "Enter a port between 1024 and 65535.")
            return
        }
        webhookIncomingPort = parsed
        webhookStore.incomingPort = parsed
        setIfChanged(\.webhookFormIssue, to: nil)
        setIfChanged(\.webhookStatusMessage, to: "Webhook port set to \(parsed).")
        reconcileWebhookListener()
    }

    func generateIncomingWebhookSecret() -> String? {
        let secret = WebhookAuth.generateSecret()
        let wasConfigured = webhookIncomingSecretConfigured
        do {
            try webhookStore.writeIncomingSecret(secret)
            incomingSecretBox.set(secret)
            setIfChanged(\.webhookIncomingSecretProbed, to: true)
            setIfChanged(\.webhookIncomingSecretConfigured, to: true)
            setIfChanged(\.webhookIncomingSecretIssue, to: nil)
            setIfChanged(\.webhookFormIssue, to: nil)
            setIfChanged(\.webhookStatusMessage, to: "Generated new incoming webhook secret in Keychain.")
            if wasConfigured {
                clearRemoteSources()
            }
            reconcileWebhookListener()
            return secret
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not save incoming webhook secret: \(error.localizedDescription)")
            return nil
        }
    }

    func saveIncomingWebhookSecret(_ candidate: String) {
        let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.utf8.count >= 16 else {
            setIfChanged(\.webhookFormIssue, to: "Webhook secret must be at least 16 characters.")
            return
        }
        let previous = incomingSecretBox.get()
        do {
            try webhookStore.writeIncomingSecret(trimmed)
            incomingSecretBox.set(trimmed)
            setIfChanged(\.webhookIncomingSecretProbed, to: true)
            setIfChanged(\.webhookIncomingSecretConfigured, to: true)
            setIfChanged(\.webhookIncomingSecretIssue, to: nil)
            setIfChanged(\.webhookFormIssue, to: nil)
            setIfChanged(\.webhookStatusMessage, to: "Incoming webhook secret saved in Keychain.")
            if let previous, previous != trimmed {
                clearRemoteSources()
            }
            reconcileWebhookListener()
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not save incoming webhook secret: \(error.localizedDescription)")
        }
    }

    func readIncomingWebhookSecretForCopy() -> String? {
        if let cached = incomingSecretBox.get(), !cached.isEmpty {
            return cached
        }
        refreshIncomingWebhookSecret()
        return incomingSecretBox.get()
    }

    func setWebhookSendManualArm(_ enabled: Bool) {
        webhookSendManualArm = enabled
        webhookStore.sendManualArm = enabled
        reconcileOutgoingWebhooks()
    }

    func resetCorruptWebhookTargets() {
        do {
            try webhookStore.saveTargets([])
            webhookTargets = []
            setIfChanged(\.webhookTargetsLoadIssue, to: nil)
            setIfChanged(\.webhookFormIssue, to: nil)
            setIfChanged(\.webhookStatusMessage, to: "Cleared unreadable webhook targets list.")
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not reset webhook targets: \(error.localizedDescription)")
        }
    }

    func addWebhookTarget(name: String, baseURL: String, sourceID: String, secret: String) -> Bool {
        if webhookTargetsLoadIssue != nil {
            setIfChanged(
                \.webhookFormIssue,
                to: "Saved webhook targets could not be decoded. Reset the corrupt list first before adding new targets."
            )
            return false
        }
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSource = sourceID.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSecret = secret.trimmingCharacters(in: .whitespacesAndNewlines)

        guard !trimmedName.isEmpty else {
            setIfChanged(\.webhookFormIssue, to: "Enter a name for the webhook target.")
            return false
        }
        guard let normalizedURL = WebhookURLValidator.normalizedBaseURL(baseURL) else {
            setIfChanged(
                \.webhookFormIssue,
                to: "Enter an https:// URL or a private LAN http:// IP (RFC 1918 / loopback / link-local), single-label, or .local host."
            )
            return false
        }
        guard WebhookGuardRequest.isValidSource(trimmedSource) else {
            setIfChanged(\.webhookFormIssue, to: "Source ID must be 1–64 ASCII letters, digits, '.', '_', or '-'.")
            return false
        }
        guard trimmedSecret.utf8.count >= 16 else {
            setIfChanged(\.webhookFormIssue, to: "Target shared secret must be at least 16 characters.")
            return false
        }

        let target = WebhookTargetConfig(
            name: trimmedName,
            baseURL: normalizedURL.absoluteString,
            sourceID: trimmedSource,
            enabled: true
        )
        do {
            try webhookStore.writeTargetSecret(trimmedSecret, id: target.id)
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not save webhook target secret: \(error.localizedDescription)")
            return false
        }

        var updated = webhookTargets
        updated.append(target)
        do {
            try webhookStore.saveTargets(updated)
            targetSecretCache[target.id] = trimmedSecret
            webhookTargets = updated
            setIfChanged(\.webhookFormIssue, to: nil)
            setIfChanged(\.webhookStatusMessage, to: "Added webhook target “\(target.name)”.")
            reconcileOutgoingWebhooks()
            return true
        } catch {
            var message = "Could not save webhook target: \(error.localizedDescription)"
            do {
                try webhookStore.deleteTargetSecret(id: target.id)
            } catch let cleanupError {
                message += " (Keychain cleanup also failed: \(cleanupError.localizedDescription))"
            }
            setIfChanged(\.webhookFormIssue, to: message)
            return false
        }
    }

    func setWebhookTargetEnabled(id: UUID, enabled: Bool) {
        guard let index = webhookTargets.firstIndex(where: { $0.id == id }) else { return }
        var updated = webhookTargets
        updated[index].enabled = enabled
        do {
            try webhookStore.saveTargets(updated)
            webhookTargets = updated
            if enabled {
                _ = loadTargetSecretIntoCache(updated[index])
            } else {
                setTargetIssue(nil, for: id)
            }
            setIfChanged(\.webhookFormIssue, to: nil)
            reconcileOutgoingWebhooks()
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not update webhook target: \(error.localizedDescription)")
        }
    }

    func removeWebhookTarget(id: UUID) {
        guard let existing = webhookTargets.first(where: { $0.id == id }) else { return }
        let updated = webhookTargets.filter { $0.id != id }
        do {
            try webhookStore.saveTargets(updated)
        } catch {
            setIfChanged(\.webhookFormIssue, to: "Could not remove webhook target: \(error.localizedDescription)")
            return
        }

        webhookTargets = updated
        setTargetIssue(nil, for: id)
        reconcileOutgoingWebhooks()
        targetSecretCache.removeValue(forKey: id)

        do {
            try webhookStore.deleteTargetSecret(id: id)
            setIfChanged(\.webhookFormIssue, to: nil)
            setIfChanged(\.webhookStatusMessage, to: "Removed webhook target “\(existing.name)”.")
        } catch {
            setIfChanged(
                \.webhookFormIssue,
                to: "Removed “\(existing.name)”, but its Keychain secret could not be deleted: \(error.localizedDescription)"
            )
        }
    }

    func testWebhookTarget(id: UUID) {
        guard let target = webhookTargets.first(where: { $0.id == id }) else { return }
        guard let secret = loadTargetSecretIntoCache(target) else { return }

        setTargetIssue(nil, for: id)
        setIfChanged(\.webhookStatusMessage, to: "Testing “\(target.name)”…")
        Task { [weak self] in
            do {
                let status = try await WebhookDispatcher.testConnection(baseURL: target.baseURL, secret: secret)
                guard let self, self.webhookTargets.contains(where: { $0.id == id }) else { return }
                self.setTargetIssue(nil, for: id)
                self.setIfChanged(
                    \.webhookStatusMessage,
                    to: "Connected to “\(target.name)” (\(status.platform) \(status.appVersion), \(status.protection))."
                )
                // Re-trigger delivery if this target had stopped after an earlier 4xx failure.
                self.reconcileOutgoingWebhooks()
            } catch {
                guard let self, self.webhookTargets.contains(where: { $0.id == id }) else { return }
                self.setIfChanged(\.webhookStatusMessage, to: nil)
                self.setTargetIssue("Test failed for “\(target.name)”: \(error.localizedDescription)", for: id)
            }
        }
    }

    private func reconcileWebhookListener() {
        guard isRunning else { return }
        guard webhookIncomingEnabled else {
            webhookServer.stop()
            setIfChanged(\.webhookListenerReady, to: false)
            return
        }
        guard !webhookIncomingSecretLoadFailed else {
            webhookServer.stop()
            setIfChanged(\.webhookListenerReady, to: false)
            return
        }
        guard let secret = incomingSecretBox.get(), !secret.isEmpty else {
            webhookServer.stop()
            setIfChanged(\.webhookListenerReady, to: false)
            setIfChanged(\.webhookListenerIssue, to: "Generate or save an incoming webhook secret before listening.")
            return
        }
        webhookServer.start(port: webhookIncomingPort)
    }

    private func handleIncomingWebhook(
        _ request: WebhookGuardRequest,
        secretGeneration: UInt64
    ) -> WebhookGuardResponse? {
        guard isRunning, webhookIncomingEnabled,
            secretGeneration == incomingSecretBox.currentGeneration()
        else {
            return nil
        }

        defer {
            updateSafetyChanged()
            scheduleMaintenance()
            scheduleRemoteExpiryTimer()
        }

        let expiresAt = request.effectiveTTLSeconds.map { Date().addingTimeInterval(TimeInterval($0)) }
        let update = updateActivationReasonsWithValue {
            $0.setRemoteSource(request.source, active: request.action == .on, expiresAt: expiresAt)
        }
        if update.sourcesChanged {
            diagnosticLog.record(.remoteTriggerChanged(activeCount: activationReasons.activeRemoteSources.count))
        }

        switch update.transition {
        case .activated:
            session.begin()
            bypassIdleTimer.reset()
            arm()
        case .deactivated:
            endSession()
        case .unchanged:
            if request.shouldOverrideBypass(becameActive: update.becameActive), protectionState.isBypassed {
                bypassIdleTimer.reset()
                arm()
            }
        }

        return WebhookGuardResponse(
            source: request.source,
            action: request.action,
            protection: protectionState.diagnosticState.webhookValue,
            activeSources: activationReasons.activeRemoteSources
        )
    }

    private func webhookStatusSnapshot() -> WebhookStatusResponse {
        let appVersion = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
        return WebhookStatusResponse(
            platform: "macos",
            appVersion: appVersion,
            protection: protectionState.diagnosticState.webhookValue,
            focusActive: focusActive,
            manualArmActive: manualArmActive,
            activeSources: activationReasons.activeRemoteSources
        )
    }

    func clearRemoteSources() {
        defer {
            updateSafetyChanged()
            scheduleMaintenance()
            scheduleRemoteExpiryTimer()
        }
        let hadSources = !activationReasons.activeRemoteSources.isEmpty
        let transition = updateActivationReasons { $0.clearAllRemoteSources() }
        if hadSources {
            diagnosticLog.record(.remoteTriggerChanged(activeCount: 0))
        }
        if transition == .deactivated {
            endSession()
        }
    }

    private func expireRemoteSourcesIfNeeded() {
        let result = updateActivationReasonsWithValue { $0.expireRemoteSources(at: Date()) }
        guard !result.expiredSources.isEmpty else { return }
        diagnosticLog.record(.remoteTriggerChanged(activeCount: activationReasons.activeRemoteSources.count))
        if result.transition == .deactivated {
            endSession()
        }
        updateSafetyChanged()
    }

    /// Reconciles all enabled outgoing webhook targets against the current local
    /// guard state using cached target secrets (never blocking the main thread on Keychain).
    private func reconcileOutgoingWebhooks() {
        guard isRunning else { return }
        let effectiveActive = focusActive || (webhookSendManualArm && manualArmActive)
        var deliveries: [WebhookDispatcher.TargetDelivery] = []
        for target in webhookTargets where target.enabled {
            guard let secret = targetSecretCache[target.id], !secret.isEmpty else {
                if webhookTargetIssues[target.id] == nil {
                    setTargetIssue("Webhook “\(target.name)” is missing its Keychain secret.", for: target.id)
                }
                continue
            }
            deliveries.append(
                WebhookDispatcher.TargetDelivery(
                    id: target.id,
                    name: target.name,
                    baseURL: target.baseURL,
                    sourceID: target.sourceID,
                    secret: secret
                )
            )
        }
        Task { [webhookDispatcher] in
            await webhookDispatcher.reconcile(active: effectiveActive, enabledTargets: deliveries)
        }
    }

    // MARK: - Guard Control

    func beginBypass(trigger: BypassTrigger = .menu) {
        defer {
            updateSafetyChanged()
            reconcileOutgoingWebhooks()
        }
        guard activationReasons.shouldGuard, protectionState == .guarded else { return }
        session.recordBypass(at: Date())
        _ = updateActivationReasons { $0.clearManualArm() }

        if activationReasons.hasAutoRearmSource {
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
        defer {
            updateSafetyChanged()
            reconcileOutgoingWebhooks()
        }
        let transition = updateActivationReasons { $0.latchManualArm() }
        setIfChanged(\.settingsMessage, to: "Manual arm latched until a circle or the rescue phrase bypasses it.")
        if transition == .activated {
            session.begin()
        }
        guard protectionState != .guarded else { return }
        bypassIdleTimer.reset()
        arm()
    }

    func rearmNow() {
        guard activationReasons.hasAutoRearmSource else { return }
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
                    activationReasons.shouldGuard
                    ? "Other active guard triggers remain in effect."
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
            bypassIdleTimer.reset()
            arm()
        case .deactivated:
            endSession()
        case .unchanged:
            if enabled, protectionState.isBypassed {
                bypassIdleTimer.reset()
                arm()
            }
        }
        reconcileOutgoingWebhooks()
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
        updateActivationReasonsWithValue(change)
    }

    private func updateActivationReasonsWithValue<T>(
        _ change: (inout GuardActivationReasons) -> T
    ) -> T {
        var reasons = activationReasons
        let result = change(&reasons)
        setIfChanged(\.activationReasons, to: reasons)
        return result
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
        guard activationReasons.hasAutoRearmSource,
            protectionState.isBypassed,
            bypassIdleTimer.shouldRearm(at: Date())
        else { return }
        rearmNow()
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
