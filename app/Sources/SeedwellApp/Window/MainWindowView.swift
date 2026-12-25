import SwiftUI

struct MainWindowView: View {
    @Bindable var model: LibraryModel
    let commands: Commands
    let settings: SettingsModel
    let nav: SettingsNavigation

    var body: some View {
        NavigationSplitView {
            SidebarView(model: model, commands: commands)
                .navigationSplitViewColumnWidth(min: 200, ideal: 232, max: 280)
        } detail: {
            DetailView(model: model, commands: commands, settings: settings, nav: nav)
        }
        .frame(minWidth: 820, minHeight: 480)
    }
}

struct SidebarView: View {
    @Bindable var model: LibraryModel
    let commands: Commands

    var body: some View {
        let sb = model.view.sidebar
        List(selection: Binding(get: { model.section }, set: { if let new = $0, new != model.section { model.select(new) } })) {
            ForEach(sb.places, id: \.place) { p in
                Label {
                    HStack(spacing: 6) {
                        Text(p.title)
                        // A new download arrived while the user was in Settings or editing: a quiet dot, not a switch.
                        if let flag = p.flag {
                            SidebarAccentMark { Circle().fill($0).frame(width: 6, height: 6) }
                                .help(flag.help)
                                .accessibilityLabel(flag.accessibility)
                        }
                    }
                } icon: { Image(systemName: SidebarSymbols.symbol(p.icon)) }
                    .badge(Int(p.badge))
                    .help(p.help)
                    .tag(p.place)
            }
            // Torrents first: Downloads, Sharing, then collapsible Trackers right below them.
            if let trackers = sb.trackers {
                Section(isExpanded: Binding(get: { trackers.open }, set: { model.setTrackersOpen($0) })) {
                    ForEach(trackers.items, id: \.place) { t in
                        TrackerRow(item: t, editing: commands.favorites)
                            .tag(t.place)
                            .help(t.help)
                            .contextMenu { MenuEntriesView(entries: SidebarMenus.entries(for: t.place, model: model, commands: commands)) }
                    }
                } header: {
                    SidebarSectionHeader(title: trackers.title, holdsSelection: trackers.holdsSelection) {
                        model.setTrackersOpen(!trackers.open)
                    }
                }
            }
            // Collapsible Sharing subheader (same styling as Trackers): Folders & Direct.
            Section(isExpanded: Binding(get: { sb.sharing.open }, set: { model.setSharingOpen($0) })) {
                ForEach(sb.sharing.items, id: \.place) { item in
                    SidebarQuietPlaceRow(item: item)
                        .tag(item.place)
                        .help(item.help)
                }
            } header: {
                SidebarSectionHeader(title: sb.sharing.title, holdsSelection: sb.sharing.holdsSelection) {
                    model.setSharingOpen(!sb.sharing.open)
                }
            }
            // Collapsible Chats subheader (same styling as Trackers & Sharing): groups, channels, DMs, and New Channel….
            Section(isExpanded: Binding(get: { sb.chats.open }, set: { model.setChatsOpen($0) })) {
                ForEach(sb.chats.groups, id: \.id) { g in
                    DisclosureGroup(isExpanded: Binding(get: { g.open }, set: { model.setGroupOpen(g.id, $0) })) {
                        ForEach(g.channels, id: \.item.place) { c in ChannelDisclosure(c: c, model: model, commands: commands) }
                    } label: {
                        ChatSidebarRow(icon: SidebarSymbols.group(g.icon), name: g.title, unread: g.unread, iconLabel: g.iconLabel,
                                       iconAccent: g.holdsSelection)
                            .contentShape(Rectangle())
                            .onTapGesture { model.setGroupOpen(g.id, !g.open) }
                            .help(g.help)
                            .contextMenu { MenuEntriesView(entries: SidebarMenus.groupEntries(g.id, model: model, commands: commands)) }
                    }
                }
                ForEach(sb.chats.channels, id: \.item.place) { c in ChannelDisclosure(c: c, model: model, commands: commands) }
                ForEach(sb.chats.directs, id: \.place) { d in
                    ChatSidebarRow(icon: SidebarSymbols.symbol(d.icon), name: d.title, unread: d.unread, online: d.online)
                        .tag(d.place)
                        .help(d.help)
                }
                if let add = sb.chats.add {
                    SidebarNewChannelButton(title: add.title, help: add.help) { commands.chat.showNew() }
                }
            } header: {
                SidebarSectionHeader(title: sb.chats.title, unread: sb.chats.unread, holdsSelection: sb.chats.holdsSelection, help: sb.chats.help) {
                    model.setChatsOpen(!sb.chats.open)
                }
            }
        }
        .listStyle(.sidebar)
        // A channel moved into or out of a group (or a group made or deleted) builds the list anew instead of moving
        // rows between parents in place: the outline list left the moved channel's old row view drawn at its place
        // (row -1, no longer in the list), and once the group closed the next channel's row was drawn over it, two names
        // in one row. Opening and closing keep the list (and their animation).
        .id(Self.groupsKey(sb.chats))
        .safeAreaInset(edge: .bottom, spacing: 0) {
            let f = sb.footer
            HStack(spacing: 10) {
                // Only the live rates; the limits are in the tooltips.
                if let down = f.down {
                    Text(down.text)
                        .font(Theme.body.weight(.medium)).foregroundStyle(.primary)
                        .help(down.help)
                }
                if let up = f.up {
                    Text(up.text)
                        .font(Theme.body.weight(.medium)).foregroundStyle(.primary)
                        .help(up.help)
                }
                if let help = f.limitSpeed {
                    Image(systemName: "tortoise.fill").font(.system(size: Theme.Icon.small)).foregroundStyle(.secondary)
                        .help(help)
                }
                // Quiet, not an alert: the engine holds its requests and checks again by itself.
                if let offline = f.offline {
                    Text(offline.text).help(offline.help)
                }
                Spacer()
                SidebarIconButton(symbol: f.settingsActive ? "gearshape.fill" : "gearshape", help: f.settingsHelp, label: f.settingsLabel,
                                  active: f.settingsActive) { commands.showSettings(nil) }
            }
            .font(Theme.caption).monospacedDigit()
            .lineLimit(1).minimumScaleFactor(0.7)
            .foregroundStyle(.secondary)
            .padding(.leading, 18).padding(.trailing, 10).padding(.vertical, 8)
        }
    }
}

