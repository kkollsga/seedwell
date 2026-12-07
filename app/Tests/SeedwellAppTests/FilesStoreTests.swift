import Foundation
import Testing
@testable import SeedwellApp

/// The window's file lists draw what the core's `FileLists` says (its rules are tested in Rust: file_list_tests.rs,
/// chooser_tests.rs, starting_tests.rs). These check that the app passes clicks through and redraws from the core.
@MainActor @Suite(.timeLimit(.minutes(1))) struct FilesStoreTests {
    @Test func anOpenListShowsTheCoresLinesAndTheSelectionIsTheCores() {
        let s = FilesStore(place: .window)
        s.expand("a")
        #expect(s.isExpanded("a") && s.views["a"]?.status == "Loading files…")
        s.select(torrent: "a", node: 2, command: false, shift: false)
        #expect(s.selectedTorrent == "a" && s.selectedNodes == [2])
        s.select(torrent: "a", node: 2, command: true, shift: false)
        #expect(s.selection?.nodes.isEmpty == true)
        s.collapse("a")
        #expect(!s.isExpanded("a") && s.views["a"] == nil && s.selection == nil)
    }

    /// The chooser's lazy list reads its rows in windows and reads them again once the chooser changed: a tick shows in
    /// the row drawn next, and a fold that moves the rows never leaves a stale row on screen. Fails when the window cache
    /// outlives a revision (a tick that does not show) or the page carries the rows (a look that costs every row).
    @Test func theChooserListReadsItsRowsInWindowsAndAgainAfterAChange() async {
        let store = ChoiceStore()
        store.choices = Choices.sample()
        guard let c = await store.load("sample"), let page = store.page("sample") else { Issue.record("no sample chooser"); return }
        #expect(page.rows.isEmpty && page.rowCount == 6, "the page has no rows; the list has six folders")
        let season3 = store.row(c, of: page, at: 3)
        #expect(season3?.title == "Season 3" && season3?.check == .on)
        store.edit { c.toggle(id: season3!.id) }
        let after = store.page("sample")!
        #expect(after.revision != page.revision)
        #expect(store.row(c, of: after, at: 3)?.check == .off, "the tick shows in the row drawn next")
        store.edit { c.toggleFolded(id: season3!.id) }
        let open = store.page("sample")!
        #expect(open.rowCount == 16)
        #expect(store.row(c, of: open, at: 4)?.title.contains("S03E01") == true, "the rows moved with the fold")
        #expect(store.row(c, of: open, at: 99) == nil, "past the end: nothing")
    }

    @Test func theNotifiersButtonsCarryTheCoresKeys() {
        let a = heldActions(hasSourceFile: true, active: true, canStart: true, startHelp: "Start")
        #expect(a.cancel.keys == [.escape] && a.keepFile?.keys == [.shiftEscape] && a.start?.keys == [.return])
        let quiet = heldActions(hasSourceFile: false, active: false, canStart: false, startHelp: "Start")
        #expect(quiet.cancel.keys.isEmpty && quiet.keepFile == nil && quiet.start?.enabled == false)
        #expect(a.pause == nil, "a row has no Pause: leaving it alone is the same")
    }

    /// Failure: clicking Clear Disabled -> Delete right after unchecking a downloaded file ran before the
    /// 250 ms priority debounce flushed, leaving the file un-skipped in the engine and undeleted on disk.
    @Test func confirmClearSkippedFlushesPendingPriorityEditsBeforeClearing() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("seedwell-clear-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let core = try Core(options: CoreOptions(configDir: dir.path, mock: true, allowLoopbackTrackers: false, forbiddenRoot: nil))
        let rows = core.snapshot().downloading + core.snapshot().recent
        guard let torrent = rows.first(where: { $0.doneBytes > 0 && $0.fileCount > 1 }) else {
            Issue.record("expected a multi-file mock torrent with downloaded bytes")
            return
        }
        let store = FilesStore(place: .window)
        store.core = core
        store.expand(torrent.id)
        for _ in 0..<50 {
            if store.views[torrent.id]?.header != nil { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        guard let firstFile = store.views[torrent.id]?.rows.first(where: { !$0.file.isFolder && $0.file.fill > 0 }) else {
            Issue.record("expected a downloaded file row")
            return
        }

        // Disable the downloaded file and immediately confirm clear (before the 250 ms debounce fires).
        store.toggleCheck(torrent.id, firstFile.file.id)
        #expect(store.views[torrent.id]?.header?.clearSkipped?.title == "Clear Disabled")
        store.askClearSkipped(torrent.id)
        #expect(store.views[torrent.id]?.header?.clearSkippedConfirm?.confirmTitle == "Delete")

        store.confirmClearSkipped(torrent.id)
        for _ in 0..<100 {
            if store.views[torrent.id]?.header?.clearSkipped == nil { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(store.views[torrent.id]?.header?.clearSkipped == nil, "cleared disabled file should no longer offer Clear Disabled")
        #expect(store.views[torrent.id]?.header?.clearSkippedConfirm == nil)
    }
}
