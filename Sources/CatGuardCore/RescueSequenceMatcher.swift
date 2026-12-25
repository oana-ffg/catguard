import Foundation

public struct RescueSequenceMatcher: Sendable {
    private let expectedCharacters: [Character]
    private let maximumGap: TimeInterval
    private var matchedCharacterCount = 0
    private var lastCharacterAt: Date?

    public init(sequence: String = "rescue", maximumGap: TimeInterval = 2) {
        precondition(!sequence.isEmpty)
        precondition(maximumGap > 0)

        self.expectedCharacters = Array(sequence.lowercased())
        self.maximumGap = maximumGap
    }

    public mutating func observe(
        _ character: Character,
        at timestamp: Date = Date()
    ) -> Bool {
        let normalizedCharacters = Array(String(character).lowercased())
        guard normalizedCharacters.count == 1, let normalized = normalizedCharacters.first else {
            reset()
            return false
        }

        if let lastCharacterAt,
            timestamp.timeIntervalSince(lastCharacterAt) > maximumGap
        {
            matchedCharacterCount = 0
        }
        lastCharacterAt = timestamp

        matchedCharacterCount = matchedCharacterCount(after: normalized)
        guard matchedCharacterCount == expectedCharacters.count else { return false }
        reset()
        return true
    }

    /// The length of the longest beginning of the phrase that the typed characters now
    /// end with. A character that breaks one match can continue a shorter one: typing
    /// `lololcat` completes `lolcat`.
    private func matchedCharacterCount(after character: Character) -> Int {
        let typed = expectedCharacters.prefix(matchedCharacterCount)
        for kept in (0...matchedCharacterCount).reversed()
        where expectedCharacters[kept] == character
            && typed.suffix(kept) == expectedCharacters.prefix(kept)
        {
            return kept + 1
        }
        return 0
    }

    private mutating func reset() {
        matchedCharacterCount = 0
        lastCharacterAt = nil
    }
}