extension SidebarView {
    /// Which groups there are and which channels each holds, not whether they are open.
    static func groupsKey(_ chats: SidebarChats) -> String {
        chats.groups.map { g in g.id + ":" + g.channels.map { "\($0.item.place)" }.joined(separator: ",") }.joined(separator: "|")
    }
}

/// Unified collapsible sidebar subheader styling shared by Trackers, Sharing, and Chats.
struct SidebarSectionHeader: View {
    let title: String
    var unread: UInt32 = 0
    var holdsSelection: Bool = false
    var help: String = ""
    let toggle: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            Text(title)
            if holdsSelection {
                Circle().fill(Color.accentColor).frame(width: 6, height: 6)
            }
            Spacer(minLength: 4)
            if unread > 0 {
                Text("\(unread)")
                    .font(.system(size: 10, weight: .semibold)).monospacedDigit()
                    .foregroundStyle(.white)
                    .padding(.horizontal, 5).padding(.vertical, 1)
                    .background(Capsule().fill(Color.accentColor))
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: toggle)
        .help(help)
    }
}

/// A quiet secondary sidebar place (Folders, Direct): secondary icon and label, with a plain count instead of a system badge,
/// so torrents remain the visual focus. Turns crisp primary when selected on an accent row.
struct SidebarQuietPlaceRow: View {
    let item: SidebarItem
    @Environment(\.backgroundProminence) private var prominence

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: SidebarSymbols.symbol(item.icon))
                .frame(width: 20)
                .foregroundStyle(.secondary)
            Text(item.title)
                .lineLimit(1)
                .foregroundStyle(prominence == .increased ? .primary : .secondary)
            Spacer(minLength: 4)
            if let count = item.count {
                Text("\(count)").foregroundStyle(.secondary).monospacedDigit()
            }
        }
        .accessibilityElement(children: .combine)
    }
}

