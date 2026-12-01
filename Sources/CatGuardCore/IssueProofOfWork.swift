import CryptoKit
import Foundation

enum IssueProofOfWork {
    static func solve(
        token: String, difficulty: Int, deadline: Date, now: @escaping @Sendable () -> Date
    ) async throws -> String {
        guard (0...24).contains(difficulty) else { throw IssueIntakeFailure(.unexpectedResponse) }

        try Task.checkCancellation()
        let worker = Task.detached(priority: .utility) {
            var prefix = SHA256()
            prefix.update(data: Data((token + ":").utf8))
            var candidate: UInt64 = 0

            while true {
                if candidate.isMultiple(of: 1_024) {
                    try Task.checkCancellation()
                    guard now() < deadline else { throw IssueIntakeFailure(.expiredChallenge) }
                }
                let nonce = String(candidate)
                if difficulty == 0 { return nonce }
                var hash = prefix
                hash.update(data: Data(nonce.utf8))
                if hasLeadingZeroBits(hash.finalize(), count: difficulty) { return nonce }
                candidate += 1
            }
        }

        return try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
        }
    }

    static func hasLeadingZeroBits(_ bytes: some Sequence<UInt8>, count: Int) -> Bool {
        var remaining = count
        for byte in bytes {
            let required = min(remaining, 8)
            guard byte.leadingZeroBitCount >= required else { return false }
            remaining -= required
            if remaining == 0 { return true }
        }
        return remaining == 0
    }
}
