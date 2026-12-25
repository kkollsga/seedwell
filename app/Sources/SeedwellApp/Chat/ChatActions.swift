import AppKit
import SwiftUI

/// Every channel command (SPEC 7G.7), in one place: the Chats page, the New Channel window and notifications go through
/// here. Sharing, members and roles are folder sync's (`SyncActions`): a channel is shared like a folder.
@MainActor final class ChatActions {
    let core: Core
    let sync: SyncActions
    /// Wired by the app delegate: show a conversation's page (a channel's General or topic, or a private one), and
    /// what is on screen (no banner for a conversation the user is looking at).
    var show: (_ place: LibraryModel.Section) -> Void = { _ in }
    var noticeView: () -> NoticeView = { NoticeView(inFront: false, windowPlace: nil) }
    /// A private conversation was started with a device (its name, for the page before the first message).
    var noteDirectName: (_ device: String, _ name: String) -> Void = { _, _ in }
    private var windows = ChatWindows()
    private var timer: Timer?

    init(core: Core, sync: SyncActions) {
        self.core = core
        self.sync = sync
    }

    /// Runs one of the core's calls (an `async` one: off the main thread) for its result.
    nonisolated func run<T: Sendable>(_ work: @escaping @Sendable () async throws -> T) async -> Result<T, Error> {
        await catching(work)
    }

    func showNew(prefill: String? = nil) { windows.showNew(prefill: prefill, actions: self) }

    func share(_ id: String) { sync.showShare(id) }

    func showChannel(_ id: String) { show(.chat(channelId: id, topicId: nil)) }

    /// Opens the private conversation with a device (from the members of a channel).
    func showDirect(_ device: String, name: String) {
        show(.direct(deviceId: device))
        noteDirectName(device, name)
    }

    /// Sends `body` to a channel's General or topic, or privately to a device (a reply to `replyTo`); errors in an
    /// alert. `done` gets whether it was sent.
    func send(to place: LibraryModel.Section, _ body: String, replyTo: String?, done: @escaping (Bool) -> Void) {
        guard let text = chatComposerBody(draft: body) else { return done(false) }
        Task {
            let core = self.core
            let r: Result<SyncMessage, Error> = switch place {
            case .chat(let id, let topic): await run { try await core.chatSend(id: id, topic: topic, body: text, replyTo: replyTo) }
            case .direct(let device): await run { try await core.chatSendDirect(deviceId: device, body: text, replyTo: replyTo) }
            default: .failure(CoreError.Failed(message: "Not a conversation."))
            }
            if case .failure(let e) = r { sync.alert("Couldn't send the message", SyncText.message(e)) }
            done((try? r.get()) != nil)
        }
    }

    /// Wired by the app delegate: the window reads the library again (a channel's setting changed).
    var changed: () -> Void = {}

    func setMuted(_ c: SyncChannel, _ muted: Bool) {
        let (core, id) = (core, c.id)
        CoreCalls.inOrder({ await core.chatSetMuted(id: id, muted: muted) }) { [weak self] (_: Void) in self?.changed() }
    }

    /// The channel's "On all my devices" (the core's line; hidden while this Mac is not paired).
    func followLine(_ c: SyncChannel) -> FollowLine { core.syncFollowLine(id: c.id) }

    /// Puts the channel on all the user's devices, or stops that (nothing is deleted anywhere).
    func setFollow(_ c: SyncChannel, _ on: Bool) {
        let (core, id) = (core, c.id)
        Task {
            if case .failure(let error) = await catching({ try await core.syncSetFollow(id: id, on: on) }) {
                let a = NSAlert()
                a.messageText = SyncText.message(error)
                a.runModal()
            }
        }
    }