/// The sidebar's "+ New Channel…" action under Chats, aligned at parent level rather than indented under a chat group.
struct SidebarNewChannelButton: View {
    let title: String
    let help: String
    /// Test hook: reports the inner label's global frame so tests can verify the button aligns at
    /// parent level under the Chats section rather than indenting under a chat group.
    var onLabelFrame: ((CGRect) -> Void)?
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            if let onLabelFrame {
                Label(title, systemImage: "plus").foregroundStyle(.secondary)
                    .onGeometryChange(for: CGRect.self, of: { $0.frame(in: .global) }, action: onLabelFrame)
            } else {
                Label(title, systemImage: "plus").foregroundStyle(.secondary)
            }
        }
        .buttonStyle(.plain)
        .help(help)
        .accessibilityIdentifier("chat-new-channel")
    }
}

/// A channel in the sidebar: its General as the row, its topics and New Topic… under it while it is open.
struct ChannelDisclosure: View {
    let c: SidebarChannel
    let model: LibraryModel
    let commands: Commands

    var body: some View {
        DisclosureGroup(isExpanded: Binding(get: { c.open }, set: { model.setChannelOpen(c.item.place, $0) })) {
            ForEach(c.topics, id: \.place) { t in
                ChatSidebarRow(icon: SidebarSymbols.symbol(t.icon), name: t.title, unread: t.unread)
                    .tag(t.place)
                    .help(t.help)
            }
            ForEach(c.subChats, id: \.place) { sc in
                ChatSidebarRow(icon: SidebarSymbols.symbol(sc.icon), name: sc.title, unread: sc.unread, tag: sc.tag)
                    .tag(sc.place)
                    .help(sc.help)
                    .contextMenu { MenuEntriesView(entries: SidebarMenus.entries(for: sc.place, model: model, commands: commands)) }
            }
            if let add = c.newTopic {
                Button { SidebarMenus.run(.newTopic, on: c.item.place, commands: commands) } label: {
                    Label(add.title, systemImage: "plus").foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help(add.help)
            }
            if let addSub = c.newSubChat {
                Button { SidebarMenus.run(.newPrivateChat, on: c.item.place, commands: commands) } label: {
                    Label(addSub.title, systemImage: "lock.fill").foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help(addSub.help)
            }
        } label: {
            // Open, the channel's row is its General; closed, it counts its topics too.
            ChatSidebarRow(icon: SidebarSymbols.symbol(c.item.icon), name: c.item.title, unread: c.item.unread, tag: c.item.tag)
                .tag(c.item.place)
                .help(c.item.help)
                .contextMenu { MenuEntriesView(entries: SidebarMenus.entries(for: c.item.place, model: model, commands: commands)) }
        }
    }
}

/// The SF Symbols of the sidebar's items.
enum SidebarSymbols {
    static func symbol(_ icon: SidebarIcon) -> String {
        switch icon {
        case .downloads: "arrow.down.circle"
        case .sharing: "arrow.up.circle"
        case .folderSync: "arrow.triangle.2.circlepath"
        case .quickSend: "paperplane"
        case .channel: "bubble.left.and.bubble.right"
        case .mutedChannel: "bell.slash"
        case .privateChat: "lock.fill"
        case .topic: "number"
        case .person: "person.crop.circle"
        case .favoriteTracker: "star.fill"
        case .publicTracker: "globe"
        case .tracker: "dot.radiowaves.left.and.right"
        }
    }

    /// A group's icon (SPEC 7G.7 Groups): the one table of them on the Mac (Windows has its own, of Segoe Fluent glyphs).
    static func group(_ icon: ChatGroupIcon) -> String {
        switch icon {
        case .sparkles: "sparkles"
        case .folder: "folder"
        case .briefcase: "briefcase"
        case .house: "house"
        case .people: "person.2"
        case .star: "star"
        case .hammer: "hammer"
        case .book: "book"
        case .gameController: "gamecontroller"
        case .heart: "heart"
        case .globe: "globe"
        case .tray: "tray"
        }
    }
}

/// The context menus of the sidebar's items as the core lists them, run here (the window and QA both draw them).
@MainActor enum SidebarMenus {
    static func entries(for place: LibraryPlace, model: LibraryModel, commands: Commands) -> [MenuEntry] {
        menu(model.library.sidebarMenu(place: place)) { run($0, on: place, commands: commands) }
    }

    /// A group's menu (Rename Group…, Icon ▸, Move Up/Down, Delete Group); its commands run on that group.
    static func groupEntries(_ id: String, model: LibraryModel, commands: Commands) -> [MenuEntry] {
        menu(model.library.sidebarGroupMenu(groupId: id)) { runGroup($0, id, commands: commands) }
    }

    private static func menu(_ entries: [SidebarMenuEntry], _ run: @escaping @MainActor (SidebarCommand) -> Void) -> [MenuEntry] {
        entries.map { e in
            switch e {
            case .separator:
                return .separator
            case let .submenu(title, children):
                return .submenu(title, menu(children, run))
            case let .item(title, command, destructive, checked, enabled, _):
                return .item(title, checked: checked, enabled: enabled, role: destructive ? .destructive : .normal) { run(command) }
            }
        }
    }

    /// A group command on the group as it is now (the menu may have been open a while).
    static func runGroup(_ command: SidebarCommand, _ id: String, commands: Commands) {
        guard let g = commands.core.chatGroups().first(where: { $0.id == id }) else { return }
        let chat = commands.chat
        switch command {
        case .renameGroup: chat.renameGroup(g)
        case .setGroupIcon(let icon): chat.setGroupIcon(g, icon)
        case .moveGroupUp: chat.moveGroup(g, up: true)
        case .moveGroupDown: chat.moveGroup(g, up: false)
        case .deleteGroup: chat.deleteGroup(g)
        default: break
        }
    }

    static func run(_ command: SidebarCommand, on place: LibraryPlace, commands: Commands) {
        switch place {
        case .tracker(let id):
            let fav = commands.favorites
            switch command {
            case .trackerInfo: fav.openInfo(id)
            case .renameTracker: fav.beginRename(id)
            case .removeFavorite: fav.askRemove(id)
            case .saveAsFavorite: fav.saveAsFavorite(id)
            default: break
            }
        case .chat(let id, _):
            // The channel as it is now (the menu may have been open a while).
            guard let c = commands.core.chatChannels().first(where: { $0.id == id }) else { return }
            let chat = commands.chat
            switch command {
            case .shareChannel: chat.share(c.id)
            case .newTopic: chat.newTopic(c)
            case .newPrivateChat: chat.newPrivateChat(c)
            case .mute: chat.setMuted(c, true)
            case .unmute: chat.setMuted(c, false)
            case .renameChannel: chat.rename(c)
            case .leaveChannel: chat.leave(c)
            case .channelAgents: chat.askAgents(c)
            case .setFollow(let on): chat.setFollow(c, on)
            case .moveToGroup(let group): chat.moveToGroup(c, group)
            case .removeFromGroup: chat.moveToGroup(c, nil)
            case .newGroup: chat.newGroup(with: c)
            default: break
            }
        default:
            break
        }
    }
}

/// A borderless sidebar button: a secondary-colour symbol with a soft highlight under the pointer.
struct SidebarIconButton: View {
    let symbol: String
    let help: String
    /// What a screen reader says (the help without its shortcut).
    let label: String
    var active = false
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: Theme.Icon.regular))
                .foregroundStyle(active ? Color.accentColor : hovering ? Color.primary : Color.secondary)
                .frame(width: 26, height: 24)
                .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Color.primary.opacity(hovering || active ? 0.10 : 0)))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .help(help)
        .accessibilityLabel(label)
    }
}

