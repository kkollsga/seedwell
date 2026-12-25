import AppKit
import SwiftUI

/// Inline synced-folder cards (`seedwell://sync/…`) inside a chat message.
/// Clicking Join opens the host's explicit Add Folder confirmation sheet — never auto-joining from a chat post.
struct ChatSyncFolderCardsView: View {
    let cards: [ChatSyncFolderCard]
    let onJoin: (String) -> Void
    let onOpenSyncPage: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s - 2) {
            ForEach(cards, id: \.link) { card in
                ChatSyncFolderCardView(card: card, onJoin: onJoin, onOpenSyncPage: onOpenSyncPage)
            }
        }
        .padding(.top, Theme.Space.hair)
    }
}

/// One inline synced-folder invitation card: drawing and OS services only (every label, action and state comes from Rust).
struct ChatSyncFolderCardView: View {
    let card: ChatSyncFolderCard
    let onJoin: (String) -> Void
    let onOpenSyncPage: () -> Void
    @State private var hovered = false

    private var primaryClickable: Bool { card.primaryAction != .none }

    var body: some View {
        HStack(spacing: Theme.Space.m - 2) {
            badge
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(card.folderName)
                        .font(Theme.body.weight(.medium))
                        .foregroundStyle(titleColor)
                        .underline(hovered && primaryClickable)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if card.state == .synced {
                        Image(systemName: "arrow.up.forward")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(hovered ? Color.accentColor : Color.secondary.opacity(0.75))
                    }
                }
                Text(card.statusText)
                    .font(Theme.caption)
                    .foregroundStyle(card.tone == .danger ? Color.red : Color.secondary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                if card.showProgress {
                    ProgressView(value: card.progress)
                        .controlSize(.small)
                        .padding(.top, 3)
                }
            }
            Spacer(minLength: 6)
            trailing
        }
        .padding(.horizontal, Theme.Space.m - 2)
        .padding(.vertical, Theme.Space.s + 1)
        .frame(maxWidth: ChatFileLayout.width, alignment: .leading)
        .background(cardFill, in: RoundedRectangle(cornerRadius: Theme.Radius.medium + 3, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Theme.Radius.medium + 3, style: .continuous)
                .strokeBorder(cardStroke, lineWidth: 1)
        )
        .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.medium + 3, style: .continuous))
        .onTapGesture { if primaryClickable { triggerPrimary() } }
        .onHover { isOver in
            withAnimation(.easeOut(duration: 0.12)) { hovered = isOver }
            if primaryClickable {
                if isOver { NSCursor.pointingHand.push() } else { NSCursor.pop() }
            }
        }
        .help(card.helpText)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(card.accessibilityLabel)
    }

    private var titleColor: Color {
        if primaryClickable && hovered { return .accentColor }
        return card.state == .expired ? .secondary : .primary
    }

    private var cardFill: Color {
        switch card.tone {
        case .accent:
            return hovered && primaryClickable ? Color.accentColor.opacity(0.09) : Color.primary.opacity(0.038)
        case .success:
            return hovered && primaryClickable ? Color.green.opacity(0.085) : Color.green.opacity(0.045)
        case .danger:
            return Color.red.opacity(0.045)
        case .neutral:
            return Color.primary.opacity(0.035)
        }
    }

    private var cardStroke: Color {
        switch card.tone {
        case .accent:
            return Color.accentColor.opacity(hovered && primaryClickable ? 0.42 : 0.22)
        case .success:
            return Color.green.opacity(hovered && primaryClickable ? 0.45 : 0.26)
        case .danger:
            return Color.red.opacity(0.28)
        case .neutral:
            return Color.primary.opacity(0.09)
        }
    }

    private var badge: some View {
        let iconTint: Color = switch card.tone {
        case .accent: .accentColor
        case .success: .green
        case .danger: .red
        case .neutral: .secondary
        }
        let bgTint: Color = switch card.tone {
        case .accent: Color.accentColor.opacity(0.12)
        case .success: Color.green.opacity(0.13)
        case .danger: Color.red.opacity(0.12)
        case .neutral: Color.primary.opacity(0.06)
        }
        return ZStack(alignment: .bottomTrailing) {
            Image(systemName: "folder.badge.person.crop")
                .font(.system(size: Theme.Icon.large))
                .foregroundStyle(iconTint)
                .frame(width: 36, height: 36)
                .background(RoundedRectangle(cornerRadius: Theme.Radius.small + 2, style: .continuous).fill(bgTint))
            if let dot = cornerSymbol {
                Image(systemName: dot.name)
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(dot.color)
                    .background(Circle().fill(Color(nsColor: .windowBackgroundColor)).padding(-1))
                    .offset(x: 3, y: 3)
            }
        }
    }

    private var cornerSymbol: (name: String, color: Color)? {
        switch card.state {
        case .available: ("arrow.down.circle.fill", .accentColor)
        case .synced: ("checkmark.circle.fill", .green)
        case .unavailable: ("exclamationmark.circle.fill", .red)
        case .joining, .syncing, .expired: nil
        }
    }

    @ViewBuilder private var trailing: some View {
        HStack(spacing: 4) {
            if !card.actionLabel.isEmpty, primaryClickable {
                Button(card.actionLabel) { triggerPrimary() }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
            if card.canReveal, let path = card.localPath {
                Button {
                    NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                } label: {
                    Image(systemName: "folder")
                        .font(.system(size: 11, weight: .medium))
                }
                .buttonStyle(.borderless)
                .help("Show in Finder")
                .accessibilityLabel("Show in Finder")
            }
        }
    }

    private func triggerPrimary() {
        switch card.primaryAction {
        case .none: break
        case .join: onJoin(card.link)
        case .openFolder:
            if let path = card.localPath {
                NSWorkspace.shared.open(URL(fileURLWithPath: path))
            }
        case .openSyncPage: onOpenSyncPage()
        }
    }
}

