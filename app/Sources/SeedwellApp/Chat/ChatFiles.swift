import AppKit
import SwiftUI

/// Files in chat (SPEC 7G.7 Files): drawing only. Each card's state, words and buttons are the core's
/// (`crates/ffi/src/chat_files.rs`); this draws them and calls back. Nothing downloads or opens by itself.
enum ChatFileLayout {
    /// The SF Symbol for a file's icon.
    static func symbol(_ icon: ChatFileIcon) -> String {
        switch icon {
        case .document: return "doc.richtext"
        case .text: return "doc.text"
        case .pdf: return "doc.text.image"
        case .image: return "photo"
        case .audio: return "waveform"
        case .video: return "film"
        case .archive: return "doc.zipper"
        case .code: return "chevron.left.forwardslash.chevron.right"
        case .app: return "app.badge"
        case .diskImage: return "externaldrive"
        case .spreadsheet: return "tablecells"
        case .presentation: return "rectangle.on.rectangle"
        case .other: return "doc"
        }
    }

    /// The widest a card is drawn, in points.
    static let width: CGFloat = 420
}

/// A message's files, one card under the other.
struct ChatFilesView: View {
    let core: Core
    let place: String
    let files: [ChatFileCard]

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s - 2) {
            // By place: the same file twice in one message is two cards (one identity each).
            ForEach(Array(files.enumerated()), id: \.offset) { ChatFileCardView(core: core, place: place, card: $1) }
        }
        .padding(.top, Theme.Space.hair)
    }
}

/// One file: its icon, name, size and state, a progress bar while it downloads, and a clean download link that
/// becomes a local link to the downloaded file once complete.
struct ChatFileCardView: View {
    let core: Core
    let place: String
    let card: ChatFileCard
    @State private var hovered = false

    private var primaryAction: ChatFileActionKind? {
        switch card.state {
        case .available: return .download
        case .downloaded: return .open
        case .shared: return card.path != nil ? .showInFolder : nil
        case .failed: return .retry
        case .downloading, .paused, .gone, .unshared: return nil
        }
    }

    var body: some View {
        HStack(spacing: Theme.Space.m - 2) {
            badge
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(card.name)
                        .font(Theme.body.weight(.medium))
                        .foregroundStyle(titleColor)
                        .underline(hovered && primaryAction != nil)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if card.state == .downloaded {
                        Image(systemName: "arrow.up.forward")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(hovered ? Color.accentColor : Color.secondary.opacity(0.75))
                    }
                }
                Text(card.status)
                    .font(Theme.caption)
                    .foregroundStyle(card.state == .failed || card.state == .gone ? .red : .secondary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                if let p = card.progress {
                    ProgressView(value: p)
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
        .onTapGesture {
            if let action = primaryAction { run(action) }
        }
        .onHover { isOver in
            withAnimation(.easeOut(duration: 0.12)) { hovered = isOver }
            if primaryAction != nil {
                if isOver { NSCursor.pointingHand.push() } else { NSCursor.pop() }
            }
        }
        .help(card.status)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(card.name), \(card.status)")
    }

    private var titleColor: Color {
        switch card.state {
        case .available, .downloaded:
            return hovered ? .accentColor : .primary
        case .gone, .unshared:
            return .secondary
        default:
            return .primary
        }
    }

    private var cardFill: Color {
        switch card.state {
        case .available:
            return hovered ? Color.accentColor.opacity(0.09) : Color.primary.opacity(0.038)
        case .downloaded:
            return hovered ? Color.green.opacity(0.085) : Color.green.opacity(0.045)
        case .failed, .gone:
            return Color.red.opacity(0.045)
        default:
            return Color.primary.opacity(0.035)
        }
    }

    private var cardStroke: Color {
        switch card.state {
        case .available:
            return Color.accentColor.opacity(hovered ? 0.42 : 0.22)
        case .downloaded:
            return Color.green.opacity(hovered ? 0.45 : 0.26)
        case .failed, .gone:
            return Color.red.opacity(0.26)
        default:
            return Color.primary.opacity(0.09)
        }
    }

    private var badge: some View {
        let iconTint: Color = switch card.state {
        case .available, .downloading: .accentColor
        case .downloaded: .green
        case .failed, .gone: .red
        case .paused, .shared, .unshared: .secondary
        }
        let bgTint: Color = switch card.state {
        case .available, .downloading: Color.accentColor.opacity(0.12)
        case .downloaded: Color.green.opacity(0.13)
        case .failed, .gone: Color.red.opacity(0.12)
        case .paused, .shared, .unshared: Color.primary.opacity(0.06)
        }
        return ZStack(alignment: .bottomTrailing) {
            Image(systemName: ChatFileLayout.symbol(card.icon))
                .font(.system(size: Theme.Icon.large))
                .foregroundStyle(iconTint)
                .frame(width: 36, height: 36)
                .background(RoundedRectangle(cornerRadius: Theme.Radius.small + 2, style: .continuous).fill(bgTint))
            if card.state == .available {
                Image(systemName: "arrow.down.circle.fill")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Color.accentColor)
                    .background(Circle().fill(Color(nsColor: .windowBackgroundColor)).padding(-1))
                    .offset(x: 3, y: 3)
            } else if card.state == .downloaded {
                Image(systemName: "checkmark.circle.fill")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Color.green)
                    .background(Circle().fill(Color(nsColor: .windowBackgroundColor)).padding(-1))
                    .offset(x: 3, y: 3)
            }
        }
    }