struct DetailView: View {
    @Bindable var model: LibraryModel
    let commands: Commands
    let settings: SettingsModel
    let nav: SettingsNavigation

    var body: some View {
        content
            .navigationTitle(AppInfo.name)
            .toolbar(removing: .title)
            .toolbar {
                TitleToolbarItem(title: model.view.title, summary: model.view.summary, favorite: model.view.titleStar)
                ChatToolbarItem(model: model, actions: commands.chat)
                RemoveConfirmToolbarItem(model: model)
            }
            .sheet(isPresented: Binding(get: { model.view.addSheet != nil }, set: { if !$0 { model.closeAddSheet() } })) {
                if let sheet = model.addSheet {
                    AddSheet(commands: commands, sheet: sheet, text: Binding(get: { model.addSheet?.text ?? "" }, set: { model.setAddSheetText($0) }),
                             close: model.closeAddSheet)
                }
            }
            .sheet(isPresented: Binding(get: { commands.quickSend.sendSheetPresented }, set: { commands.quickSend.sendSheetPresented = $0 })) {
                QuickSendSendSheet(actions: commands.quickSend) { commands.quickSend.sendSheetPresented = false }
            }
            .sheet(isPresented: Binding(get: { commands.quickSend.receiveSheetPresented }, set: { commands.quickSend.receiveSheetPresented = $0 })) {
                QuickSendReceiveSheet(actions: commands.quickSend) { commands.quickSend.receiveSheetPresented = false }
            }
            .dropDestination(for: URL.self) { urls, _ in commands.add(urls: urls); return true }
            .overlay(alignment: .bottom) { PlayNoticeView(notice: commands.playNotice) }
            .animation(.easeOut(duration: 0.15), value: commands.playNotice.text)
    }