/// Sheet for picking one of this computer's shareable synced folders and inserting a `seedwell://sync/…` invitation link
/// into the chat composer (all copy and defaults come from Rust via `chatShareFolderTexts()`).
struct ChatShareFolderSheet: View {
    let core: Core
    let onInsert: (String) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var choices: [ChatShareFolderChoice] = []
    @State private var selectedId: String?
    @State private var role: SyncRole = .readWrite
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        let texts = chatShareFolderTexts()
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(texts.title).font(Theme.title)
            if choices.isEmpty {
                Text(texts.emptyMessage)
                    .font(Theme.secondary).foregroundStyle(.secondary)
            } else {
                List(choices, id: \.folderId, selection: $selectedId) { choice in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(choice.name).font(Theme.body.weight(.medium))
                        Text(choice.detail).font(Theme.caption).foregroundStyle(.secondary)
                    }
                    .tag(choice.folderId)
                }
                .frame(height: 180)
                Picker(texts.accessLabel, selection: $role) {
                    Text(texts.readWriteLabel).tag(SyncRole.readWrite)
                    Text(texts.readOnlyLabel).tag(SyncRole.readOnly)
                }
                .pickerStyle(.segmented)
            }
            if let error {
                Text(error).font(Theme.caption).foregroundStyle(.red)
            }
            HStack {
                Spacer()
                Button(texts.cancelButton) { dismiss() }.keyboardShortcut(.cancelAction)
                Button(texts.insertButton) { createLink(texts) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(selectedId == nil || busy)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 400)
        .onAppear {
            choices = chatShareFolderChoices(folders: core.syncSnapshot().folders)
            selectedId = choices.first?.folderId
            if let first = choices.first { role = first.defaultRole }
        }
    }

    private func createLink(_ texts: ChatShareFolderTexts) {
        guard let fid = selectedId, !busy else { return }
        busy = true
        error = nil
        let (core, role, maxUses, validDays) = (core, role, texts.defaultMaxUses, texts.defaultValidDays)
        Task {
            let r = await catching {
                try await core.syncCreateInvite(id: fid, role: role, maxUses: maxUses, validDays: validDays, channelId: nil)
            }
            busy = false
            switch r {
            case .success(let invite):
                onInsert(invite.link)
                dismiss()
            case .failure(let e):
                error = SyncText.message(e)
            }
        }
    }
}

