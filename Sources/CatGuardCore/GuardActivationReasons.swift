import Foundation

struct GuardActivationReasons: Equatable, Sendable {
    enum Transition: Equatable, Sendable {
        case unchanged
        case activated
        case deactivated
    }

    private(set) var focusActive = false
    private(set) var manualArmActive = false
    /// Maps each active remote webhook source ID to its optional expiration date.
    /// `nil` means the source stays active until explicitly turned off or cleared.
    private(set) var remoteSources: [String: Date?] = [:]

    var activeRemoteSources: [String] {
        remoteSources.keys.sorted()
    }

    /// Any non-manual activation reason that automatically re-arms after a bypass idle period.
    var hasAutoRearmSource: Bool {
        focusActive || !remoteSources.isEmpty
    }

    var shouldGuard: Bool {
        focusActive || manualArmActive || !remoteSources.isEmpty
    }

    mutating func setFocusActive(_ active: Bool) -> Transition {
        let wasGuarding = shouldGuard
        focusActive = active
        return transition(from: wasGuarding, to: shouldGuard)
    }

    mutating func latchManualArm() -> Transition {
        let wasGuarding = shouldGuard
        manualArmActive = true
        return transition(from: wasGuarding, to: shouldGuard)
    }

    mutating func clearManualArm() -> Transition {
        let wasGuarding = shouldGuard
        manualArmActive = false
        return transition(from: wasGuarding, to: shouldGuard)
    }

    struct RemoteSourceUpdate: Equatable, Sendable {
        let transition: Transition
        let becameActive: Bool
        let sourcesChanged: Bool
    }

    mutating func setRemoteSource(
        _ source: String,
        active: Bool,
        expiresAt: Date? = nil
    ) -> RemoteSourceUpdate {
        let wasGuarding = shouldGuard
        let wasActive = remoteSources.keys.contains(source)
        if active {
            remoteSources[source] = expiresAt
        } else {
            remoteSources.removeValue(forKey: source)
        }
        return RemoteSourceUpdate(
            transition: transition(from: wasGuarding, to: shouldGuard),
            becameActive: !wasActive && active,
            sourcesChanged: wasActive != active
        )
    }

    mutating func expireRemoteSources(at now: Date) -> (transition: Transition, expiredSources: [String]) {
        let expired = remoteSources.compactMap { source, expiry -> String? in
            guard let expiry, expiry <= now else { return nil }
            return source
        }.sorted()
        guard !expired.isEmpty else { return (.unchanged, []) }

        let wasGuarding = shouldGuard
        for source in expired {
            remoteSources.removeValue(forKey: source)
        }
        return (transition(from: wasGuarding, to: shouldGuard), expired)
    }

    mutating func clearAllRemoteSources() -> Transition {
        guard !remoteSources.isEmpty else { return .unchanged }
        let wasGuarding = shouldGuard
        remoteSources.removeAll()
        return transition(from: wasGuarding, to: shouldGuard)
    }

    func nextRemoteExpiryDelay(at now: Date) -> TimeInterval? {
        let earliest = remoteSources.values.compactMap { $0 }.min()
        guard let earliest else { return nil }
        return max(0, earliest.timeIntervalSince(now))
    }

    private func transition(from wasGuarding: Bool, to isGuarding: Bool) -> Transition {
        switch (wasGuarding, isGuarding) {
        case (false, true):
            .activated
        case (true, false):
            .deactivated
        default:
            .unchanged
        }
    }
}