    @ViewBuilder private var content: some View {
        let v = model.view
        switch v.page {
        case .settings:
            SettingsView(model: settings, nav: nav)
        case .folderSync:
            SyncPage(model: model, actions: commands.sync)
        case .quickSend:
            QuickSendPage(model: model, commands: commands)
        case .missing:
            EmptyListNote(text: v.missing ?? "")
        case .conversation:
            // The core's page (`chatPageModel`); a private conversation and a channel are drawn alike.
            if model.directID != nil, let page = model.chatPage {
                ChatConversationView(
                    model: model,
                    page: page,
                    actions: commands.chat,
                    onQuickSend: { insert in commands.quickSend.openSend(stayOnPage: true, onCreated: insert) },
                    onReceiveQuickSend: { link in commands.quickSend.openReceive(link: link, stayOnPage: true) },
                    onRouteLink: { url in commands.open(model.core.routeLink(url: url)) }
                )
            } else if model.chat != nil, let page = model.chatPage {
                ChatConversationView(
                    model: model,
                    page: page,
                    actions: commands.chat,
                    onQuickSend: { insert in commands.quickSend.openSend(stayOnPage: true, onCreated: insert) },
                    onReceiveQuickSend: { link in commands.quickSend.openReceive(link: link, stayOnPage: true) },
                    onRouteLink: { url in commands.open(model.core.routeLink(url: url)) }
                )
            }
        case .trackerInfo:
            if let t = model.tracker { TrackerInfoPage(model: model, tracker: t, commands: commands) }
        case .list:
            if let list = v.list {
                RowList(model: model, commands: commands, list: list) {
                    if let t = model.tracker {
                        if let q = commands.favorites.removal, q.id == t.id {
                            FavoriteRemoveStrip(question: q, confirm: commands.favorites.confirmRemoval, cancel: commands.favorites.cancelRemoval)
                                .padding(.horizontal, 10).padding(.top, 8)
                        }
                        if let stats = model.trackerStats {
                            TrackerHeader(tracker: t, stats: stats, daily: model.daily, down: v.trackerRates?.down ?? 0, up: v.trackerRates?.up ?? 0)
                        }
                    }
                    if let empty = list.empty { EmptyListNote(text: empty) }
                }
            }
        }
    }
}

