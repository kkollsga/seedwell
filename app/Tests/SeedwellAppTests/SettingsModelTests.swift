import Foundation
import Testing
@testable import SeedwellApp

/// The Settings window's model against changes made elsewhere while it is open (the menu's speed limit, an agent's
/// `seedwell settings set`), through the calls the window makes: its save and its reload on `settingsChanged`.
@MainActor @Suite(.serialized, .timeLimit(.minutes(1))) struct SettingsModelTests {
    static func core() throws -> (Core, URL) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("seedwell-settings-model-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return (try Core(options: CoreOptions(configDir: dir.path, mock: true, allowLoopbackTrackers: false, forbiddenRoot: nil)), dir)
    }

    /// Another speed limit, set elsewhere (as an agent's `settings set` saves one field).
    static func limitSetElsewhere(_ core: Core, _ limit: UInt64) async throws {
        let base = core.settingsLoad()
        var other = base
        other.transfers.downloadLimit = limit
        try await core.settingsSaveSince(base: base, settings: other)
    }

    /// Waits until the file holds `notify` as Notify when finished (the window's save is written off the main thread).
    static func saved(_ core: Core, notify: Bool) async throws -> AppSettings {
        for _ in 0..<500 {
            let s = core.settingsLoad()
            if s.general.notifyFinished == notify { return s }
            try await Task.sleep(for: .milliseconds(20))
        }
        Issue.record("the window's change was not saved")
        return core.settingsLoad()
    }

    /// The failure: **the window's save puts back a change made elsewhere** since it read the settings: it saved all
    /// of them, the speed limit as it read it. An agent sets the limit while the window is open; the window saves an
    /// unrelated change: the agent's limit stays.
    @Test func aSaveKeepsAChangeMadeElsewhereSinceTheWindowReadTheSettings() async throws {
        let (core, dir) = try Self.core()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = SettingsModel(core: core)
        let notify = !model.app.general.notifyFinished
        try await Self.limitSetElsewhere(core, 123_000)
        model.app.general.notifyFinished = notify
        model.save()
        let s = try await Self.saved(core, notify: notify)
        #expect(s.transfers.downloadLimit == 123_000, "the window's save put the old limit back")
    }

    /// The failure: **a reload drops the user's edit** still waiting out its moment before the save (450 ms): the file
    /// changed elsewhere, `settingsChanged` reloads the window, and what it read replaced the edit. The edit stays on
    /// the settings read anew, which show the other change, and its save keeps both.
    @Test func aReloadKeepsAnEditNotSavedYetOnTheSettingsReadAnew() async throws {
        let (core, dir) = try Self.core()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = SettingsModel(core: core)
        let notify = !model.app.general.notifyFinished
        model.app.general.notifyFinished = notify
        try await Self.limitSetElsewhere(core, 321_000)
        model.reload()
        #expect(model.app.general.notifyFinished == notify, "the edit not saved yet was dropped")
        #expect(model.app.transfers.downloadLimit == 321_000, "the change made elsewhere is not shown")
        model.save()
        let s = try await Self.saved(core, notify: notify)
        #expect(s.transfers.downloadLimit == 321_000)
    }

    /// The failure: **a save that ends after a reload rolls the window back**. The save's end set what the window
    /// measures its edits from to what it saved, over the reload's newer read, so a change made elsewhere before the
    /// reload counted as the window's own edit: the next change elsewhere was hidden and written over by the window's
    /// next save. Here an agent sets the limit, the window saves an edit and reloads before that save ends, the agent
    /// sets the limit again: the window shows the agent's new limit, and its next save keeps it.
    @Test func aReloadDuringASaveIsNotRolledBackWhenTheSaveEnds() async throws {
        let (core, dir) = try Self.core()
        defer { try? FileManager.default.removeItem(at: dir) }
        let model = SettingsModel(core: core)
        try await Self.limitSetElsewhere(core, 321_000)
        let notify = !model.app.general.notifyFinished
        model.app.general.notifyFinished = notify
        model.save()
        // No suspension point since `save()`: the save has not run yet, and ends after this reload.
        model.reload()
        await CoreCalls.settled()
        _ = try await Self.saved(core, notify: notify)
        try await Self.limitSetElsewhere(core, 999_000)
        model.reload()
        #expect(model.app.transfers.downloadLimit == 999_000, "the window hides the agent's new limit")
        model.app.general.notifyFinished = !notify
        model.save()
        let s = try await Self.saved(core, notify: !notify)
        #expect(s.transfers.downloadLimit == 999_000, "the window's save put the older limit back")
    }
}
