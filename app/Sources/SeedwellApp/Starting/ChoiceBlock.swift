import SwiftUI

/// A torrent that waits for the user's choice of files (SPEC 7A.6, 8.6), inside the notifier, as the core lays it
/// out. Compact first: its header (title, "Category · size · folder"), Pause, and Cancel and Start (everything but the
/// Extras). The chevron in front of the title opens this block's checklist in place (the popover grows by at most
/// `listHeight`, the list scrolls): the filter, the torrent's folder tree, tri-state boxes, sizes, "Select all /
/// none", the selected size, Pause, Cancel and Start; the chevron folds it back. The title opens the torrent in the main window. A magnet link fetching its file
/// list shows a spinner and Cancel.
struct ChoiceBlock: View {
    let block: StartingBlock
    let store: ChoiceStore
    let actions: StartingActions

    /// The checklist never grows past this; longer lists scroll inside.
    static let listHeight: CGFloat = 220

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            BlockHeader(block: block, actions: actions) { actions.toggleExpanded(block.id) }
            if case let .choice(expanded) = block.state, let page = store.page(block.id) {
                if expanded {
                    ChoiceChecklist(id: block.id, page: page, store: store, buttons: block.actions,
                                    cancel: { actions.cancel(block.id, $0) }, start: { actions.confirm(block.id) },
                                    pause: { actions.pause(block.id) })
                        .transition(.opacity)
                } else {
                    HeldButtons(actions: block.actions, cancel: { actions.cancel(block.id, $0) }, start: { actions.confirm(block.id) },
                                pause: { actions.pause(block.id) })
                }
            } else {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(block.line).font(Theme.secondary).foregroundStyle(.secondary)
                    Spacer()
                    CancelControl(cancel: block.actions.cancel, keep: nil) { actions.cancel(block.id, $0) }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }
}

/// The list of a chooser and the buttons under it: the notifier's open block, and (without buttons) the list under a
/// held torrent's row in the window. The filter, one header line ("Select all / none", the selected size), then the
/// torrent's folder tree in a lazy list of fixed-height rows. Every tick, fold, keystroke and key goes to the shared
/// chooser in the core.
struct ChoiceChecklist: View {
    let id: String
    let page: ChooserPage
    let store: ChoiceStore
    /// Pause, Cancel and Start under the list (the notifier's); nil in the main window, where Cancel and Start sit on
    /// the torrent's row.
    var buttons: HeldActions?
    var cancel: (_ keepFile: Bool) -> Void = { _ in }
    var start: () -> Void = {}
    var pause: () -> Void = {}
    /// The list never grows past this; the popover's is `ChoiceBlock.listHeight`.
    var maxListHeight = ChoiceBlock.listHeight
    /// The main window's list has "Show All" (SPEC 8.3); the popover's does not.
    var offersShowAll = false
    @FocusState private var focused: Bool

    static let rowHeight: CGFloat = 28

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            // The filter at the top of the list (a list of more than 20 files), as in the chooser window.
            if let field = page.filter {
                FileFilterBox(field: field, set: { t in edit { $0.setFilter(text: t) } }, escape: escape)
                    .frame(maxWidth: .infinity)
            }
            HStack(spacing: 8) {
                Button { edit { $0.toggleAll() } } label: {
                    HStack(spacing: 6) {
                        TriCheck(state: page.all.check, help: page.all.checkHelp, value: page.all.checkValue) { edit { $0.toggleAll() } }
                            .scaleEffect(0.85).frame(width: 16, height: 16)
                        Text(page.all.title).font(Theme.secondary).lineLimit(1).fixedSize()
                    }
                }
                .buttonStyle(.plain)
                .help(page.all.help)
                Spacer(minLength: 4)
                if offersShowAll, let note = page.availabilityNote {
                    Text(note).font(Theme.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.tail)
                }
                if offersShowAll, let availOnly = page.availableOnly {
                    Button(availOnly.title) { edit { $0.toggleAvailableOnly() } }
                        .buttonStyle(.plain).font(Theme.secondary).foregroundStyle(Color.accentColor)
                        .disabled(!availOnly.enabled).fixedSize().help(availOnly.help)
                }
                if offersShowAll, let check = page.availabilityCheck {
                    Button(check.title) { store.checkAvailability(id) }
                        .buttonStyle(.plain).font(Theme.secondary).foregroundStyle(check.enabled ? Color.accentColor : Color.secondary)
                        .disabled(!check.enabled).fixedSize().help(check.help)
                }
                if offersShowAll, fullHeight > maxListHeight || FilesStore.shared.showAll {
                    ShowAllButton(button: fileListShowAll(on: FilesStore.shared.showAll))
                        .buttonStyle(.plain).font(Theme.secondary).foregroundStyle(Color.accentColor)
                }
                Text(page.selectedLine)
                    .font(Theme.secondary).monospacedDigit().lineLimit(1).fixedSize()
                    .foregroundStyle(page.notEnoughSpace ? Color.orange : .secondary)
            }
            Group {
                if let chooser = store.loaded(id) {
                    ChooserRowList(chooser: chooser, page: page, store: store, rowHeight: Self.rowHeight, height: listHeight, scrolls: !unlimited) { r in
                        ChooserRowView(item: r, focused: focused,
                                       toggle: { focused = true; edit { $0.toggle(id: r.id) } },
                                       fold: { edit { $0.toggleFolded(id: r.id) } })
                    }
                }
            }
            .background(RoundedRectangle(cornerRadius: 8).fill(.primary.opacity(0.05)))
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .focusable()
            .focused($focused)
            .focusEffectDisabled()
            .onKeyPress(.space) { edit { $0.toggleCursor() }; return .handled }
            .onKeyPress(.downArrow) { edit { $0.moveCursor(delta: 1) }; return .handled }
            .onKeyPress(.upArrow) { edit { $0.moveCursor(delta: -1) }; return .handled }
            if page.notEnoughSpace {
                Text(page.spaceNote).font(Theme.secondary).foregroundStyle(Color.orange).fixedSize(horizontal: false, vertical: true)
            }
            if let buttons {
                HeldButtons(actions: buttons, cancel: cancel, start: start, pause: pause)
            }
        }
    }

    /// A change to the shared chooser; everything that shows it draws again.
    private func edit(_ body: (Chooser) -> Void) {
        guard let c = store.loaded(id) else { return }
        store.edit { body(c) }
    }

    /// Escape in the filter field clears it first (the core says whether it did); then Escape is Cancel.
    private func escape() -> Bool {
        guard let c = store.loaded(id), c.filterEscape() else { return false }
        store.changed()
        return true
    }

    private var fullHeight: CGFloat { max(60, CGFloat(page.rowCount) * Self.rowHeight + 4) }
    /// "Show All" is on: the list is as tall as its rows and does not scroll inside.
    private var unlimited: Bool { offersShowAll && FilesStore.shared.showAll }
    private var listHeight: CGFloat { unlimited ? fullHeight : min(maxListHeight, fullHeight) }
}