/// A channel's controls at the toolbar's trailing end (SPEC 7G.7), in the style of the other items there.
struct ChatToolbarItem: ToolbarContent {
    @Bindable var model: LibraryModel
    let actions: ChatActions

    var body: some ToolbarContent {
        if #available(macOS 26.0, *) {
            ToolbarItem(placement: .primaryAction) { controls }.sharedBackgroundVisibility(.hidden)
        } else {
            ToolbarItem(placement: .primaryAction) { controls }
        }
    }

    @ViewBuilder private var controls: some View {
        if model.chatID != nil || model.directID != nil, let page = model.chatPage {
            ChatToolbarControls(model: model, page: page, actions: actions)
        }
    }
}

/// The quiet line of a list with nothing in it ("No downloads", "No torrents on …").
struct EmptyListNote: View {
    let text: String

    var body: some View {
        Text(text)
            .font(Theme.body).foregroundStyle(.secondary)
            .frame(maxWidth: .infinity).padding(.top, 60)
    }
}

/// "Add a Download" (File › Add Magnet Link or URL…), as the core words it and accepts the link.
struct AddSheet: View {
    let commands: Commands
    let sheet: AddLinkSheet
    /// What was typed: the core keeps it while the sheet is open (a click in the notifier does not lose it).
    @Binding var text: String
    let close: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(sheet.title).font(Theme.headline)
            TextField(sheet.placeholder, text: $text).textFieldStyle(.roundedBorder).onSubmit(add)
            HStack {
                Button(sheet.chooseFileTitle) { close(); DispatchQueue.main.async { commands.chooseTorrentFile() } }
                    .help(sheet.chooseFileHelp)
                Spacer()
                Button(sheet.cancelTitle, role: .cancel, action: close).keyboardShortcut(.cancelAction)
                    .help(sheet.cancelHelp)
                Button(sheet.confirmTitle, action: add).keyboardShortcut(.defaultAction).disabled(addLinkSource(text: text) == nil)
                    .help(sheet.confirmHelp)
            }
        }
        .padding(20)
        .frame(width: 440)
    }

    private func add() {
        guard let source = addLinkSource(text: text) else { return }
        commands.add(source)
        close()
    }
}

/// The page title at the leading edge of the title bar: the section's name (a tracker's own name, with its
/// star when it is a favorite), and under it the section's calm summary line. On macOS 26+ toolbar items
/// share a glass capsule by default; the title is not a control, so it sits directly on the bar.
struct TitleToolbarItem: ToolbarContent {
    let title: String
    let summary: String
    var favorite = false

    var body: some ToolbarContent {
        if #available(macOS 26.0, *) {
            ToolbarItem(placement: .navigation) { label }.sharedBackgroundVisibility(.hidden)
        } else {
            ToolbarItem(placement: .navigation) { label }
        }
    }

    private var label: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                if favorite { Image(systemName: "star.fill").font(.system(size: Theme.Icon.regular)).foregroundStyle(Color.accentColor.opacity(0.85)).accessibilityHidden(true) }
                Text(title).font(Theme.title).lineLimit(1)
            }
            // A page without a line (Settings) has its title alone.
            if !summary.isEmpty {
                Text(summary).font(Theme.caption).foregroundStyle(.secondary).monospacedDigit().lineLimit(1)
            }
        }
        .fixedSize()
        .accessibilityElement(children: .contain)
    }
}
