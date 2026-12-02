import SwiftUI

// MARK: Rules and tracker profiles (concept 5, SPEC §7 and §7E)

/// Settings › Rules: the core's rules editor model (`rulesEditorModel`) drawn as a list on the left and the editor on
/// the right. Every word, row and rule is the core's; this draws them, runs the saves it asks for and opens the
/// tracker's tab or folder editor.
struct RulesTab: View {
    @Bindable var model: SettingsModel
    @Bindable var nav: SettingsNavigation

    var body: some View {
        let m = model.rulesPage()
        VStack(spacing: 0) {
            Picker("", selection: Binding(get: { m.selected }, set: { model.rules(.section(section: $0 == "trackers" ? .trackers : .rules)) })) {
                ForEach(m.sections, id: \.id) { Text($0.title).tag($0.id) }
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
            .padding(.top, 14).padding(.bottom, 4)
            // The width the page has decides, never the page's own size: the list beside the editor needs about 740
            // points, and laid out wider than the window it pushed the whole window's content (sidebar, tab bar) off
            // to the left. Narrower, the list goes above the editor.
            GeometryReader { geo in
                Group {
                    if geo.size.width < Self.sideBySide {
                        // One scroll for the lists and the editor under them: two scroll areas left the editor a strip
                        // a couple of rows high in a window at its 600-point minimum height.
                        ScrollView {
                            VStack(alignment: .leading, spacing: 14) {
                                list(m, scrolls: false)
                                editor(m).padding(.bottom, 12).environment(\.compactRows, true)
                            }
                        }
                    } else {
                        HStack(alignment: .top, spacing: 18) {
                            list(m, scrolls: true).frame(width: 280)
                            ScrollView { editor(m).padding(.bottom, 12).environment(\.compactRows, true) }
                        }
                    }
                }
                .padding(.horizontal, 24).padding(.top, 8).padding(.bottom, 16)
                .frame(width: geo.size.width, height: geo.size.height, alignment: .top)
            }
        }
        .onAppear {
            applyNav()
            model.recountRules()
        }
        .onChange(of: nav.trackerToEdit) { applyNav() }
        .onChange(of: nav.newTrackerHost) { applyNav() }
    }

    /// "Edit Tracker…" and "Create tracker profile…" from elsewhere in the app.
    private func applyNav() {
        if let host = nav.newTrackerHost {
            nav.newTrackerHost = nil
            model.rules(.newTracker(host: host))
        } else if let id = nav.trackerToEdit {
            nav.trackerToEdit = nil
            model.rules(.editTracker(id: id))
        }
    }

    /// The editor's controls change the draft; a folder picked goes there too; Show Torrents opens the tracker's tab.
    private func act(_ c: SettingsCommand) {
        switch c {
        case let .apply(.set(key, value)): model.rules(.set(key: key, value: value))
        case let .chooseFolder(key, start):
            Task { if let p = await FolderPicker.choose(start: start) { model.rules(.set(key: key, value: .typed(text: p))) } }
        case .showTrackerTorrents(let id): nav.openTracker(id)
        default: model.run(c)
        }
    }

    /// The page width from which the list sits beside the editor: 280 for the list, 18 between, the editor's narrowest
    /// rows (a label and a three-way choice, about 400) and the page's margins.
    static let sideBySide: CGFloat = 760

    // MARK: List

    /// The lists: the Rules section's groups (Seeding, Folders by content), each under its title, or the trackers;
    /// `scrolls`: in a scroll view of their own (beside the editor), else as tall as they are (in the page's scroll).
    @ViewBuilder private func list(_ m: RulesEditorModel, scrolls: Bool) -> some View {
        if m.lists.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                Text(m.note).font(Theme.secondary).foregroundStyle(.secondary)
                trackerRows(m)
                    .background(RoundedRectangle(cornerRadius: 10).fill(.primary.opacity(0.055)))
                    .clipShape(RoundedRectangle(cornerRadius: 10))
                listButtons(m.listButtons)
            }
        } else {
            let lists = VStack(alignment: .leading, spacing: 16) {
                ForEach(m.lists, id: \.id) { l in ruleList(l) }
            }
            if scrolls {
                ScrollView { lists.padding(.bottom, 8) }
            } else {
                lists
            }
        }
    }

    private func listButtons(_ b: SettingsListButtons) -> some View {
        ControlGroup {
            Button { act(b.add.command) } label: { Image(systemName: "plus") }.help(b.add.help)
            Button { act(b.remove.command) } label: { Image(systemName: "minus") }
                .disabled(!b.remove.enabled).help(b.remove.help)
        }
        .fixedSize()
    }

    /// One titled list of the Rules section: its reorderable entries, then its fixed ones apart.
    private func ruleList(_ l: RulesList) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(l.title).font(Theme.headline)
            Text(l.note).font(Theme.secondary).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            VStack(spacing: 0) {
                if !l.rows.isEmpty {
                    List(selection: Binding(get: { l.rows.first(where: \.selected)?.id },
                                            set: { id in if let r = l.rows.first(where: { $0.id == id }) { act(r.select) } })) {
                        ForEach(l.rows, id: \.id) { r in
                            row(r).tag(r.id).listRowSeparator(.visible)
                        }
                        .onMove { from, to in
                            guard let f = from.first else { return }
                            if l.id == "content" {
                                model.rules(.moveContent(from: UInt32(f), to: UInt32(to)))
                            } else {
                                model.rules(.moveRule(from: UInt32(f), to: UInt32(to)))
                            }
                        }
                    }
                    .listStyle(.plain)
                    .scrollDisabled(true)
                    .frame(height: CGFloat(l.rows.count) * 60 + 2)
                    Divider()
                } else if let empty = l.empty {
                    Text(empty).foregroundStyle(.secondary).padding(14).frame(maxWidth: .infinity)
                }
                ForEach(Array(l.fixed.enumerated()), id: \.element.id) { n, f in
                    if n > 0 { Divider() }
                    row(f)
                        .padding(.horizontal, 8)
                        .background(f.selected ? Color.accentColor.opacity(0.28) : .clear)
                        .contentShape(Rectangle())
                        .onTapGesture { act(f.select) }
                }
            }
            .background(RoundedRectangle(cornerRadius: 10).fill(.primary.opacity(0.055)))
            .clipShape(RoundedRectangle(cornerRadius: 10))
            listButtons(l.buttons)
        }
    }

    private func trackerRows(_ m: RulesEditorModel) -> some View {
        VStack(spacing: 0) {
            if let empty = m.empty {
                Text(empty).foregroundStyle(.secondary).padding(14).frame(maxWidth: .infinity)
            }
            ForEach(m.rows, id: \.id) { r in
                row(r).padding(.horizontal, 2)
                    .background(r.selected ? Color.accentColor.opacity(0.28) : .clear)
                    .contentShape(Rectangle())
                    .onTapGesture { act(r.select) }
                Divider()
            }
        }
    }

    /// An entry's image: a content group's icon, a content type's symbol, a rule's place, or a tracker's image.
    @ViewBuilder private func badge(_ r: RulesListRow) -> some View {
        if let icon = r.icon {
            Image(systemName: ContentIcon.symbol(icon)).frame(width: 22, height: 22)
                .background(Circle().fill(Color.accentColor.opacity(0.18)))
        } else if let c = r.category {
            Image(systemName: c.symbol).frame(width: 22, height: 22).foregroundStyle(.secondary)
        } else if let badge = r.badge {
            Text(badge)
                .font(Theme.caption.weight(.semibold)).monospacedDigit()
                .frame(width: 22, height: 22)
                .background(Circle().fill(.primary.opacity(0.1)))
        } else {
            Image(systemName: r.new ? "plus.circle" : "dot.radiowaves.left.and.right").frame(width: 22)
                .foregroundStyle(r.new ? Color.primary : .secondary)
        }
    }

    private func row(_ r: RulesListRow) -> some View {
        HStack(spacing: 10) {
            badge(r)
            VStack(alignment: .leading, spacing: 1) {
                Text(r.title).font(Theme.headline).lineLimit(1)
                if !r.subtitle.isEmpty {
                    Text(r.subtitle).font(Theme.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            if let count = r.count { Text("\(count)").font(Theme.secondary).foregroundStyle(.secondary).monospacedDigit() }
        }
        .opacity(r.enabled ? 1 : 0.5)
        .padding(.horizontal, r.badge == nil && r.icon == nil && r.category == nil ? 8 : 0)
        .frame(height: 52)
    }

    // MARK: Editor

    private func editor(_ m: RulesEditorModel) -> some View {
        VStack(alignment: .leading, spacing: 18) {
            if let placeholder = m.placeholder {
                Text(placeholder).font(Theme.secondary).foregroundStyle(.secondary).padding(.top, 8)
            }
            ForEach(m.groups, id: \.id) { g in
                ModelGroupView(group: g, act: act)
                if g.id == m.foldersAfter, let profile = m.foldersProfile {
                    SettingsBox(title: m.foldersTitle) {
                        TrackerFoldersEditor(profile: profile, model: model)
                            .padding(.horizontal, 14).padding(.vertical, 9)
                    }
                }
            }
            if let f = m.footer { footer(f) }
        }
    }

    /// What saving would do (or why it was refused, or what Run on Existing did) over the buttons: Run on Existing
    /// apart on the left, Revert and Save on the right.
    private func footer(_ f: RulesFooter) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Image(systemName: "info.circle").foregroundStyle(Color.accentColor)
                f.runs.reduce(Text("")) { t, r in t + (r.bold ? Text(r.text).bold() : Text(r.text)) }
                    .foregroundStyle(f.problem ? Color.red : .primary)
                    .font(Theme.secondary).frame(maxWidth: .infinity, alignment: .leading)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                if let run = f.run { ModelButton(button: run, act: act) }
                Spacer()
                ModelButton(button: f.revert, act: act)
                ModelButton(button: f.save, act: act)
            }
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 10).fill(Color.accentColor.opacity(0.12)))
    }
}

/// A tracker's own folders, with the different-disk warnings of what the editor has: the core looks at the disks (which
/// may be slow or gone) off the main thread whenever the folders change.
private struct TrackerFoldersEditor: View {
    let profile: ProfileRecord
    let model: SettingsModel
    @State private var warnings: [VolumeWarning] = []

    var body: some View {
        TrackerLocationEditor(record: Binding(get: { profile }, set: { model.rules(.trackerFolders(profile: $0)) }), warnings: warnings)
            .task(id: profile) {
                let core = model.core
                warnings = await core.trackerVolumeWarnings(profile: profile)
            }
    }
}