/// Sheet for creating a creator-owned private encrypted sub-chat inside a parent channel, picking members directly
/// from the parent channel's member list.
struct ChatNewSubchatSheet: View {
    let core: Core
    let parent: SyncChannel
    let onCreated: (SyncChannel) -> Void
    let onCancel: () -> Void
    @State private var name = ""
    @State private var members: [SyncMember] = []
    @State private var selected: Set<String> = []
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        let texts = chatNewSubchatTexts(parentName: parent.name)
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: 2) {
                Text(texts.subtitle).font(Theme.caption).foregroundStyle(.secondary)
                Text(texts.title).font(Theme.title)
            }
            TextField(texts.namePlaceholder, text: $name)
                .textFieldStyle(.roundedBorder)
            Text(texts.membersLabel).font(Theme.secondary.weight(.semibold)).foregroundStyle(.secondary)
            if members.isEmpty {
                Text(texts.emptyMembers).font(Theme.caption).foregroundStyle(.secondary)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(members, id: \.deviceId) { m in
                            Toggle(isOn: Binding(
                                get: { selected.contains(m.deviceId) },
                                set: { on in if on { selected.insert(m.deviceId) } else { selected.remove(m.deviceId) } }
                            )) {
                                HStack(spacing: 6) {
                                    Circle().fill(m.online ? Color.green : Color.secondary.opacity(0.4)).frame(width: 7, height: 7)
                                    Text(m.user.isEmpty ? m.name : "\(m.user) (\(m.name))").font(Theme.body)
                                }
                            }
                            .toggleStyle(.checkbox)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 160)
            }
            if let error {
                Text(error).font(Theme.caption).foregroundStyle(.red)
            }
            HStack {
                Spacer()
                Button(texts.cancelButton) { onCancel() }.keyboardShortcut(.cancelAction)
                Button(texts.createButton) { create() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || busy)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 420)
        .onAppear {
            members = core.syncMembers(id: parent.id).filter { !$0.isMe }
        }
    }

    private func create() {
        let title = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty, !busy else { return }
        busy = true
        error = nil
        let (core, pid, ids) = (core, parent.id, Array(selected))
        Task {
            let r = await catching {
                try await core.chatNewSubchat(parentId: pid, title: title, memberDeviceIds: ids, agents: false)
            }
            busy = false
            switch r {
            case .success(let ch): onCreated(ch)
            case .failure(let e): error = SyncText.message(e)
            }
        }
    }
}

/// Sheet for adding parent-channel members to an existing private encrypted sub-chat.
struct ChatAddSubchatMemberSheet: View {
    let core: Core
    let sub: SyncChannel
    let parentId: String
    let parentName: String
    let onAdded: () -> Void
    let onCancel: () -> Void
    @State private var candidates: [SyncMember] = []
    @State private var selected: Set<String> = []
    @State private var busy = false
    @State private var error: String?

    var body: some View {
        let texts = chatAddSubchatMemberTexts(chatName: sub.name, parentName: parentName)
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: 2) {
                Text(texts.subtitle).font(Theme.caption).foregroundStyle(.secondary)
                Text(texts.title).font(Theme.title)
            }
            if candidates.isEmpty {
                Text(texts.emptyMembers).font(Theme.caption).foregroundStyle(.secondary)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(candidates, id: \.deviceId) { m in
                            Toggle(isOn: Binding(
                                get: { selected.contains(m.deviceId) },
                                set: { on in if on { selected.insert(m.deviceId) } else { selected.remove(m.deviceId) } }
                            )) {
                                HStack(spacing: 6) {
                                    Circle().fill(m.online ? Color.green : Color.secondary.opacity(0.4)).frame(width: 7, height: 7)
                                    Text(m.user.isEmpty ? m.name : "\(m.user) (\(m.name))").font(Theme.body)
                                }
                            }
                            .toggleStyle(.checkbox)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 180)
            }
            if let error {
                Text(error).font(Theme.caption).foregroundStyle(.red)
            }
            HStack {
                Spacer()
                Button(texts.cancelButton) { onCancel() }.keyboardShortcut(.cancelAction)
                Button(texts.addButton) { addSelected() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(selected.isEmpty || busy)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 400)
        .onAppear {
            let existing = Set(core.syncMembers(id: sub.id).map(\.deviceId))
            candidates = core.syncMembers(id: parentId).filter { !$0.isMe && !existing.contains($0.deviceId) }
        }
    }

    private func addSelected() {
        guard !selected.isEmpty, !busy else { return }
        busy = true
        error = nil
        let (core, subId, ids) = (core, sub.id, Array(selected))
        Task {
            for id in ids {
                if case .failure(let e) = await catching({ try await core.chatSubchatAddMember(subId: subId, memberDeviceId: id) }) {
                    busy = false
                    error = SyncText.message(e)
                    return
                }
            }
            busy = false
            onAdded()
        }
    }
}
