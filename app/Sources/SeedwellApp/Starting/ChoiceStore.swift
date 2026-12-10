import Foundation
import Observation

/// The one chooser per torrent that the notifier, the chooser window and the list under a held row share (SPEC
/// 7A.6), as the core keeps them (`Choices`): its ticks, Start, Cancel and a category change are the core's. This
/// class only tells SwiftUI that a chooser changed (`revision`), shows Cancel's quiet note and tells the app that a
/// torrent was resolved.
@MainActor @Observable final class ChoiceStore {
    static let shared = ChoiceStore()

    @ObservationIgnored var core: Core?
    @ObservationIgnored var choices: Choices?
    /// Active read-only availability probe pollers, by torrent id (token prevents a cancelled task
    /// from clearing a newer probe task).
    @ObservationIgnored private var probeTasks: [String: (token: UUID, task: Task<Void, Never>)] = [:]
    /// Told when Start or Cancel resolved a torrent here, so a chooser window open for it can close.
    @ObservationIgnored var didResolve: (String) -> Void = { _ in }
    /// A quiet note (a notification, never an alert).
    @ObservationIgnored var note: (CancelNote) -> Void = { Notifier.post(title: $0.title, body: $0.body) }
    /// Bumped after every change, so whatever draws a chooser reads it again.
    private(set) var revision = 0

    /// The shared chooser of `id`, loaded from the core the first time (`reopen`: a running torrent's Files…). Nil
    /// while the core cannot say (yet).
    func chooser(for id: String, reopen: Bool = false) -> Chooser? {
        let had = choices?.loaded(id: id) != nil
        let c = choices?.chooser(id: id, reopen: reopen)
        if !had, c != nil { changed() }
        return c
    }

    /// The shared chooser of `id`, loaded from the core when there is none yet: the engine is waited for off the main
    /// thread (a chooser window about to open, the list under a held row).
    func load(_ id: String, reopen: Bool = false) async -> Chooser? {
        guard let choices else { return nil }
        let had = choices.loaded(id: id) != nil
        let c = await choices.load(id: id, reopen: reopen)
        if !had, c != nil { changed() }
        return c
    }

    /// Whether Cancel would move a `.torrent` file to the Trash, looked at now off the main thread (`hasSource` answers
    /// at once with what was last seen).
    func hasSourceFile(_ id: String) async -> Bool {
        guard let choices else { return false }
        return await choices.hasSourceFile(id: id)
    }

    /// The chooser of `id` when one is loaded (never loads).
    func loaded(_ id: String) -> Chooser? {
        _ = revision
        return choices?.loaded(id: id)
    }

    /// The chooser of `id` as drawn now, without its rows (read again after every change): the rows come from
    /// `row(_:at:revision:)` as the lazy list draws them, so a look costs the same for 3 files and for 200 000.
    func page(_ id: String) -> ChooserPage? {
        guard let c = loaded(id) else { return nil }
        return c.page(hasSourceFile: hasSource(id), offset: 0, limit: 0)
    }

    /// Rows of the open lists, fetched from the core in windows (`Chooser.rows`) as the lazy lists ask for them and
    /// read again once the chooser's `revision` moved. By torrent and revision: the core's revisions are never shared
    /// between choosers (a `Chooser` object is a new wrapper on every look, so its address says nothing).
    @ObservationIgnored private var rowWindows: [String: (revision: UInt64, windows: [Int: [ChooserRow]])] = [:]
    private static let window = 64

    /// Row `index` of the list of `page` (its torrent, at its revision) read from `chooser`, nil past its end.
    func row(_ chooser: Chooser, of page: ChooserPage, at index: Int) -> ChooserRow? {
        let key = page.torrentId
        var kept = rowWindows[key].flatMap { $0.revision == page.revision ? $0 : nil } ?? (revision: page.revision, windows: [:])
        let w = index / Self.window
        let rows = kept.windows[w] ?? chooser.rows(offset: UInt32(w * Self.window), limit: UInt32(Self.window))
        kept.windows[w] = rows
        rowWindows[key] = kept
        let i = index - w * Self.window
        return rows.indices.contains(i) ? rows[i] : nil
    }

