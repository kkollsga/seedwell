import SwiftUI

/// The rows of a chooser (SPEC 7A.6) in a lazy list of fixed-height rows: only the rows on screen are asked of the
/// core (`ChoiceStore.row`, in windows of `Chooser.rows`), so a torrent of 200 000 files draws and scrolls as one of
/// ten. The notifier's checklist, the list under a held row in the window and the chooser window all use it. Keeps the
/// keyboard cursor's row in view.
struct ChooserRowList<Row: View>: View {
    let chooser: Chooser
    let page: ChooserPage
    let store: ChoiceStore
    let rowHeight: CGFloat
    let height: CGFloat
    /// The list scrolls inside (off for the window's "Show All": it is as tall as its rows).
    var scrolls = true
    @ViewBuilder let row: (ChooserRow) -> Row

    var body: some View {
        Group {
            if scrolls {
                ScrollViewReader { proxy in
                    ScrollView { rows }
                        .onChange(of: page.cursorRow) { _, row in
                            if let row { proxy.scrollTo(Int(row)) }
                        }
                }
            } else {
                // Without a scroll view of its own the rows join the window's list, which stays lazy: an inner
                // scroll view as tall as 200 000 rows would draw every one of them.
                rows
            }
        }
        .frame(height: height, alignment: .top)
        .overlay {
            if let empty = page.empty {
                Text(empty).font(Theme.secondary).foregroundStyle(.secondary)
            }
        }
    }

    private var rows: some View {
        LazyVStack(spacing: 0) {
            ForEach(0..<Int(page.rowCount), id: \.self) { i in
                Group {
                    if let r = store.row(chooser, of: page, at: i) { row(r) } else { Color.clear }
                }
                .frame(height: rowHeight)
                .id(i)
            }
        }
    }

    /// The list's height for `count` rows of `rowHeight` within `limit` (room for "No files match." when empty).
    static func height(rows count: UInt32, rowHeight: CGFloat, limit: CGFloat) -> CGFloat {
        min(limit, max(60, CGFloat(count) * rowHeight + 4))
    }
}

/// The small filter field of the file lists (the window's file list, the chooser's list in all three places), as the
/// core words it (`FileFilterField`): a magnifying glass, the text and a clear button while there is text. Escape
/// goes to `escape` first (the chooser clears the field, then Escape is Cancel).
struct FileFilterBox: View {
    let field: FileFilterField
    let set: (String) -> Void
    /// Escape in the field: `true` when it was used (the field cleared); `false` lets Escape go on (Cancel).
    var escape: () -> Bool = { false }

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: "magnifyingglass").font(.system(size: Theme.Icon.small)).foregroundStyle(Color.secondary)
            TextField(field.placeholder, text: Binding(get: { field.text }, set: set))
                .textFieldStyle(.plain).font(Theme.caption).foregroundStyle(Color.primary)
                .onKeyPress(.escape) { escape() ? .handled : .ignored }
            if !field.text.isEmpty {
                Button { set("") } label: {
                    Image(systemName: "xmark.circle.fill").font(.system(size: Theme.Icon.small)).foregroundStyle(Color.secondary)
                }
                .buttonStyle(.plain)
                .help(field.clearHelp)
                .accessibilityLabel(field.clearLabel)
            }
        }
        .padding(.horizontal, 6).padding(.vertical, 1.5)
        .background(RoundedRectangle(cornerRadius: 5).fill(Color.primary.opacity(0.07)))
    }
}

/// One row of a chooser's list: the fold chevron of a folder (a file keeps its column), the tri-state box, the name
/// cut in the middle, the detail (the chooser window's rows), the "In library" badge and the size, indented by the core's `indent`. The chevron
/// only folds; the box and the name tick. Fixed height (the lazy list's).
struct ChooserRowView: View {
    let item: ChooserRow
    /// The notifier's and the window's list are compact; the chooser window is roomier.
    var roomy = false
    var focused = false
    let toggle: () -> Void
    let fold: () -> Void

    private var step: CGFloat { roomy ? 18 : 14 }

    /// The whole name when it fits; else the core's short title (the start the rows beside it share left out, so
    /// "S01E01" stays), cut in the middle only when even that does not fit.
    @ViewBuilder private var title: some View {
        let font = roomy ? Theme.body : Theme.secondary
        let style: HierarchicalShapeStyle = item.dimmed ? .secondary : .primary
        if item.shortTitle.isEmpty {
            Text(item.title).font(font).foregroundStyle(style).lineLimit(1).truncationMode(.middle)
        } else {
            ViewThatFits(in: .horizontal) {
                Text(item.title).font(font).foregroundStyle(style).lineLimit(1).fixedSize()
                Text(item.shortTitle).font(font).foregroundStyle(style).lineLimit(1).truncationMode(.middle)
            }
        }
    }

    var body: some View {
        HStack(spacing: roomy ? 8 : 4) {
            FoldChevron(open: item.open, size: Theme.Size.micro, width: roomy ? 28 : 22, height: 28, help: item.foldHelp, label: item.foldLabel, action: fold)
                .opacity(item.foldable ? 1 : 0).allowsHitTesting(item.foldable)
            TriCheck(state: item.check, help: item.checkHelp, value: item.checkValue, action: toggle)
                .scaleEffect(roomy ? 1 : 0.85).frame(width: 22, height: 22)
            // The tap that ticks the row covers the title area only, never the chevron or the box.
            HStack(spacing: 6) {
                title
                // The detail only where there is room for it (the chooser window): in the 320 pt popover the names
                // need every point.
                if roomy, !item.detail.isEmpty {
                    Text(item.detail).font(Theme.body).foregroundStyle(.secondary).lineLimit(1)
                        .layoutPriority(-1)
                }
                if let badge = item.badge {
                    Text(badge).font(roomy ? Theme.secondary : Theme.micro).foregroundStyle(Color.green)
                        .lineLimit(1).fixedSize()
                        .padding(.horizontal, 6).padding(.vertical, 1)
                        .background(Capsule().fill(Color.green.opacity(0.16)))
                }
                Spacer(minLength: 4)
                Text(item.size).font(roomy ? Theme.body : Theme.caption).foregroundStyle(.secondary).monospacedDigit()
                    .lineLimit(1).fixedSize()
            }
            .frame(maxHeight: .infinity)
            .contentShape(Rectangle())
            .onTapGesture(perform: toggle)
        }
        .padding(.leading, 4 + CGFloat(item.indent) * step).padding(.trailing, roomy ? 12 : 8)
        .frame(maxHeight: .infinity)
        .background(focused && item.cursor ? Color.accentColor.opacity(0.18) : .clear)
        .accessibilityElement(children: .contain)
        .accessibilityValue(item.checkValue)
    }
}
