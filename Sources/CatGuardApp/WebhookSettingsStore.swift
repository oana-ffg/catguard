import Foundation

struct WebhookSettingsStore {
    private enum Keys {
        static let incomingEnabled = "webhooks.incomingEnabled"
        static let incomingPort = "webhooks.incomingPort"
        static let sendManualArm = "webhooks.sendManualArm"
        static let targets = "webhooks.targets"
    }

    private static let keychainService = "com.firefungames.catguard.webhooks"
    private static let incomingSecretAccount = "incoming-secret"

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    var incomingEnabled: Bool {
        get { defaults.bool(forKey: Keys.incomingEnabled) }
        nonmutating set { defaults.set(newValue, forKey: Keys.incomingEnabled) }
    }

    var incomingPort: UInt16 {
        get {
            let stored = defaults.integer(forKey: Keys.incomingPort)
            if (1024...65_535).contains(stored) {
                return UInt16(stored)
            }
            return WebhookAuth.defaultPort
        }
        nonmutating set {
            defaults.set(Int(newValue), forKey: Keys.incomingPort)
        }
    }

    var sendManualArm: Bool {
        get { defaults.bool(forKey: Keys.sendManualArm) }
        nonmutating set { defaults.set(newValue, forKey: Keys.sendManualArm) }
    }

    func loadTargets() throws -> [WebhookTargetConfig] {
        guard let data = defaults.data(forKey: Keys.targets) else { return [] }
        return try JSONDecoder().decode([WebhookTargetConfig].self, from: data)
    }

    func saveTargets(_ targets: [WebhookTargetConfig]) throws {
        let data = try JSONEncoder().encode(targets)
        defaults.set(data, forKey: Keys.targets)
    }

    func readIncomingSecret() throws -> String? {
        try KeychainStore(service: Self.keychainService, account: Self.incomingSecretAccount).read()
    }

    func writeIncomingSecret(_ secret: String) throws {
        try KeychainStore(service: Self.keychainService, account: Self.incomingSecretAccount).write(secret)
    }

    func readTargetSecret(id: UUID) throws -> String? {
        try KeychainStore(service: Self.keychainService, account: targetAccount(for: id)).read()
    }

    func writeTargetSecret(_ secret: String, id: UUID) throws {
        try KeychainStore(service: Self.keychainService, account: targetAccount(for: id)).write(secret)
    }

    func deleteTargetSecret(id: UUID) throws {
        try KeychainStore(service: Self.keychainService, account: targetAccount(for: id)).delete()
    }

    private func targetAccount(for id: UUID) -> String {
        "target-\(id.uuidString.lowercased())"
    }
}