    /// Pause (the chooser window's): decide later. The app puts the notifier's block away too (`Starting.pause`).
    @ObservationIgnored var pause: (String) -> Void = { _ in }

    /// Cancel would move a `.torrent` file to the Trash (so ⇧ has something to keep).
    func hasSource(_ id: String) -> Bool { choices?.hasSource(id: id) ?? false }

    /// A click in a chooser: `body` changes it in the core; everything that shows it draws again.
    func edit(_ body: () -> Void) {
        body()
        changed()
    }

    /// Start a read-only peer availability probe for `id` and poll at the core's cadence until done.
    func checkAvailability(_ id: String) {
        guard let core else { return }
        probeTasks.removeValue(forKey: id)?.task.cancel()
        let token = UUID()
        let task = Task { [weak self] in
            defer {
                if let self, self.probeTasks[id]?.token == token {
                    self.probeTasks[id] = nil
                }
            }
            guard let initial = try? await core.probeAvailability(id: id) else { return }
            guard let self, !Task.isCancelled else { return }
            choices?.loaded(id: id)?.setAvailability(probe: initial)
            changed()
            if initial.state != .checking { return }
            var pollMs = initial.pollMs
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(Int(max(100, pollMs))))
                guard !Task.isCancelled, choices?.loaded(id: id) != nil else { break }
                guard let snap = try? await core.availabilityProbe(id: id) else { break }
                guard !Task.isCancelled else { break }
                choices?.loaded(id: id)?.setAvailability(probe: snap)
                changed()
                pollMs = snap.pollMs
                if snap.state != .checking { break }
            }
        }
        probeTasks[id] = (token, task)
    }

    private func stopProbe(_ id: String) {
        probeTasks.removeValue(forKey: id)?.task.cancel()
    }

    /// Start: the ticks go to the engine and the torrent starts (no countdown). Returns at once; what shows the chooser
    /// closes once the engine took it, or `failed` says why it could not start.
    func confirm(_ id: String, failed: @escaping @MainActor (Error) -> Void = { _ in }) {
        guard let choices else { return }
        stopProbe(id)
        CoreCalls.inOrder({ await catching { try await choices.confirm(id: id) } }) { [weak self] r in
            guard let self else { return }
            changed()
            if case .failure(let error) = r { return failed(error) }
            didResolve(id)
        }
    }

    /// Cancel: the held torrent is removed and its `.torrent` file goes to the Trash unless `keepFile` (⇧-Cancel). A
    /// file that could not be moved never stops the removal; its note is shown quietly.
    func cancel(_ id: String, keepFile: Bool = false) {
        guard let choices else { return }
        stopProbe(id)
        CoreCalls.inOrder({ await choices.cancel(id: id, keepFile: keepFile) }) { [weak self] failed in
            guard let self else { return }
            changed()
            didResolve(id)
            if let failed { note(failed) }
        }
    }

    /// The pill's menu and the chooser's Change: the core plans the torrent again and rebuilds the shared chooser.
    func changeCategory(_ id: String, to c: Category) {
        guard let choices else { return }
        CoreCalls.inOrder({ await choices.changeCategory(id: id, category: c) }) { [weak self] in self?.changed() }
    }

    /// Start or Cancel resolved `id` elsewhere (the notifier, through the core's `Starting`): what showed it closes,
    /// and a Cancel's note is shown quietly.
    func resolved(_ id: String, note failed: CancelNote? = nil) {
        stopProbe(id)
        changed()
        didResolve(id)
        if let failed { note(failed) }
    }

    func drop(_ id: String) {
        stopProbe(id)
        rowWindows[id] = nil
        choices?.forget(id: id)
        changed()
    }

    func changed() {
        revision &+= 1
        // The windows of choosers no longer loaded (resolved, pruned) go.
        if rowWindows.count > 4, let choices {
            let live = Set(choices.ids())
            rowWindows = rowWindows.filter { live.contains($0.key) }
        }
    }
}
