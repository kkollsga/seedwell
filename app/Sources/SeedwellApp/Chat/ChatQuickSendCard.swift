import AppKit
import SwiftUI

/// Inline Quick Send cards inside a chat message: each `seedwell://send/…` link renders as a single download link
/// that shows live progress while transferring and transforms into a local link to the downloaded file once complete.
struct ChatQuickSendCardsView: View {
    let core: Core
    let cards: [ChatQuickSendCard]
    let onReceive: (String) -> Void
    let onChanged: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s - 2) {
            ForEach(cards, id: \.id) { card in
                ChatQuickSendCardView(core: core, card: card, onReceive: onReceive, onChanged: onChanged)
            }
        }
        .padding(.top, Theme.Space.hair)
    }
}

/// One Quick Send link in the chat stream: drawing and OS services only (every label and state comes from Rust).
struct ChatQuickSendCardView: View {
    let core: Core
    let card: ChatQuickSendCard
    let onReceive: (String) -> Void
    let onChanged: () -> Void
    @State private var hovered = false
    private let texts = quickSendTexts()

    private var primaryClickable: Bool {
        card.primaryAction != .none
    }

    var body: some View {
        HStack(spacing: Theme.Space.m - 2) {
            badge
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(card.fileName)
                        .font(Theme.body.weight(.medium))
                        .foregroundStyle(titleColor)
                        .underline(hovered && primaryClickable)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if card.state == .downloaded {
                        Image(systemName: "arrow.up.forward")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(hovered ? Color.accentColor : Color.secondary.opacity(0.75))
                    }
                }
                Text(card.subtitle)
                    .font(Theme.caption)
                    .foregroundStyle(card.tone == .danger ? Color.red : Color.secondary)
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
            if primaryClickable { triggerPrimary() }
        }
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
        return card.state == .unavailable ? .secondary : .primary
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
            Image(systemName: ChatFileLayout.symbol(card.icon))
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
        case .downloaded, .sent: ("checkmark.circle.fill", .green)
        case .waiting: ("paperplane.circle.fill", .accentColor)
        case .failed: ("exclamationmark.circle.fill", .red)
        case .transferring, .unavailable: nil
        }
    }

    @ViewBuilder private var trailing: some View {
        HStack(spacing: 4) {
            if card.primaryAction == .receive {
                Button {
                    onReceive(card.link)
                } label: {
                    Label(card.actionLabel, systemImage: "arrow.down")
                        .font(Theme.caption.weight(.semibold))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .foregroundStyle(.white)
                        .background(Capsule().fill(Color.accentColor))
                }
                .buttonStyle(.plain)
                .help(texts.downloadCardHelp)
            }
            if card.canReveal, let path = card.localPath {
                Button {
                    NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                } label: {
                    Image(systemName: "folder")
                        .font(.system(size: Theme.Icon.regular))
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(texts.showInFolder)
                .accessibilityLabel(texts.showInFolder)
            }
            if card.canCancel {
                Button {
                    cancelTransfer()
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: Theme.Icon.regular + 1))
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(card.actionLabel)
                .accessibilityLabel(card.actionLabel)
            }
        }
    }

    private func triggerPrimary() {
        switch card.primaryAction {
        case .receive:
            onReceive(card.link)
        case .open:
            guard let path = card.localPath else { return }
            openLocal(path)
        case .none:
            break
        }
    }

    private func openLocal(_ path: String) {
        do {
            let open = try core.quickSendOpen(path: path)
            if let ask = open.confirm, !ChatFileCardView.confirm(ask) { return }
            NSWorkspace.shared.open(URL(fileURLWithPath: open.path))
        } catch {
            let a = NSAlert()
            a.messageText = SyncText.message(error)
            a.runModal()
            onChanged()
        }
    }

    private func cancelTransfer() {
        let (core, id) = (core, card.id)
        Task {
            switch await catching({ try await core.quickSendCancel(id: id) }) {
            case .success:
                onChanged()
            case .failure(let e):
                let a = NSAlert()
                a.messageText = SyncText.message(e)
                a.runModal()
            }
        }
    }
}