    @ViewBuilder private var trailing: some View {
        switch card.state {
        case .available:
            HStack(spacing: 4) {
                if let dl = card.actions.first(where: { $0.kind == .download }) {
                    Button { run(.download) } label: {
                        Label(dl.label, systemImage: "arrow.down")
                            .font(Theme.caption.weight(.semibold))
                            .padding(.horizontal, 10)
                            .padding(.vertical, 5)
                            .foregroundStyle(.white)
                            .background(Capsule().fill(Color.accentColor))
                    }
                    .buttonStyle(.plain)
                    .help(dl.label)
                }
                if let saveAs = card.actions.first(where: { $0.kind == .saveAs }) {
                    Button { run(.saveAs) } label: {
                        Image(systemName: "folder.badge.plus")
                            .font(.system(size: Theme.Icon.regular))
                            .foregroundStyle(.secondary)
                            .frame(width: 26, height: 26)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(saveAs.label)
                    .accessibilityLabel(saveAs.label)
                }
            }

        case .downloaded:
            if let show = card.actions.first(where: { $0.kind == .showInFolder }) {
                Button { run(.showInFolder) } label: {
                    Image(systemName: "folder")
                        .font(.system(size: Theme.Icon.regular))
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(show.label)
                .accessibilityLabel(show.label)
            }

        case .shared:
            HStack(spacing: 2) {
                if let show = card.actions.first(where: { $0.kind == .showInFolder }) {
                    Button { run(.showInFolder) } label: {
                        Image(systemName: "folder")
                            .font(.system(size: Theme.Icon.regular))
                            .foregroundStyle(.secondary)
                            .frame(width: 26, height: 26)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(show.label)
                    .accessibilityLabel(show.label)
                }
                if let stop = card.actions.first(where: { $0.kind == .stopSharing }) {
                    Button { run(.stopSharing) } label: {
                        Image(systemName: "xmark.circle")
                            .font(.system(size: Theme.Icon.regular))
                            .foregroundStyle(.secondary)
                            .frame(width: 26, height: 26)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(stop.label)
                    .accessibilityLabel(stop.label)
                }
            }

        case .downloading, .paused:
            if let cancel = card.actions.first(where: { $0.kind == .cancel }) {
                Button { run(.cancel) } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: Theme.Icon.regular + 1))
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(cancel.label)
                .accessibilityLabel(cancel.label)
            }

        case .failed:
            HStack(spacing: 4) {
                if let retry = card.actions.first(where: { $0.kind == .retry }) {
                    Button { run(.retry) } label: {
                        Text(retry.label)
                            .font(Theme.caption.weight(.semibold))
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .foregroundStyle(.white)
                            .background(Capsule().fill(Color.accentColor))
                    }
                    .buttonStyle(.plain)
                }
                if let cancel = card.actions.first(where: { $0.kind == .cancel }) {
                    Button { run(.cancel) } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.system(size: Theme.Icon.regular + 1))
                            .foregroundStyle(.secondary)
                            .frame(width: 26, height: 26)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(cancel.label)
                    .accessibilityLabel(cancel.label)
                }
            }

        case .gone, .unshared:
            EmptyView()
        }
    }

    private func run(_ kind: ChatFileActionKind) {
        let (core, place, hash) = (core, place, card.hash)
        // The core's calls run off the main thread; a failure is told in an alert.
        func failed(_ error: Error) {
            let a = NSAlert()
            a.messageText = SyncText.message(error)
            a.runModal()
        }
        switch kind {
        case .saveAs:
            let panel = NSSavePanel()
            panel.nameFieldStringValue = core.chatFileSaveName(place: place, hash: hash)
            panel.canCreateDirectories = true
            guard panel.runModal() == .OK, let url = panel.url else { return }
            Task { if case .failure(let e) = await catching({ try await core.chatFileDownload(place: place, hash: hash, to: url.path) }) { failed(e) } }
        case .showInFolder:
            if let path = card.path { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)]) }
        case .open:
            Task {
                switch await catching({ try await core.chatFileOpen(place: place, hash: hash) }) {
                case .failure(let e): failed(e)
                case .success(let open):
                    if let ask = open.confirm, !ChatFileCardView.confirm(ask) { return }
                    NSWorkspace.shared.open(URL(fileURLWithPath: open.path))
                }
            }
        case .download, .retry, .cancel, .stopSharing:
            Task { if case .failure(let e) = await catching({ try await ChatFileCardView.press(kind, core: core, place: place, hash: hash) }) { failed(e) } }
        }
    }

    /// The buttons that call the core and nothing else (also the QA command `chatfile`): the card as it stands after.
    nonisolated static func press(_ kind: ChatFileActionKind, core: Core, place: String, hash: String) async throws -> ChatFileCard? {
        switch kind {
        case .download, .retry: return try await core.chatFileDownload(place: place, hash: hash, to: nil)
        case .cancel: return try await core.chatFileCancel(place: place, hash: hash)
        case .stopSharing: return try await core.chatFileStopSharing(place: place, hash: hash)
        case .saveAs, .showInFolder, .open: return nil
        }
    }

    /// Asks the core's question before opening an app or a script: true to open it.
    static func confirm(_ ask: ChatFileConfirm) -> Bool {
        alert(ask).runModal() == .alertSecondButtonReturn
    }

    /// The question as an alert (Cancel first, the default; Open second).
    static func alert(_ ask: ChatFileConfirm) -> NSAlert {
        let a = NSAlert()
        a.alertStyle = .warning
        a.messageText = ask.title
        a.informativeText = ask.message
        a.addButton(withTitle: ask.cancel)
        a.addButton(withTitle: ask.open)
        return a
    }
}

/// Sends whose files are being read, or that failed: a line each above the composer.
struct ChatPendingSendsView: View {
    let core: Core
    let place: String
    let pending: [ChatPendingSend]
    let changed: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            ForEach(pending, id: \.id) { p in
                HStack(spacing: Theme.Space.s) {
                    if p.failed {
                        Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(p.title).font(Theme.caption.weight(.medium))
                            Text(p.problem).font(Theme.caption).foregroundStyle(.secondary).lineLimit(4).fixedSize(horizontal: false, vertical: true)
                        }
                        Spacer()
                        Button(p.dismiss) { core.chatDismissPending(place: place, id: p.id); changed() }.controlSize(.small)
                    } else {
                        ProgressView(value: p.progress).controlSize(.small).frame(width: 80)
                        Text(p.title).font(Theme.caption).foregroundStyle(.secondary).lineLimit(1)
                        Spacer()
                    }
                }
            }
        }
    }
}