    /// The channel's Agents: Yes/No, for every member device (owners and admins).
    func setAgents(_ c: SyncChannel, _ open: Bool) {
        let (core, id, title) = (core, c.id, chatAgentsMenu(channel: c).failureTitle)
        CoreCalls.inOrder({ await catching { try await core.chatSetAgents(id: id, open: open) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(title, SyncText.message(error)) }
            self?.changed()
        }
    }

    /// What agents on this Mac may do with private messages (one setting for all of them).
    var directAgents: SyncAgentAccess { core.chatDirectAgents() }

    func setDirectAgents(_ access: SyncAgentAccess) { core.chatSetDirectAgents(access: access) }

    func setDirectOffline(_ on: Bool) {
        let core = core
        CoreCalls.inOrder({ await catching { try await core.chatSetDirectOffline(on: on) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert("Couldn't update offline delivery", SyncText.message(error)) }
            self?.changed()
        }
    }

    /// Opens a modal window to start a private encrypted sub-chat inside `c`, picking members directly from `c`.
    func newPrivateChat(_ c: SyncChannel) {
        let win = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 380),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        win.title = chatNewSubchatTexts(parentName: c.name).title
        let view = ChatNewSubchatSheet(
            core: core,
            parent: c,
            onCreated: { [weak self, weak win] sub in
                win?.close()
                self?.changed()
                self?.show(.chat(channelId: sub.id, topicId: nil))
            },
            onCancel: { [weak win] in win?.close() }
        )
        win.contentViewController = NSHostingController(rootView: view)
        win.center()
        win.isReleasedWhenClosed = false
        NSApp.activate()
        win.makeKeyAndOrderFront(nil)
    }

    /// Opens a modal window to add parent-channel members to an existing private encrypted sub-chat `c`.
    func addSubchatMembers(_ c: SyncChannel) {
        guard let parentId = c.parentChannelId else { return }
        let parentName = core.chatChannels().first { $0.id == parentId }?.name ?? "Channel"
        let win = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 340),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        win.title = chatAddSubchatMemberTexts(chatName: c.name, parentName: parentName).title
        let view = ChatAddSubchatMemberSheet(
            core: core,
            sub: c,
            parentId: parentId,
            parentName: parentName,
            onAdded: { [weak self, weak win] in
                win?.close()
                self?.changed()
            },
            onCancel: { [weak win] in win?.close() }
        )
        win.contentViewController = NSHostingController(rootView: view)
        win.center()
        win.isReleasedWhenClosed = false
        NSApp.activate()
        win.makeKeyAndOrderFront(nil)
    }

    /// Draws one of the core's chat dialogs as an alert: its title, message and field, the action and Cancel at the
    /// bottom right. What the action runs with (`chatDialogCheck` of the field), or nil when it was cancelled.
    private func ask(_ d: ChatDialog) -> ChatDialogInput? {
        let a = NSAlert()
        a.messageText = d.title
        a.informativeText = d.message
        var field: NSTextField?
        if let f = d.field {
            let t = NSTextField(string: f.text)
            if !f.placeholder.isEmpty { t.placeholderString = f.placeholder }
            t.frame = NSRect(x: 0, y: 0, width: 320, height: 24)
            a.accessoryView = t
            a.window.initialFirstResponder = t
            field = t
        }
        a.addButton(withTitle: d.confirmTitle).hasDestructiveAction = d.destructive
        a.addButton(withTitle: d.cancelTitle)
        NSApp.activate()
        guard a.runModal() == .alertFirstButtonReturn else { return nil }
        return chatDialogCheck(dialog: d, input: field?.stringValue ?? "")
    }

    /// Runs a command of a conversation's page (the core's `ChatPageCommand`) on the page `model` shows; `dialog` is the
    /// one its item asks first. Reply is the composer's own.
    func run(_ command: ChatPageCommand, dialog: ChatDialog?, model: LibraryModel) {
        let place = model.section
        let channel = model.chat
        /// A device's name for the failure texts of the members' commands.
        func deviceName(_ id: String) -> String {
            model.chatMembers.first { $0.deviceId == id }?.name ?? channel?.gone.first { $0.deviceId == id }?.name ?? ""
        }
        switch command {
        case .showMembers: model.loadChatMembers()
        case .share: if let c = channel { share(c.id) }
        case .setMuted(let muted): if let c = channel { setMuted(c, muted) }
        case .setAgents(let open): if let c = channel { setAgents(c, open) }
        case .setFollow(let on): if let c = channel { setFollow(c, on) }
        case .wakeCommand: if let c = channel { askWakeCommand(c, dialog) }
        case .newTopic: if let c = channel { newTopic(c, dialog) }
        case .newPrivateChat: if let c = channel { newPrivateChat(c) }
        case .addSubchatMember: if let c = channel { addSubchatMembers(c) }
        case .rename: if let c = channel { rename(c, dialog) }
        case .leave: if let c = channel { leave(c, dialog) }
        case .setDirectAgents(let access): setDirectAgents(access)
        case .setDirectOffline(let on): setDirectOffline(on)
        case .deleteConversation: if case .direct(let device) = place { deleteDirect(device, name: model.view.title, dialog) }
        case .setRole(let device, let role):
            if let c = channel { sync.setRole(c.id, device: device, deviceName: deviceName(device), role) { [model] in model.loadChatMembers() } }
        case .removeDevice(let device):
            if let c = channel {
                sync.removeDevice(c.id, name: c.name, device: device, deviceName: deviceName(device)) { [model] in model.loadChatMembers() }
            }
        case .messagePrivately(let device, let name): showDirect(device, name: name)
        case .reply: break
        case .setTags(let id, let tags):
            send(to: place, chatTagNote(messageId: id, tags: tags), replyTo: nil) { [model] sent in if sent { model.loadChatMessages() } }
        case .moveToGroup(let group): if let c = channel { moveToGroup(c, group) }
        case .newGroup: if let c = channel { newGroup(with: c, dialog) }
        }
        model.refresh()
    }

