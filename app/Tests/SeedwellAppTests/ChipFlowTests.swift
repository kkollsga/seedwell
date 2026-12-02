import AppKit
import SwiftUI
import Testing
@testable import SeedwellApp

/// The width each item was placed at.
@MainActor private final class Placed {
    var widths: [Int: CGFloat] = [:]
}

/// An item of a fixed size that records the width it is placed at.
private struct RecordingItem: Layout {
    let placed: Placed
    let index: Int
    let width: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        // As a Text does: as wide as offered when that is less than it needs (it would wrap its words).
        CGSize(width: min(width, proposal.width ?? width), height: 20)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        MainActor.assumeIsolated { placed.widths[index] = bounds.width }
    }
}

@MainActor @Suite(.timeLimit(.minutes(1))) struct ChipFlowTests {
    /// The failure: the Content type chips of the Rules editors (Any, Movie, TV, Music, Audiobook, Book, App, Game,
    /// Other) were squeezed into a row narrower than they are, and their labels broke inside a word ("Movi e",
    /// "Gam e"). Laid out in a row a third of their width, every chip is still placed at its own width.
    @Test func noChipIsPlacedNarrowerThanItIs() {
        let widths: [CGFloat] = [36, 58, 30, 54, 80, 48, 40, 52, 50]
        let placed = Placed()
        let view = ChipFlow(spacing: 2) {
            ForEach(Array(widths.enumerated()), id: \.offset) { i, w in RecordingItem(placed: placed, index: i, width: w) { Color.clear } }
        }
        .frame(width: 160)
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: 160, height: 400)
        host.layoutSubtreeIfNeeded()
        #expect(placed.widths.count == widths.count)
        for (i, w) in widths.enumerated() {
            #expect(placed.widths[i] == w, "chip \(i) placed \(placed.widths[i] ?? -1) wide, needs \(w)")
        }
    }

    /// Whole chips wrap: one line while they fit, then as many per line as fit; one wider than the row has a line of
    /// its own.
    @Test func chipsWrapByWholeChips() {
        let w: [CGFloat] = [40, 60, 30, 50]
        let one = w.reduce(0, +) + 2 * 3
        #expect(ChipFlow.lines(widths: w, spacing: 2, width: one) == [0..<4])
        #expect(ChipFlow.lines(widths: w, spacing: 2, width: nil) == [0..<4])
        #expect(ChipFlow.lines(widths: w, spacing: 2, width: one - 1) == [0..<3, 3..<4])
        #expect(ChipFlow.lines(widths: w, spacing: 2, width: 100) == [0..<1, 1..<3, 3..<4], "40+60+2 is 102")
        #expect(ChipFlow.lines(widths: [300, 20], spacing: 2, width: 100) == [0..<1, 1..<2], "too wide alone: its own line")
        #expect(ChipFlow.lines(widths: [], spacing: 2, width: 100).isEmpty)
    }
}
