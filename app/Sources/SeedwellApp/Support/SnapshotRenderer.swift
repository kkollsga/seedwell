import AppKit
import SwiftUI

/// Debug-only visual QA: renders the real windows (real AppKit controls, toolbar and sidebar)
/// to PNG at 2x. Launch with `--render-snapshots <dir>`. Not used in normal operation. The menus: MenuSnapshots.
@MainActor struct SnapshotRenderer {
    let core: Core
    let commands: Commands
    let settings: SettingsModel
    let dir: String
    /// `SEEDWELL_RENDER_ONLY=prompt-,settings-banner-`: only the snapshots whose names start so (and no menus).
    private let only = ProcessInfo.processInfo.environment["SEEDWELL_RENDER_ONLY"].flatMap { $0.isEmpty ? nil : $0.split(separator: ",").map(String.init) }

    private func wanted(_ name: String) -> Bool { only.map { $0.contains { name.hasPrefix($0) } } ?? true }

    func renderAll() async {
        try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        // SEEDWELL_SNAPSHOTS=files: only the file lists, the chooser and the notifier (a quick before/after of them).
        if ProcessInfo.processInfo.environment["SEEDWELL_SNAPSHOTS"] == "files" { return await renderFileLists() }
        // The menu bar icon, plain and with the attention dot (IconSnapshots); `SEEDWELL_RENDER_ONLY=menubar-icon` alone.
        if wanted("menubar-icon") { renderMenuBarIcons() }
        // The proxy icon (IconSnapshots): its contact sheet, and in place; `SEEDWELL_RENDER_ONLY=proxy-shield` alone.
        if wanted("proxy-shield") { renderProxyShields() }
        await renderProxyShieldRows()
        let mainSize = NSSize(width: 1180, height: 820)

        await render("downloads-dark", size: mainSize) { MainWindowView(model: model(.downloads, select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }
        await render("downloads-info-dark", size: mainSize) {
            let m = model(.downloads, select: "sprite")
            return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation()).overlay(alignment: .topTrailing) { infoOverlay(m) }
        }
        await render("downloads-light", size: mainSize, dark: false) { MainWindowView(model: model(.downloads, select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }
        await render("sharing-dark", size: NSSize(width: 1180, height: 1100)) { MainWindowView(model: model(.sharing, select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }
        await render("sharing-light", size: NSSize(width: 1180, height: 1100), dark: false) { MainWindowView(model: model(.sharing, select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }
        await render("tracker-filter-dark", size: NSSize(width: 1180, height: 1100)) { MainWindowView(model: model(.tracker(trackerId: "tracker-z.cc"), select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }
        await render("downloads-filter-dark", size: mainSize) { MainWindowView(model: model(.tracker(trackerId: "tracker-y.net"), select: nil), commands: commands, settings: settings, nav: SettingsNavigation()) }

        for tab in SettingsTab.allCases {
            let h: CGFloat = tab == .folders ? 1180 : tab == .transfers ? 860 : tab == .rules ? 860 : tab == .folderSync ? 760 : 700
            await render("settings-\(tab.rawValue)-dark", size: NSSize(width: 860, height: h), settings: true) {
                SettingsView(model: settings, nav: nav(tab))
            }
        }
        await render("settings-transfers-light", size: NSSize(width: 860, height: 860), dark: false, settings: true) {
            SettingsView(model: settings, nav: nav(.transfers))
        }
        await render("chooser-dark", size: NSSize(width: 640, height: 640), settings: true) { ChooserView(chooser: Chooser(info: chooserSample(), origin: "Opened from Finder")) }
        await renderTrackerInfo()
        await renderSync()
        await renderQuickSend()
        await renderChatFirst()
        if only == nil { await renderMenus() }
        await render("chooser-light", size: NSSize(width: 640, height: 640), dark: false, settings: true) { ChooserView(chooser: Chooser(info: chooserSample(), origin: "Opened from Finder")) }
        await renderPrompts()
        await renderFileLists()
    }

    /// The prompts (an add request of a watch folder in "Ask first" mode, the location move, the backlog offer) and the
    /// settings banner, from fixed sample inputs (never the user's data).
    private func renderPrompts() async {
        let request = AddRequestInfo(path: "/tmp/sample.torrent", name: "Night of the Living Dead (1968)", totalBytes: 1_468_006_400,
                                     category: .movie, tracker: "tracker-y.net")
        let item = { (i: Int, cross: Bool) in
            MoveItemInfo(id: "m\(i)", name: "Sample \(i)", bytes: 4_000_000_000, from: "/Volumes/Old/Movies", to: "/Volumes/New/Movies", crossVolume: cross)
        }
        let banner = SettingsModel(core: core)
        banner.noteRejected("config.toml: network.listen_port: 80 is not a valid value (below 1024); the running values stay")
        banner.noteReloaded(warnings: [], restart: ["uTP", "listening interface"])
        for dark in [true, false] {
            let suffix = dark ? "dark" : "light"
            await renderAlert("prompt-add-request-\(suffix)", dark: dark, ChooserPresenter.addRequestAlert(addRequestPrompt(request: request)))
            if let p = locationMovePrompt(proposal: MoveProposalInfo(items: [item(1, true), item(2, false), item(3, false)],
                                                                     totalBytes: 12_000_000_000, crossVolume: 1)) {
                await renderAlert("prompt-location-move-\(suffix)", dark: dark, AppDelegate.locationMoveAlert(p))
            }
            if let p = locationMovePrompt(proposal: MoveProposalInfo(items: [item(1, false)], totalBytes: 4_000_000_000, crossVolume: 0)) {
                await renderAlert("prompt-location-move-one-\(suffix)", dark: dark, AppDelegate.locationMoveAlert(p))
            }
            await renderAlert("prompt-backlog-\(suffix)", dark: dark,
                              AppDelegate.backlogAlert(backlogOffer(count: 5, folderPath: "/Users/me/Downloads", afterAdd: .trash)))
            await render("settings-banner-\(suffix)", size: NSSize(width: 860, height: 700), dark: dark, settings: true) {
                SettingsView(model: banner, nav: nav(.general))
            }
        }
    }

    /// A tracker's Info page (SPEC 7E): an automatic tracker, then a favorite (the mock lists none, so one is saved in
    /// the mock's state and drawn on its own) with a speed limit, after an address with a passkey was added, with a bad
    /// address being edited, and with its Remove from Favorites question.
    private func renderTrackerInfo() async {
        let size = NSSize(width: 760, height: 1180)
        if let auto = core.snapshot().trackers.first(where: { $0.id == "tracker-y.net" }) {
            await render("tracker-info-auto-dark", size: size, settings: true) {
                TrackerInfoPage(model: model(.tracker(trackerId: auto.id), select: nil), tracker: auto, commands: commands).background(.background)
            }
        }
        guard let fav = try? core.favoriteAdd(groupId: "tracker-z.cc") else { return }
        let t = TrackerSummary(id: fav.id, name: fav.name, count: 0, favorite: true, hidden: false, hideOnlySeeding: false, private: true)
        let e = commands.favorites
        e.reload()
        e.setLimits(fav.id, down: 5_000_000, up: 0)
        await CoreCalls.settled()
        func page(_ name: String, dark: Bool = true) async {
            await render(name, size: size, dark: dark, settings: true) {
                TrackerInfoPage(model: model(.tracker(trackerId: "tracker-z.cc"), select: nil), tracker: t, commands: commands).background(.background)
            }
        }
        await page("tracker-info-favorite-dark")
        e.run(fav.id, .addAddress)
        await CoreCalls.settled()
        e.text = "https://tracker.example.org/a/0123456789abcdef0123456789abcdef/announce?passkey=XYZ"
        e.commit()
        await CoreCalls.settled()
        await page("tracker-info-passkey-dark")
        e.run(fav.id, .editAddress(index: 0))
        await CoreCalls.settled()
        e.text = "bad address!"
        e.commit()
        await CoreCalls.settled()
        await page("tracker-info-editing-dark")
        e.cancel()
        e.askRemove(fav.id)
        await page("tracker-info-removal-light", dark: false)
        e.cancelRemoval()
    }

    /// Quick single-use file transfers: the main window page (with active outgoing and incoming rows),
    /// the Send File sheet (choosing options & link created), and the Receive File sheet.
    private func renderQuickSend() async {
        let sampleLink = "seedwell://send/AEBAGBAFAYDQQCIKBMGA2DQO?name=model-weights-v2.tar.zst&size=1468006400&a=MZXW6YTBOI"
        let sendingRow = QuickSendRow(
            id: "send-1",
            direction: .sending,
            status: .waiting,
            fileName: "model-weights-v2.tar.zst",
            sizeText: "1.47 GB",
            progress: 0.0,
            showProgress: false,
            isFailed: false,
            transferredText: "0 B of 1.47 GB",
            statusText: "Waiting for recipient · Reading in place",
            speedText: "",
            expiresText: "Expires in 24 hours",
            headerLine: "model-weights-v2.tar.zst · 1.47 GB · Expires in 24 hours",
            detailLine: "Waiting for recipient · Reading in place",
            peerName: "",
            path: "/Users/kristian/Exports/model-weights-v2.tar.zst",
            canReveal: true,
            tempCopy: false,
            link: sampleLink,
            error: nil,
            cancelLabel: "Cancel",
            cancelHelp: "Cancel transfer and remove tunnel"
        )
        let receivingRow = QuickSendRow(
            id: "recv-1",
            direction: .receiving,
            status: .transferring,
            fileName: "dataset-handover-2026.parquet",
            sizeText: "420 MB",
            progress: 0.64,
            showProgress: true,
            isFailed: false,
            transferredText: "268.8 MB of 420 MB",
            statusText: "Downloading from Studio PC · 64%",
            speedText: "↓ 84.2 MB/s",
            expiresText: "Expires in 23 hours",
            headerLine: "dataset-handover-2026.parquet · 420 MB · Expires in 23 hours",
            detailLine: "Downloading from Studio PC · 64% · ↓ 84.2 MB/s",
            peerName: "Studio PC",
            path: "/Users/kristian/Downloads/dataset-handover-2026.parquet",
            canReveal: true,
            tempCopy: false,
            link: nil,
            error: nil,
            cancelLabel: "Cancel",
            cancelHelp: "Cancel transfer and remove tunnel"
        )
        let samplePage = QuickSendPageModel(
            title: "Direct",
            summary: "2 active transfers",
            emptyTitle: "No active one-time transfers",
            emptySubtitle: "Send a file to create a single-use Seedwell link.",
            sendButton: "Send File…",
            receiveButton: "Receive Link…",
            defaultDownloadDir: "/Users/kristian/Downloads",
            rows: [receivingRow, sendingRow]
        )
        await render("quick-send-page-dark", size: NSSize(width: 960, height: 560)) {
            let m = model(.quickSend, select: nil)
            return NavigationSplitView {
                SidebarView(model: m, commands: commands)
                    .navigationSplitViewColumnWidth(min: 200, ideal: 224, max: 260)
            } detail: {
                QuickSendPage(model: m, commands: commands, previewModel: samplePage)
                    .navigationTitle(AppInfo.name)
                    .toolbar(removing: .title)
                    .toolbar { TitleToolbarItem(title: samplePage.title, summary: samplePage.summary) }
            }
        }
        await render("quick-send-send-setup-dark", size: NSSize(width: 480, height: 270), settings: true) {
            QuickSendSendSheet(
                actions: commands.quickSend,
                initialPath: "/Users/kristian/Exports/model-weights-v2.tar.zst",
                initialMakeCopy: false,
                initialExpiresSecs: 86_400,
                close: {}
            ).background(.background)
        }
        await render("quick-send-send-link-dark", size: NSSize(width: 480, height: 245), settings: true) {
            QuickSendSendSheet(
                actions: commands.quickSend,
                initialCreated: sendingRow,
                initialCopied: true,
                close: {}
            ).background(.background)
        }
        let preview = QuickSendPreview(
            valid: true,
            fileName: "dataset-handover-2026.parquet",
            sizeText: "420 MB",
            senderText: "From Studio PC",
            expiresText: "Expires in 24 hours",
            expired: false,
            problem: nil,
            defaultDownloadDir: "/Users/kristian/Downloads"
        )
        await render("quick-send-receive-dark", size: NSSize(width: 480, height: 310), settings: true) {
            QuickSendReceiveSheet(
                actions: commands.quickSend,
                initialLink: sampleLink,
                initialDestDir: "/Users/kristian/Downloads",
                initialPreview: preview,
                close: {}
            ).background(.background)
        }
        let qsAvail = ChatQuickSendCard(
            id: "qs-1",
            link: sampleLink,
            fileName: "model-weights-v2.tar.zst",
            sizeText: "1.47 GB",
            icon: .archive,
            state: .available,
            subtitle: "1.47 GB · Single-use · Expires in 24 hours",
            actionLabel: "Download",
            progress: nil,
            localPath: nil,
            isSender: false,
            primaryAction: .receive,
            tone: .accent,
            canCancel: false,
            canReveal: false,
            helpText: "Click to download model-weights-v2.tar.zst",
            accessibilityLabel: "model-weights-v2.tar.zst, 1.47 GB · Single-use · Expires in 24 hours"
        )
        let qsDownloading = ChatQuickSendCard(
            id: "qs-2",
            link: sampleLink,
            fileName: "dataset-handover-2026.parquet",
            sizeText: "420 MB",
            icon: .other,
            state: .transferring,
            subtitle: "Downloading 268.8 MB of 420 MB · ↓ 84.2 MB/s",
            actionLabel: "Cancel",
            progress: 0.64,
            localPath: nil,
            isSender: false,
            primaryAction: .none,
            tone: .accent,
            canCancel: true,
            canReveal: false,
            helpText: "Downloading 268.8 MB of 420 MB · ↓ 84.2 MB/s",
            accessibilityLabel: "dataset-handover-2026.parquet, Downloading 268.8 MB of 420 MB · ↓ 84.2 MB/s"
        )
        let qsDownloaded = ChatQuickSendCard(
            id: "qs-3",
            link: sampleLink,
            fileName: "Final Report.pdf",
            sizeText: "43 MB",
            icon: .pdf,
            state: .downloaded,
            subtitle: "43 MB · ~/Downloads/Final Report.pdf",
            actionLabel: "Open",
            progress: nil,
            localPath: "/Users/kristian/Downloads/Final Report.pdf",
            isSender: false,
            primaryAction: .open,
            tone: .success,
            canCancel: false,
            canReveal: true,
            helpText: "Click to open Final Report.pdf",
            accessibilityLabel: "Final Report.pdf, 43 MB · ~/Downloads/Final Report.pdf"
        )
        let regularAvail = ChatFileCard(
            hash: "aa",
            name: "Design Deck.key",
            sizeText: "18.4 MB",
            icon: .presentation,
            state: .available,
            status: "18.4 MB · Not downloaded",
            progress: nil,
            path: nil,
            actions: [ChatFileAction(kind: .download, label: "Download"), ChatFileAction(kind: .saveAs, label: "Save As…")]
        )
        let regularDone = ChatFileCard(
            hash: "bb",
            name: "release-notes.md",
            sizeText: "12 KB",
            icon: .text,
            state: .downloaded,
            status: "12 KB · Downloaded to ~/Downloads",
            progress: nil,
            path: "/Users/kristian/Downloads/release-notes.md",
            actions: [ChatFileAction(kind: .open, label: "Open"), ChatFileAction(kind: .showInFolder, label: "Show in Finder")]
        )
        await render("quick-send-chat-stream-dark", size: NSSize(width: 560, height: 520), settings: true) {
            VStack(alignment: .leading, spacing: Theme.Space.m) {
                Text("Chat stream — Quick Send & attached files")
                    .font(Theme.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text("Here are the weights and the final report:")
                        .font(Theme.body)
                    ChatQuickSendCardsView(core: core, cards: [qsAvail, qsDownloading, qsDownloaded], onReceive: { _ in }, onChanged: {})
                }
                .padding(.leading, Theme.Space.m + 2).padding(.trailing, Theme.Space.m).padding(.vertical, Theme.Space.s)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(alignment: .leading) {
                    ZStack(alignment: .leading) {
                        Rectangle().fill(Color.primary.opacity(0.03))
                        Rectangle().fill(Color.indigo.opacity(0.65)).frame(width: 2.5)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.small, style: .continuous))
                }
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text("Regular channel attachments (before & after download):")
                        .font(Theme.body)
                    ChatFilesView(core: core, place: "", files: [regularAvail, regularDone])
                }
                .padding(.leading, Theme.Space.m + 2).padding(.trailing, Theme.Space.m).padding(.vertical, Theme.Space.s)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(alignment: .leading) {
                    ZStack(alignment: .leading) {
                        Rectangle().fill(Color.accentColor.opacity(0.06))
                        Rectangle().fill(Color.accentColor.opacity(0.7)).frame(width: 2.5)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.small, style: .continuous))
                }
            }
            .padding(Theme.Space.xl)
            .frame(width: 560, height: 520, alignment: .topLeading)
            .background(.background)
        }
    }

    /// Chat-first Protocol 5 showcase: inline Sync-via-Chat folder cards, New Private Chat sheet, Share Folder in
    /// Chat sheet, and nested private encrypted sub-chat in the main window sidebar.
    private func renderChatFirst() async {
        let syncAvail = ChatSyncFolderCard(
            link: "seedwell://sync/sample-avail",
            folderId: "f-avail",
            folderName: "Q4 Design Assets",
            roleText: "Read & write",
            channelName: nil,
            state: .available,
            statusText: "Shared folder · Read & write",
            progress: 0,
            showProgress: false,
            localPath: nil,
            actionLabel: "Join Folder…",
            primaryAction: .join,
            tone: .accent,
            canReveal: false,
            helpText: "Choose where to save and join this shared folder",
            accessibilityLabel: "Shared folder Q4 Design Assets: Shared folder · Read & write"
        )
        let syncSyncing = ChatSyncFolderCard(
            link: "seedwell://sync/sample-syncing",
            folderId: "f-syncing",
            folderName: "RAW Footage — Studio",
            roleText: "Read & write",
            channelName: nil,
            state: .syncing,
            statusText: "Syncing · 64% · ↓ 48.2 MB/s",
            progress: 0.64,
            showProgress: true,
            localPath: "/Users/kristian/Seedwell/RAW Footage",
            actionLabel: "Open Folder",
            primaryAction: .openFolder,
            tone: .accent,
            canReveal: true,
            helpText: "Open RAW Footage — Studio in Finder",
            accessibilityLabel: "Shared folder RAW Footage — Studio: Syncing · 64%"
        )
        let syncDone = ChatSyncFolderCard(
            link: "seedwell://sync/sample-synced",
            folderId: "f-synced",
            folderName: "Release Builds",
            roleText: "Read only",
            channelName: nil,
            state: .synced,
            statusText: "Synced · 14 files · 812 MB",
            progress: 1.0,
            showProgress: false,
            localPath: "/Users/kristian/Seedwell/Release Builds",
            actionLabel: "Open Folder",
            primaryAction: .openFolder,
            tone: .success,
            canReveal: true,
            helpText: "Open Release Builds in Finder",
            accessibilityLabel: "Shared folder Release Builds: Synced · 14 files · 812 MB"
        )
        let syncExpired = ChatSyncFolderCard(
            link: "seedwell://sync/sample-expired",
            folderId: "f-expired",
            folderName: "Archive 2025",
            roleText: "Read only",
            channelName: nil,
            state: .expired,
            statusText: "Invitation expired · Read only",
            progress: 0,
            showProgress: false,
            localPath: nil,
            actionLabel: "",
            primaryAction: .none,
            tone: .neutral,
            canReveal: false,
            helpText: "This folder invitation has expired",
            accessibilityLabel: "Shared folder Archive 2025: Invitation expired · Read only"
        )
        await render("chat-first-sync-cards-dark", size: NSSize(width: 560, height: 470), settings: true) {
            VStack(alignment: .leading, spacing: Theme.Space.m) {
                Text("Sync-via-Chat — inline synced folder cards")
                    .font(Theme.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text("Dropped the project folders here — click Join Folder… to pick where to save:")
                        .font(Theme.body)
                    ChatSyncFolderCardsView(
                        cards: [syncAvail, syncSyncing, syncDone, syncExpired],
                        onJoin: { _ in },
                        onOpenSyncPage: {}
                    )
                }
                .padding(.leading, Theme.Space.m + 2).padding(.trailing, Theme.Space.m).padding(.vertical, Theme.Space.s)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(alignment: .leading) {
                    ZStack(alignment: .leading) {
                        Rectangle().fill(Color.primary.opacity(0.03))
                        Rectangle().fill(Color.indigo.opacity(0.65)).frame(width: 2.5)
                    }
                    .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.small, style: .continuous))
                }
            }
            .padding(Theme.Space.xl)
            .frame(width: 560, height: 470, alignment: .topLeading)
            .background(.background)
        }
        await render("chat-first-share-folder-dark", size: NSSize(width: 400, height: 340), settings: true) {
            ChatShareFolderSheet(core: core, onInsert: { _ in })
                .background(.background)
        }
        if let parent = core.chatChannels().first {
            await render("chat-first-new-subchat-dark", size: NSSize(width: 420, height: 370), settings: true) {
                ChatNewSubchatSheet(core: core, parent: parent, onCreated: { _ in }, onCancel: {})
                    .background(.background)
            }
            if let sub = try? await core.chatNewSubchat(parentId: parent.id, title: "Secret Ops", memberDeviceIds: [], agents: false) {
                _ = try? await core.chatSend(
                    id: sub.id,
                    topic: nil,
                    body: "Private chat inside **\(parent.name)**. Only invited members can read and post here.",
                    replyTo: nil
                )
                await render("chat-first-subchat-window-dark", size: NSSize(width: 1080, height: 680)) {
                    let m = model(.chat(channelId: sub.id, topicId: nil), select: nil)
                    return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
                }
                _ = try? await core.chatLeave(id: sub.id)
            }
        }
    }

    /// Folder sync (SPEC 7G.5): the window page, the menu's submenu (a stand-in: a real menu cannot be drawn
    /// offscreen), the add and edit modals, and turning on Finder badges.
    private func renderSync() async {
        let sync = commands.sync
        let folders = core.syncSnapshot().folders
        let projects = folders.first { $0.conflicts > 0 }?.id
        for dark in [true, false] {
            let suffix = dark ? "dark" : "light"
            await render("sync-window-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                let m = model(.folderSync, select: nil)
                m.syncSelection = projects
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
            await render("sync-menu-\(suffix)", size: NSSize(width: 330, height: 420), dark: dark, settings: true) {
                SyncMenuPreview(snapshot: core.syncSnapshot(), hovered: 1, confirm: 2)
            }
            await render("sync-add-local-\(suffix)", size: NSSize(width: 480, height: 250), dark: dark, settings: true) {
                let m = SyncAddModel(core: core)
                m.form.folder = NSHomeDirectory() + "/Documents/Novel"
                return SyncAddView(model: m)
            }
            let link = (try? await core.syncCreateInvite(id: folders[0].id, role: .readOnly, maxUses: 1, validDays: 7, channelId: core.syncSnapshot().folders[0].channelId))?.link ?? ""
            // (Once its link's places are read: off the main thread.)
            let shared = SyncAddModel(core: core, prefill: link)
            await shared.ready()
            await render("sync-add-shared-\(suffix)", size: NSSize(width: 480, height: 290), dark: dark, settings: true) {
                SyncAddView(model: shared)
            }
            await render("sync-add-bad-\(suffix)", size: NSSize(width: 480, height: 340), dark: dark, settings: true) {
                let m = SyncAddModel(core: core, prefill: "SWW-NOTAKEY")
                m.error = "Folders in iCloud Drive or other cloud storage cannot be synced."
                return SyncAddView(model: m)
            }
            await render("sync-edit-\(suffix)", size: NSSize(width: 500, height: 560), dark: dark, settings: true) {
                let m = SyncEditModel(core: core, id: folders[0].id)
                m.optionsOpen = true
                return SyncEditView(model: m, actions: sync)
            }
            _ = try? await core.syncCreateInvite(id: folders[0].id, role: .readWrite, maxUses: 1, validDays: 7, channelId: nil)
            // (Each Share dialog once the core has drawn it: its reads are off the main thread.)
            let share = SyncShareModel(core: core, id: folders[0].id, copied: true)
            await share.ready()
            await render("sync-share-\(suffix)", size: NSSize(width: 460, height: 440), dark: dark, settings: true) {
                SyncShareView(model: share, actions: sync)
            }
            // A sharing period running: the countdown with Extend.
            _ = try? await core.syncSetShareUntil(id: folders[0].id, untilS: UInt64(Date().timeIntervalSince1970) + 7 * 86_400 - 3_600)
            let period = SyncShareModel(core: core, id: folders[0].id)
            await period.ready()
            await render("sync-share-period-\(suffix)", size: NSSize(width: 460, height: 360), dark: dark, settings: true) {
                SyncShareView(model: period, actions: sync)
            }
            // Share ▸ Seedwell on a folder not synced yet: add and share in one.
            let new = SyncShareModel(core: core, newFolder: NSHomeDirectory() + "/Documents/Novel")
            await new.ready()
            await render("sync-share-new-\(suffix)", size: NSSize(width: 460, height: 330), dark: dark, settings: true) {
                SyncShareView(model: new, actions: sync)
            }
            for (name, state) in [("off", (false, false)), ("badges-on", (true, false)), ("on", (true, true))] {
                await render("finder-setup-\(name)-\(suffix)", size: NSSize(width: 460, height: state.0 ? 260 : 330), dark: dark, settings: true) {
                    FinderSetupView(model: FinderSetupModel(check: { (badges: state.0, shareMenu: state.1) }))
                }
            }
        }
        // Channels (SPEC 7G.7): the mock's first channel's page, and the New Channel window.
        for dark in [true, false] {
            let suffix = dark ? "dark" : "light"
            await render("chats-window-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                let m = model(.chat(channelId: core.chatChannels().first?.id ?? "", topicId: nil), select: nil)
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
            await render("chats-topic-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                let c = core.chatChannels().first?.id ?? ""
                let m = model(.chat(channelId: c, topicId: core.chatTopics(channelId: c).first?.id), select: nil)
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
            await render("chats-agents-\(suffix)", size: NSSize(width: 1180, height: 1380), dark: dark) {
                // Agents writing Markdown, each with its name and computer.
                let c = core.chatChannels().first { $0.name == "Release notes" }?.id ?? ""
                return MainWindowView(model: model(.chat(channelId: c, topicId: nil), select: nil), commands: commands, settings: settings, nav: SettingsNavigation())
            }
            // Groups of channels (SPEC 7G.7 Groups): "Agents" (its icon from its name) holding Release notes, open and
            // closed (its unread count then), above the plain list; the group goes again so later shots are as before.
            if let notes = core.chatChannels().first(where: { $0.name == "Release notes" }),
               let g = try? await core.chatGroupNew(name: "Agents", icon: nil, channelId: notes.id) {
                // Closed first: showing the open one's channel reads it.
                for open in [false, true] {
                    await render("chats-groups-\(open ? "open" : "closed")-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                        // Open: its channel shown; closed: a channel of the plain list, the group's count beside it.
                        let shown = open ? notes.id : core.chatChannels().first { $0.id != notes.id }?.id ?? ""
                        let m = model(.chat(channelId: shown, topicId: nil), select: nil)
                        if !open { m.setGroupOpen(g.id, false) }
                        return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
                    }
                }
                _ = try? await core.chatGroupDelete(id: g.id)
            }
            await render("chats-direct-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                let m = model(.direct(deviceId: core.chatDirects().first?.deviceId ?? ""), select: nil)
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
            await render("chat-markdown-\(suffix)", size: NSSize(width: 820, height: 1700), dark: dark, settings: true) {
                // Complex messages (the core's `chatSampleMessages`) as the conversation shows them: in a scroll view, as there.
                ScrollView { VStack(alignment: .leading, spacing: 0) {
                    ForEach(Self.sampleCards(), id: \.id) { ChatMessageRow(card: $0) }
                }
                .padding(.horizontal, Theme.Space.xl).padding(.vertical, Theme.Space.l) }
                .frame(width: 820, height: 1700)
                .background(.background)
            }
            await render("chat-new-\(suffix)", size: NSSize(width: 440, height: 240), dark: dark, settings: true) {
                ChatNewView(model: ChatNewModel(core: core, prefill: nil))
            }
            let notes = core.chatChannels().first { $0.name == "Release notes" }?.id ?? ""
            await render("chat-reply-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                // Reply on the other person's message: the reply bar on top of the composer.
                let m = model(.chat(channelId: notes, topicId: nil), select: nil)
                m.loadChatMessages()
                if let card = m.chatPage?.messages.last(where: { $0.who == .theirs }) { m.reply(to: card) }
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
            await render("chat-code-copy-\(suffix)", size: NSSize(width: 820, height: 520), dark: dark, settings: true) {
                // The pointer on a code block (an agent's Markdown): its copy button in the top-right corner.
                let m = model(.chat(channelId: notes, topicId: nil), select: nil)
                m.loadChatMessages()
                let cards = (m.chatPage?.messages ?? []).filter { $0.who == .ourAgent }
                return ScrollView { VStack(alignment: .leading, spacing: 0) {
                    ForEach(cards, id: \.id) { ChatMessageRow(card: $0, core: core) }
                }
                .padding(.horizontal, Theme.Space.xl).padding(.vertical, Theme.Space.l) }
                .environment(\.chatCodeHover, true)
                .frame(width: 820, height: 520)
                .background(.background)
            }
            // The pointer on a message: its time, Tag and Reply under it, at the right end of its line (a message inside a
            // run: the user's first; the last of a run: the other person's), and in a private conversation.
            let direct = core.chatDirects().first?.deviceId ?? ""
            for (name, place, pick) in [("inrun", LibraryModel.Section.chat(channelId: notes, topicId: nil), { (c: [ChatMessageCard]) in c.first { $0.who == .mine && $0.meta == nil } }),
                                        ("last", .chat(channelId: notes, topicId: nil), { c in c.last { $0.who == .theirs } }),
                                        ("direct", .direct(deviceId: direct), { c in c.first { $0.meta == nil && $0.who == .theirs } }),
                                        ("direct-last", .direct(deviceId: direct), { c in c.first { $0.who == .mine } })] {
                await render("chat-hover-\(name)-\(suffix)", size: NSSize(width: 820, height: 640), dark: dark, settings: true) {
                    let m = model(place, select: nil)
                    m.loadChatMessages()
                    let page = m.chatPage
                    let cards = page?.messages ?? []
                    let hovered = pick(cards)?.id
                    return ScrollView { VStack(alignment: .leading, spacing: 0) {
                        ForEach(cards, id: \.id) { ChatMessageRow(card: $0, core: core, bubbles: page?.bubbles ?? false, hovered: $0.id == hovered) }
                    }
                    .padding(.horizontal, Theme.Space.xl).padding(.vertical, Theme.Space.l) }
                    .frame(width: 820, height: 640)
                    .background(.background)
                }
            }
        }
        await renderFiles()
        await renderImages()
        await renderImageLayouts()
        await render("settings-folderSync-light", size: NSSize(width: 860, height: 900), dark: false, settings: true) {
            SettingsView(model: settings, nav: nav(.folderSync))
        }
    }

    /// The core's sample conversation as cards, in a channel this Mac may only read (no Reply or tags under the pointer).
    nonisolated static func sampleCards() -> [ChatMessageCard] {
        let c = SyncChannel(id: "C", name: "Samples", role: .readOnly, shareUntilS: nil, members: 2, online: 1, unread: 0, lastMessageS: nil,
                            muted: false, agents: true, wakeCommand: nil, progress: nil, problem: nil, waiting: nil, gone: [])
        let read = ChatPageRead(messages: chatSampleMessages(), pending: [], follow: nil, directAgents: .off)
        let input = ChatPageInput(place: .chat(channelId: "C", topicId: nil), title: c.name, channel: c, topic: nil, direct: nil, read: read,
                                  members: [], nowUnixS: UInt64(Date().timeIntervalSince1970))
        return chatPageModel(input: input, clock: MacClock(), host: hostWindowsAll())?.messages ?? []
    }

    /// Files in chat (SPEC 7G.7 Files): a card in each state, the pending sends, the question before opening a script,
    /// and a private message with a file. Fixtures made by the core (`chatFileSamples`, the mock's conversation), never
    /// chat state.
    private func renderFiles() async {
        let samples = chatFileSamples()
        for dark in [true, false] {
            let suffix = dark ? "dark" : "light"
            for s in samples.cards {
                await render("chat-file-\(s.label)-\(suffix)", size: NSSize(width: 420, height: 130), dark: dark, settings: true) {
                    ChatFileCardView(core: core, place: "", card: s.card).padding(16)
                        .frame(width: 420, height: 130, alignment: .topLeading).background(.background)
                }
            }
            await render("chat-file-pending-\(suffix)", size: NSSize(width: 620, height: 140), dark: dark, settings: true) {
                ChatPendingSendsView(core: core, place: "", pending: samples.pending) {}.padding(16)
                    .frame(width: 620, height: 140, alignment: .topLeading).background(.background)
            }
            await renderAlert("chat-file-open-script-\(suffix)", dark: dark, ChatFileCardView.alert(samples.confirm))
            await render("chat-file-direct-\(suffix)", size: NSSize(width: 1180, height: 760), dark: dark) {
                let m = model(.direct(deviceId: core.chatDirects().first?.deviceId ?? ""), select: nil)
                return MainWindowView(model: m, commands: commands, settings: settings, nav: SettingsNavigation())
            }
        }
    }

    /// Images in a conversation, every shape (the core's `chatImageLayoutSamples`): a wide photo, a tall screenshot, a
    /// small picture and an icon at their own sizes, and a five-image gallery (its second image shown) with a file
    /// under it, in a channel and in a private conversation. Never chat state.
    private func renderImageLayouts() async {
        // Made off the main thread: drawing nine pictures at Retina size takes a moment.
        let samples = await Task.detached { chatImageLayoutSamples(maxSide: ChatImageLayout.side) }.value
        let byLabel = Dictionary(uniqueKeysWithValues: samples.map { ($0.label, $0.image) })
        let byHash = Dictionary(uniqueKeysWithValues: samples.map { ($0.image.hash, $0) })
        let file = chatFileSamples().cards.first { $0.label == "available" }?.card
        let start = UInt64(Date().timeIntervalSince1970) - 3_600
        let me = "D0"
        func message(_ n: Int, _ device: String, _ name: String, _ user: String, agent: String? = nil, _ body: String, _ labels: [String], files: [ChatFileCard] = []) -> SyncMessage {
            SyncMessage(id: "img\(n)-c0ffee", channelId: "C", authorDevice: device, authorName: name, authorUser: user, isMe: device == me, agent: agent,
                        atS: start + UInt64(n) * 400, replyTo: nil, topic: nil, kind: .text, body: body,
                        images: labels.compactMap { byLabel[$0] }, files: files, place: "C")
        }
        let messages = [
            message(1, "D1", "Kari's iPhone", "Kari", "Utsikten fra hytta i kveld", ["wide"]),
            message(2, me, "Kristian's MacBook Pro", "Kristian", "", ["tall"]),
            message(3, "D1", "Kari's iPhone", "Kari", "Ny logo-skisse", ["small"]),
            message(4, "D2", "Studio iMac", "", agent: "Website", "The favicon at its own size:", ["icon"]),
            message(5, me, "Kristian's MacBook Pro", "Kristian", "Bilder fra turen: utsikten fra toppen ![Image 2](att:2), og hytta i snøen ![Image 4](att:4).", (1...5).map { "gallery-\($0)" }, files: file.map { [$0] } ?? []),
        ]
        let channel = SyncChannel(id: "C", name: "Hytta", role: .owner, shareUntilS: nil, members: 3, online: 2, unread: 0, lastMessageS: nil,
                                  muted: false, agents: true, wakeCommand: nil, progress: nil, problem: nil, waiting: nil, gone: [])
        let read = ChatPageRead(messages: messages, pending: [], follow: nil, directAgents: .off, ownDevices: [me])
        let inChannel = ChatPageInput(place: .chat(channelId: "C", topicId: nil), title: "Hytta", channel: channel, topic: nil, direct: nil, read: read,
                                      members: [], nowUnixS: UInt64(Date().timeIntervalSince1970))
        let direct = SyncDirect(deviceId: "D1", name: "Kari's iPhone", user: "Kari", online: true, unread: 0, lastMessageS: nil)
        let privately = ChatPageRead(messages: messages.filter { $0.authorDevice != "D2" }, pending: [], follow: nil, directAgents: .off, ownDevices: [me])
        let inDirect = ChatPageInput(place: .direct(deviceId: "D1"), title: "Kari (Kari's iPhone)", channel: nil, topic: nil, direct: direct, read: privately,
                                     members: [], nowUnixS: UInt64(Date().timeIntervalSince1970))
        for (name, input) in [("channel", inChannel), ("direct", inDirect)] {
            guard let page = chatPageModel(input: input, clock: MacClock(), host: hostWindowsAll()) else { continue }
            for dark in [true, false] {
                await render("chat-images-\(name)-\(dark ? "dark" : "light")", size: NSSize(width: 900, height: 2300), dark: dark, settings: true) {
                    ScrollView { VStack(alignment: .leading, spacing: 0) {
                        ForEach(page.messages, id: \.id) { ChatMessageRow(card: $0, core: core, bubbles: page.bubbles) }
                    }
                    .frame(maxWidth: ChatLook.column)
                    .padding(.horizontal, Theme.Space.xl).padding(.vertical, Theme.Space.l) }
                    .environment(\.chatImageSamples, byHash)
                    .environment(\.chatGalleryStart, 1)
                    .frame(width: 900, height: 2300)
                    .background(.background)
                }
            }
        }
    }

    /// Images in chat (SPEC 7G.7 Attachments): an image in each state with its preview or picture, and the composer's
    /// chips. Fixtures made by the core (`chatImageSamples`), never chat state.
    private func renderImages() async {
        let samples = await Task.detached { chatImageSamples(maxSide: ChatImageLayout.side) }.value
        for dark in [true, false] {
            let suffix = dark ? "dark" : "light"
            for s in samples.images {
                let size = ChatImageLayout.fit(width: s.image.width, height: s.image.height)
                let canvas = NSSize(width: size.width + 32, height: size.height + 52)
                await render("chat-image-\(s.label)-\(suffix)", size: canvas, dark: dark, settings: true) {
                    ChatImageTile(core: core, channelId: "", image: s.image, sample: s).padding(16)
                        .frame(width: canvas.width, height: canvas.height, alignment: .topLeading).background(.background)
                }
            }
            await render("chat-image-chips-\(suffix)", size: NSSize(width: 620, height: 120), dark: dark, settings: true) {
                let images = ChatComposerImages()
                images.items = samples.drafts.map {
                    ChatComposerImage(input: ChatImageInput(name: $0.name, path: nil, bytes: nil), draft: $0, chip: NSImage(data: $0.previewPng))
                }
                return ChatComposerChips(images: images, core: core).padding(16)
                    .frame(width: 620, height: 120, alignment: .topLeading).background(.background)
            }
            // The composer after two images were dropped into its text: each reference where it landed (the core's
            // `chatComposerWithImages`, as a drop calls it), set apart in the accent colour, and the two attachments.
            let channel = core.chatChannels().first?.id ?? ""
            let m = model(.chat(channelId: channel, topicId: nil), select: nil)
            m.loadChatMessages()
            var text = "Before and after the fix: which one reads better?"
            for (n, word) in ["Before", "after"].enumerated() {
                let r = (text as NSString).range(of: word)
                let at = ChatTextRange(start: UInt32(r.location + r.length), length: 0)
                text = chatComposerWithImages(draft: text, first: UInt32(n), count: 1, at: at)?.text ?? text
            }
            if let page = m.chatPage, page.composer.canPost {
                await render("chat-composer-drop-\(suffix)", size: NSSize(width: 720, height: 150), dark: dark, settings: true) {
                    let images = ChatComposerImages()
                    // The samples' one picture, dropped twice.
                    let picture = samples.drafts.filter { !$0.file }.prefix(1)
                    images.items = (picture + picture).map {
                        ChatComposerImage(input: ChatImageInput(name: $0.name, path: nil, bytes: nil), draft: $0, chip: NSImage(data: $0.previewPng))
                    }
                    return ChatComposerView(model: m, page: page, draft: .constant(text), selection: .constant(NSRange(location: 0, length: 0)),
                                            typing: .constant(false), images: images, send: {})
                        .padding(Theme.Space.l).frame(width: 720, height: 150, alignment: .bottom).background(.background)
                }
            }
        }
    }

    /// An alert's window, drawn as it is laid out (never run: nothing waits for an answer).
    private func renderAlert(_ name: String, dark: Bool, _ alert: NSAlert) async {
        guard wanted(name) else { return }
        UIAction.mark("render \(name)")
        alert.window.animationBehavior = .none
        alert.window.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        alert.layout()
        alert.window.setFrameOrigin(SnapshotWindow.offscreen)
        alert.window.orderFront(nil)
        defer { alert.window.close() }
        guard let frame = alert.window.contentView?.superview, let rep = await SnapshotWindow.settledImage(of: frame),
              SnapshotWindow.save(rep, to: URL(fileURLWithPath: dir).appendingPathComponent("\(name).png")) == nil else { return }
        print("wrote \(name).png (\(rep.pixelsWide)x\(rep.pixelsHigh))")
    }

    private func nav(_ tab: SettingsTab) -> SettingsNavigation {
        let n = SettingsNavigation()
        n.tab = tab
        return n
    }

    func model(_ s: LibraryModel.Section, select: String?) -> LibraryModel {
        let m = LibraryModel(core: core, section: s)
        if select == "sprite" { m.setSelection(m.snapshot.downloading.dropFirst().first.map { [$0.id] } ?? []) }
        return m
    }

    /// Stands in for the real popover (a separate window that cannot be captured offscreen).
    @ViewBuilder private func infoOverlay(_ m: LibraryModel) -> some View {
        if let row = m.snapshot.downloading.dropFirst().first {
            InfoCard(core: core, row: row, commands: commands)
                .background(RoundedRectangle(cornerRadius: 14).fill(.regularMaterial))
                .overlay(RoundedRectangle(cornerRadius: 14).stroke(.primary.opacity(0.12), lineWidth: 0.5))
                .shadow(color: .black.opacity(0.35), radius: 24, y: 8)
                .padding(.top, 205).padding(.trailing, 40)
        }
    }

    /// A window's frame view drawn once settled, as QA's shots draw one: with its vibrant layers (the sidebar's
    /// material, labels and icons) composited in the app (`VibrancyPass`). A plain `cacheDisplay` leaves the window
    /// server's part out, and every main-window render had a blank sidebar.
    static func windowImage(_ frame: NSView) async -> NSBitmapImageRep? {
        for _ in 0..<6 {
            try? await Task.sleep(for: .milliseconds(20))
            frame.layoutSubtreeIfNeeded()
        }
        return await SnapshotWindow.settled {
            frame.layoutSubtreeIfNeeded()
            return VibrancyPass.image(of: frame)
        }
    }

    func render<V: View>(_ name: String, size: NSSize, dark: Bool = true, settings: Bool = false,
                         @ViewBuilder _ content: () -> V) async {
        guard wanted(name) else { return }
        UIAction.mark("render \(name)")
        let w = SnapshotWindow(contentViewController: NSHostingController(rootView: content()))
        w.styleMask = settings ? [.titled, .closable, .fullSizeContentView] : [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
        w.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        w.titlebarAppearsTransparent = true
        if settings { w.titleVisibility = .hidden }
        if !settings { w.titleVisibility = .hidden; w.toolbarStyle = .unified }
        w.setContentSize(size)
        w.setFrameOrigin(SnapshotWindow.offscreen)
        w.orderFront(nil)
        // Told once that it became key and main (nothing reaches the window server): the sidebar's vibrancy follows
        // the key changes it is told of, not `isKeyWindow`, and drew dim and inactive without it (as QuietRun.drawActive).
        w.becomeMain()
        w.becomeKey()
        w.makeFirstResponder(nil)
        defer { w.contentViewController = nil; w.close() }
        guard let frame = w.contentView?.superview, let rep = await Self.windowImage(frame),
              SnapshotWindow.save(rep, to: URL(fileURLWithPath: dir).appendingPathComponent("\(name).png")) == nil else { return }
        print("wrote \(name).png (\(rep.pixelsWide)x\(rep.pixelsHigh))")
    }
}

/// A snapshot's window: off every screen and never really key, so the renderer never becomes the active app and never
/// takes the user's keys or focus (a Space typed for another app once replaced the selected link of the add modal's
/// focused field). It draws as the key and main window all the same (accent colours, not the grey inactive look),
/// may be larger than the screen (snapshots are not clipped on small displays) and takes no input.
class SnapshotWindow: NSWindow {
    /// Far from every screen: nothing shows, and the pointer never lights a row.
    static let offscreen = NSPoint(x: -30_000, y: -30_000)

    /// No ordering animation: it would never end off every screen. Each one kept a system worker thread waiting
    /// (`-[NSAnimation _runBlocking]`) for good; a render left sixty of them, the pool ran dry, and the shutdown of the
    /// quit after it never got a thread.
    override init(contentRect: NSRect, styleMask style: NSWindow.StyleMask, backing backingStoreType: NSWindow.BackingStoreType, defer flag: Bool) {
        super.init(contentRect: contentRect, styleMask: style, backing: backingStoreType, defer: flag)
        animationBehavior = .none
    }

    override var isKeyWindow: Bool { true }
    override var isMainWindow: Bool { true }
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect { frameRect }

    /// `view` drawn at 2x (whatever the display) once it has settled: SwiftUI lays out and loads over several run loop
    /// turns, so it is drawn every 50 ms until two drawings in a row are the same, or for `limit` at most (something
    /// that keeps moving). `before` runs before each drawing (a state the window may undo, such as a row's hover).
    static func settledImage(of view: NSView, limit: Duration = .seconds(1.3), before: () -> Void = {}) async -> NSBitmapImageRep? {
        await settled(limit: limit) {
            before()
            view.layoutSubtreeIfNeeded()
            return image(of: view)
        }
    }

    /// What `draw` draws, drawn every 50 ms until two drawings in a row are the same, or for `limit` at most. Each
    /// drawing is one of the renderer's captures (`RendererCaptures`): the hang watchdog does not count it (up to
    /// `capture_excused_ms` each) as the app stalling or stuttering; what the main thread does between two drawings it
    /// still counts.
    static func settled(limit: Duration = .seconds(1.3), _ draw: () -> NSBitmapImageRep?) async -> NSBitmapImageRep? {
        let clock = ContinuousClock()
        let end = clock.now + limit
        var last: Data?
        while true {
            try? await Task.sleep(for: .milliseconds(50))
            let drawn: (NSBitmapImageRep, Data?)? = RendererCaptures.shared.capture {
                guard let rep = draw() else { return nil }
                return (rep, rep.bitmapData.map { Data(bytes: $0, count: rep.bytesPerRow * rep.pixelsHigh) })
            }
            guard let (rep, data) = drawn else { return nil }
            if data == last || clock.now >= end { return rep }
            last = data
        }
    }

    /// `rep` as a PNG file at `url`; nil when written, else why not. The encoding (a 2x window, up to a second under
    /// load) and the write are the renderer's own work, not the app's: one of its captures (`captures`), which the hang
    /// watchdog does not count against the app.
    static func save(_ rep: NSBitmapImageRep, to url: URL, captures: RendererCaptures = .shared) -> String? {
        captures.capture {
            guard let png = rep.representation(using: .png, properties: [:]) else { return "no PNG" }
            try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            do { try png.write(to: url) } catch { return error.localizedDescription }
            return nil
        }
    }

    /// `view` drawn now at 2x: a retina-sized rep whose point size is the view's.
    static func image(of view: NSView) -> NSBitmapImageRep? {
        let b = view.bounds
        guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(b.width * 2), pixelsHigh: Int(b.height * 2),
                                         bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                         colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0) else { return nil }
        rep.size = b.size
        view.cacheDisplay(in: b, to: rep)
        return rep
    }

    override func sendEvent(_ event: NSEvent) {
        if !Self.isInput(event.type) { super.sendEvent(event) }
    }

    /// Key equivalents (Return, Escape, ⌘-keys) are handled here and go no further, not to the menu either.
    override func performKeyEquivalent(with event: NSEvent) -> Bool { true }

    /// Typing, clicks, scrolling and the pointer (hover would light rows): what the user does, not the renderer.
    static func isInput(_ type: NSEvent.EventType) -> Bool {
        switch type {
        case .keyDown, .keyUp, .flagsChanged,
             .leftMouseDown, .leftMouseUp, .leftMouseDragged, .rightMouseDown, .rightMouseUp, .rightMouseDragged,
             .otherMouseDown, .otherMouseUp, .otherMouseDragged, .mouseMoved, .mouseEntered, .mouseExited, .cursorUpdate,
             .scrollWheel, .magnify, .rotate, .swipe, .smartMagnify, .gesture, .beginGesture, .endGesture, .pressure,
             .tabletPoint, .tabletProximity:
            true
        default:
            false
        }
    }
}

/// The Folder Sync submenu drawn from its real row views on the menu's material (QA: a real NSMenu cannot be
/// captured offscreen). Row `hovered` shows the hover buttons; a confirmation is open under row `confirm`.
private struct SyncMenuPreview: NSViewRepresentable {
    let snapshot: SyncSnapshot
    var hovered: Int?
    var confirm: Int?

    func makeNSView(context: Context) -> NSView {
        let width: CGFloat = 330
        let removal = SyncRemoval()
        if let c = confirm, snapshot.folders.indices.contains(c) { removal.toggle(id: snapshot.folders[c].id, onlyHere: 0) }
        let m = syncMenuModel(snapshot: snapshot, removal: removal, host: hostWindowsAll())
        var views: [NSView] = []
        let top = NSView(frame: NSRect(x: 0, y: 0, width: width, height: 5))
        views.append(top)
        for (i, r) in m.rows.enumerated() {
            let row = MenuSyncRow(row: r)
            // A row drops its hover when it joins a window: light it once it is there.
            if i == hovered { DispatchQueue.main.async { row.hovered = true } }
            views.append(row)
            if let c = m.confirm, c.folderId == r.id { views.append(SyncConfirmPanel(confirm: c, width: width)) }
        }
        if let add = m.add {
            let sep = NSBox(frame: NSRect(x: 14, y: 0, width: width - 28, height: 11))
            sep.boxType = .separator
            let sepWrap = NSView(frame: NSRect(x: 0, y: 0, width: width, height: 11))
            sep.frame = NSRect(x: 14, y: 5, width: width - 28, height: 1)
            sepWrap.addSubview(sep)
            views.append(sepWrap)
            views.append(MenuCheckRow(content: .init(title: add.title), width: width) {})
        }
        let total = views.reduce(0) { $0 + $1.frame.height } + 5
        let root = NSVisualEffectView(frame: NSRect(x: 0, y: 0, width: width, height: total))
        root.material = .menu
        root.state = .active
        var y = total
        for v in views {
            y -= v.frame.height
            v.frame = NSRect(x: 0, y: y, width: width, height: v.frame.height)
            root.addSubview(v)
        }
        return root
    }

    func updateNSView(_ nsView: NSView, context: Context) {}
}