    // MARK: Groups of channels (SPEC 7G.7 Groups: this Mac's sidebar only)

    /// Runs a group change in order, then tells a failure under the core's title and reads the sidebar again.
    private func groupCall(moving: Bool, _ work: @escaping @Sendable () async throws -> Void) {
        let title = chatGroupFailureTitle(movingChannel: moving)
        CoreCalls.inOrder({ await catching(work) }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(title, SyncText.message(error)) }
            self?.changed()
        }
    }

    /// Lists the channel under a group of the sidebar (nil: under none).
    func moveToGroup(_ c: SyncChannel, _ group: String?) {
        let (core, id) = (core, c.id)
        groupCall(moving: true) { try await core.chatSetGroup(channelId: id, groupId: group) }
    }

    /// Asks for a new group's name and makes it (its icon from its name), with the channel in it when given.
    func newGroup(with c: SyncChannel?, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatNewGroupDialog()
        guard case .ready(let name?) = ask(d) else { return }
        let (core, id) = (core, c?.id)
        CoreCalls.inOrder({ await catching { try await core.chatGroupNew(name: name, icon: nil, channelId: id) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(d.failureTitle, SyncText.message(error)) }
            self?.changed()
        }
    }

    /// Asks for the group's new name.
    func renameGroup(_ g: SyncChatGroup) {
        let d = chatRenameGroupDialog(group: g)
        guard case .ready(let name?) = ask(d) else { return }
        let (core, id) = (core, g.id)
        CoreCalls.inOrder({ await catching { try await core.chatGroupRename(id: id, name: name) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(d.failureTitle, SyncText.message(error)) }
            self?.changed()
        }
    }

    func setGroupIcon(_ g: SyncChatGroup, _ icon: ChatGroupIcon) {
        let (core, id) = (core, g.id)
        groupCall(moving: false) { try await core.chatGroupSetIcon(id: id, icon: icon) }
    }

    func moveGroup(_ g: SyncChatGroup, up: Bool) {
        let (core, id) = (core, g.id)
        groupCall(moving: false) { try await core.chatGroupMove(id: id, up: up) }
    }

    /// Deletes the group at once: its channels go back to the plain list, nothing is lost.
    func deleteGroup(_ g: SyncChatGroup) {
        let (core, id) = (core, g.id)
        groupCall(moving: false) { try await core.chatGroupDelete(id: id) }
    }

    /// Asks for a topic's title and starts it in the channel; its page opens.
    func newTopic(_ c: SyncChannel, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatNewTopicDialog(channel: c)
        guard case .ready(let title?) = ask(d) else { return }
        let (core, id) = (core, c.id)
        Task {
            switch await catching({ try await core.chatNewTopic(channelId: id, title: title) }) {
            case .success(let t): show(.chat(channelId: id, topicId: t.id))
            case .failure(let error): sync.alert(d.failureTitle, SyncText.message(error))
            }
        }
    }

    /// Asks for the channel's new name (on this Mac only: each device names its channels, as folders).
    func rename(_ c: SyncChannel, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatRenameDialog(channel: c)
        guard case .ready(let name?) = ask(d) else { return }
        let (core, id) = (core, c.id)
        CoreCalls.inOrder({ await catching { try await core.chatRename(id: id, name: name) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(d.failureTitle, SyncText.message(error)) }
            self?.changed()
        }
    }

    /// Asks for the command that wakes an agent when a message arrives (empty: none). It gets the message as JSON on
    /// its standard input, never as arguments.
    func askWakeCommand(_ c: SyncChannel, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatWakeCommandDialog(channel: c)
        guard case .ready(let cmd) = ask(d) else { return }
        let (core, id) = (core, c.id)
        CoreCalls.inOrder({ await catching { try await core.chatSetWakeCommand(id: id, command: cmd) } }) { [weak self] r in
            if case .failure(let error) = r { self?.sync.alert(d.failureTitle, SyncText.message(error)) }
        }
    }

    /// Deletes the private conversation with a device on this Mac (asks first), and goes to Folder Sync. The other
    /// device keeps its copy.
    func deleteDirect(_ device: String, name: String, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatDeleteConversationDialog(name: name)
        guard case .ready = ask(d) else { return }
        let core = core
        Task {
            switch await catching({ try await core.chatDeleteDirect(deviceId: device) }) {
            case .success: show(.folderSync)
            case .failure(let error): sync.alert(d.failureTitle, SyncText.message(error))
            }
        }
    }

    /// Agents: Yes/No… of the sidebar's menu: asks, then switches the channel the other way (owners and admins).
    func askAgents(_ c: SyncChannel) {
        guard case .ready = ask(chatAgentsDialog(channel: c)) else { return }
        setAgents(c, !c.agents)
    }

    /// Leaves the channel on this Mac (asks first). The others keep it.
    func leave(_ c: SyncChannel, _ dialog: ChatDialog? = nil) {
        let d = dialog ?? chatLeaveDialog(channel: c)
        guard case .ready = ask(d) else { return }
        let (core, id) = (core, c.id)
        Task {
            if case .failure(let error) = await catching({ try await core.chatLeave(id: id) }) { sync.alert(d.failureTitle, SyncText.message(error)) }
        }
    }

    // MARK: Notifications

    /// Asks the core for the banners of new messages as often as it says, the window open or not, and posts them.
    func start(_ notices: Notices) {
        tick(notices)
        let every = Double(notices.model().chatPollMs) / 1000
        timer = Timer.scheduledTimer(withTimeInterval: every, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.tick(notices) }
        }
    }

    private func tick(_ notices: Notices) {
        for n in notices.chat(view: noticeView()) { Notifier.post(n) }
    }
}

/// The New Channel window: make a channel, or join one with a link. The core keeps the form's rules and words
/// (`ChatNewForm`, `chatNewWindow`); this only holds it and runs Start off the main thread.
@MainActor @Observable final class ChatNewModel {
    @ObservationIgnored let core: Core
    private(set) var form: ChatNewForm
    var error: String?
    var busy = false

    init(core: Core, prefill: String?) {
        self.core = core
        form = core.chatNewForm(prefill: prefill)
    }

    /// The window as the core draws it from the form.
    var window: ChatNewWindowModel { chatNewWindow(form: form) }

    var mode: ChatNewMode {
        get { form.mode }
        set { form.mode = newValue; error = nil }
    }
    var name: String {
        get { form.name }
        set { form.name = newValue }
    }
    var agents: Bool {
        get { form.agents }
        set { form.agents = newValue }
    }
    var allDevices: Bool {
        get { form.allDevices }
        set { form.allDevices = newValue }
    }

    func setLink(_ text: String) {
        form = core.chatNewSetLink(form: form, text: text)
        error = nil
    }

    func start(done: @escaping (SyncChannel, ChatNewMode) -> Void) {
        guard window.canStart, !busy else { return }
        busy = true
        error = nil
        let (core, form) = (core, form)
        Task {
            let r: Result<SyncChannel, Error> = await catching { try await core.chatNewStart(form: form) }
            busy = false
            switch r {
            case .success(let c): done(c, form.mode)
            case .failure(let e): error = SyncText.message(e)
            }
        }
    }
}

struct ChatNewView: View {
    @Bindable var model: ChatNewModel
    var cancel: () -> Void = {}
    var done: (SyncChannel, ChatNewMode) -> Void = { _, _ in }

    var body: some View {
        let w = model.window
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                ModalCaption(text: w.caption)
                Text(w.title).font(Theme.title)
            }
            Picker("", selection: $model.mode) {
                ForEach(w.modes, id: \.mode) { Text($0.title).tag($0.mode) }
            }
            .pickerStyle(.segmented).labelsHidden().padding(.top, 16)
            Group {
                switch model.mode {
                case .new:
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 10) {
                            Text(w.nameLabel).frame(width: 60, alignment: .leading)
                            TextField(w.namePlaceholder, text: $model.name).textFieldStyle(.roundedBorder)
                                .accessibilityIdentifier("chat-new-name")
                        }
                        Text(w.nameNote)
                            .font(Theme.secondary).foregroundStyle(.secondary).padding(.leading, 70)
                            .fixedSize(horizontal: false, vertical: true)
                        HStack(spacing: 10) {
                            Text(w.agentsLabel).frame(width: 60, alignment: .leading)
                            Picker("", selection: $model.agents) {
                                ForEach(w.agentsChoices, id: \.open) { Text($0.title).tag($0.open) }
                            }
                            .pickerStyle(.segmented).labelsHidden().fixedSize()
                            .accessibilityIdentifier("chat-new-agents")
                        }
                        .padding(.top, 6)
                        Text(w.agentsNote)
                            .font(Theme.secondary).foregroundStyle(.secondary).padding(.leading, 70)
                            .fixedSize(horizontal: false, vertical: true)
                        if let follow = w.follow {
                            FollowToggle(line: follow, isOn: $model.allDevices).padding(.top, 6).padding(.leading, 70)
                        }
                    }
                case .join:
                    HStack(alignment: .firstTextBaseline, spacing: 10) {
                        Text(w.linkLabel).frame(width: 60, alignment: .leading)
                        VStack(alignment: .leading, spacing: 5) {
                            TextField(w.linkPlaceholder, text: Binding(get: { model.form.link }, set: { model.setLink($0) }))
                                .textFieldStyle(.roundedBorder)
                                .accessibilityIdentifier("chat-join-link")
                            if !w.linkLine.isEmpty {
                                Label(w.linkLine, systemImage: w.linkOk ? "checkmark.circle.fill" : "xmark.circle")
                                    .font(Theme.secondary).foregroundStyle(w.linkOk ? Color.secondary : Color.orange)
                            }
                        }
                    }
                }
            }
            .padding(.top, 18)
            .font(Theme.body)
            if let e = model.error { ModalError(text: e).padding(.top, 14) }
            ModalButtons(primary: w.confirmTitle, enabled: w.canStart, busy: model.busy,
                         primaryHelp: w.confirmHelp,
                         cancel: cancel, confirm: { model.start(done: done) })
                .padding(.top, 22)
        }
        .padding(22)
        .frame(width: 440)
        .background(.background)
    }
}

