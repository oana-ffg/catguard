import Foundation

/// When an unavailable event tap is retried, and when the health timer runs.
/// A rescue-phrase issue also shows as unavailable, but only an explicit user
/// action can resolve it, so it is never retried.
enum GuardRecoveryPolicy {
    private static let unavailableRetryInterval: TimeInterval = 10

    private static func retriesUnavailableGuard(_ state: ProtectionState, rescuePhraseBlocked: Bool) -> Bool {
        guard case .unavailable = state else { return false }
        return !rescuePhraseBlocked
    }

    /// Seconds until the next retry, or `nil` when no retry applies.
    /// Uses a monotonic clock (`systemUptime`); `lastRetry == nil` retries immediately.
    static func unavailableRetryDelay(
        _ state: ProtectionState,
        rescuePhraseBlocked: Bool,
        lastRetry: TimeInterval?,
        now: TimeInterval
    ) -> TimeInterval? {
        guard retriesUnavailableGuard(state, rescuePhraseBlocked: rescuePhraseBlocked) else { return nil }
        guard let lastRetry else { return 0 }
        let elapsed = max(0, now - lastRetry)
        return max(0, unavailableRetryInterval - elapsed)
    }

    /// Checks the tap while it guards, and drives retries while it is recoverable.
    static func needsHealthTimer(_ state: ProtectionState, rescuePhraseBlocked: Bool) -> Bool {
        state == .guarded || retriesUnavailableGuard(state, rescuePhraseBlocked: rescuePhraseBlocked)
    }
}

/// One cancellable sleep for the next maintenance deadline. The pending sleep
/// is cleared before running work, so replanning never cancels an active query.
@MainActor
final class GuardMaintenanceScheduler {
    typealias Sleep = @MainActor (TimeInterval) async throws -> Void

    private let sleep: Sleep
    private var pendingTask: Task<Void, Never>?

    init(sleep: @escaping Sleep = { try await Task.sleep(for: .seconds($0)) }) {
        self.sleep = sleep
    }

    deinit {
        pendingTask?.cancel()
    }

    func cancel() {
        pendingTask?.cancel()
        pendingTask = nil
    }

    func schedule(
        focusRefreshDelay: TimeInterval?,
        guardRetryDelay: TimeInterval? = nil,
        remoteExpiryDelay: TimeInterval? = nil,
        isBypassed: Bool = false,
        action: @escaping @MainActor () async -> Void
    ) {
        var delay = focusRefreshDelay
        if let guardRetryDelay { delay = min(delay ?? guardRetryDelay, guardRetryDelay) }
        if let remoteExpiryDelay { delay = min(delay ?? remoteExpiryDelay, remoteExpiryDelay) }
        // Preserve the existing one-second idle check only during bypass.
        if isBypassed { delay = min(delay ?? 1, 1) }
        cancel()
        guard let delay else { return }
        pendingTask = Task { [weak self, sleep] in
            do {
                try await sleep(max(0, delay))
            } catch is CancellationError {
                return
            } catch {
                // The production sleeper only throws CancellationError.
                preconditionFailure("Maintenance sleep failed: \(error)")
            }
            guard !Task.isCancelled, let self else { return }
            self.pendingTask = nil
            await action()
        }
    }
}