/// The New Channel window (one at a time).
@MainActor final class ChatWindows: NSObject, NSWindowDelegate {
    private var window: NSWindow?

    func showNew(prefill: String?, actions: ChatActions) {
        if let w = window { NSApp.activate(); w.makeKeyAndOrderFront(nil); return }
        let pasted = NSPasteboard.general.string(forType: .string).flatMap { chatLooksLikeLink(text: $0) ? $0 : nil }
        let model = ChatNewModel(core: actions.core, prefill: prefill ?? pasted)
        let view = ChatNewView(model: model, cancel: { [weak self] in self?.close() }, done: { [weak self] c, mode in
            self?.close()
            actions.showChannel(c.id)
            // A new channel: the next step is sharing it.
            if mode == .new { actions.share(c.id) }
        })
        let host = NSHostingController(rootView: view)
        host.sizingOptions = .preferredContentSize
        let w = NSWindow(contentViewController: host)
        w.styleMask = [.titled, .closable, .fullSizeContentView]
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        w.isReleasedWhenClosed = false
        w.delegate = self
        w.identifier = NSUserInterfaceItemIdentifier("chat-new")
        w.center()
        window = w
        NSApp.activate()
        w.makeKeyAndOrderFront(nil)
    }

    func close() {
        guard let w = window else { return }
        window = nil
        w.delegate = nil
        w.contentViewController = nil
        w.close()
    }

    func windowWillClose(_ notification: Notification) {
        guard let w = notification.object as? NSWindow, w === window else { return }
        window = nil
        w.delegate = nil
        DispatchQueue.main.async { w.contentViewController = nil }
    }
}
