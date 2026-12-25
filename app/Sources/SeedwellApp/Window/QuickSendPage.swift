import AppKit
import Observation
import SwiftUI
import UniformTypeIdentifiers

/// Actions and sheet presentation state for quick single-use file transfers (`seedwell://send/…`).
@MainActor @Observable final class QuickSendActions {
    @ObservationIgnored let core: Core
    /// Wired by the app delegate: bring main window to Quick Send, refresh library model.
    @ObservationIgnored var showPage: () -> Void = {}
    @ObservationIgnored var onChanged: () -> Void = {}

    var sendSheetPresented = false
    var sendPrefillPath: String?
    var onSendCreated: ((String) -> Void)?
    var receiveSheetPresented = false
    var receivePrefillLink: String?

    init(core: Core) {
        self.core = core
    }

    func openSend(path: String? = nil, stayOnPage: Bool = false, onCreated: ((String) -> Void)? = nil) {
        sendPrefillPath = path
        onSendCreated = onCreated
        if !stayOnPage { showPage() }
        sendSheetPresented = true
    }

    func openReceive(link: String? = nil, stayOnPage: Bool = false) {
        if let link, !link.isEmpty {
            receivePrefillLink = link
        } else if let clip = NSPasteboard.general.string(forType: .string), quickSendLooksLikeLink(text: clip) {
            receivePrefillLink = clip.trimmingCharacters(in: .whitespacesAndNewlines)
        } else {
            receivePrefillLink = nil
        }
        if !stayOnPage { showPage() }
        receiveSheetPresented = true
    }

    func cancel(id: String) {
        let core = self.core
        Task {
            _ = try? await core.quickSendCancel(id: id)
            onChanged()
        }
    }

    func copyLink(_ link: String) {
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(link, forType: .string)
    }

    func reveal(_ path: String) {
        let url = URL(fileURLWithPath: path)
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}

/// Quick Send page in the main window: Send File… / Receive Link… buttons, drag-and-drop file target,
/// and live rows for active outgoing and incoming one-time transfers.
struct QuickSendPage: View {
    @Bindable var model: LibraryModel
    let commands: Commands
    var previewModel: QuickSendPageModel? = nil
    @State private var copiedId: String?
    private let texts = quickSendTexts()

    var body: some View {
        let page = previewModel ?? model.quickSend
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Button {
                    commands.quickSend.openSend()
                } label: {
                    Label(page.sendButton, systemImage: "paperplane")
                }
                .buttonStyle(.borderedProminent)
                .help(texts.sendHelp)

                Button {
                    commands.quickSend.openReceive()
                } label: {
                    Label(page.receiveButton, systemImage: "tray.and.arrow.down")
                }
                .buttonStyle(.bordered)
                .help(texts.receiveHelp)

                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)

            Divider()

            if page.rows.isEmpty {
                VStack(spacing: 10) {
                    Image(systemName: "paperplane")
                        .font(.system(size: 32))
                        .foregroundStyle(.tertiary)
                    Text(page.emptyTitle)
                        .font(Theme.headline)
                        .foregroundStyle(.secondary)
                    Text(page.emptySubtitle)
                        .font(Theme.secondary)
                        .foregroundStyle(.tertiary)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: 420)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.bottom, 40)
            } else {
                ScrollView {
                    LazyVStack(spacing: 8) {
                        ForEach(page.rows, id: \.id) { row in
                            QuickSendRowView(
                                row: row,
                                texts: texts,
                                copied: copiedId == row.id,
                                onCopy: { link in
                                    commands.quickSend.copyLink(link)
                                    copiedId = row.id
                                    DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
                                        if copiedId == row.id { copiedId = nil }
                                    }
                                },
                                onReveal: { commands.quickSend.reveal(row.path) },
                                onCancel: { commands.quickSend.cancel(id: row.id) }
                            )
                        }
                    }
                    .padding(16)
                }
            }
        }
        .dropDestination(for: URL.self) { urls, _ in
            let paths = urls.filter(\.isFileURL).map(\.path)
            let text = urls.first(where: { !$0.isFileURL })?.absoluteString
            switch quickSendRouteDrop(paths: paths, text: text) {
            case .sendFile(let path):
                commands.quickSend.openSend(path: path)
                return true
            case .receiveLink(let link):
                commands.quickSend.openReceive(link: link)
                return true
            case .problem(let message):
                let a = NSAlert()
                a.messageText = message
                a.runModal()
                return true
            case .ignore:
                return false
            }
        }
    }
}

private struct QuickSendRowView: View {
    let row: QuickSendRow
    let texts: QuickSendTexts
    let copied: Bool
    let onCopy: (String) -> Void
    let onReveal: () -> Void
    let onCancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 10) {
                Image(systemName: row.direction == .sending ? "arrow.up.circle.fill" : "arrow.down.circle.fill")
                    .font(.system(size: 20))
                    .foregroundStyle(row.isFailed ? Color.red : Color.accentColor)

                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(row.fileName)
                            .font(Theme.body.weight(.semibold))
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Text(row.sizeText)
                            .font(Theme.caption)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                        if !row.expiresText.isEmpty {
                            Text("· \(row.expiresText)")
                                .font(Theme.caption)
                                .foregroundStyle(.tertiary)
                        }
                    }
                    HStack(spacing: 8) {
                        Text(row.statusText)
                            .font(Theme.caption)
                            .foregroundStyle(row.isFailed ? Color.red : Color.secondary)
                            .lineLimit(2)
                        if !row.speedText.isEmpty {
                            Text(row.speedText)
                                .font(Theme.caption.weight(.medium))
                                .foregroundStyle(.primary)
                                .monospacedDigit()
                        }
                    }
                }

                Spacer(minLength: 8)

                if let link = row.link {
                    Button {
                        onCopy(link)
                    } label: {
                        Label(copied ? texts.copied : texts.copyLink, systemImage: copied ? "checkmark" : "doc.on.doc")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .help(texts.copyLinkHelp)
                }

                if row.canReveal {
                    Button(action: onReveal) {
                        Image(systemName: "magnifyingglass")
                    }
                    .buttonStyle(.borderless)
                    .help(texts.showInFolder)
                }

                Button(action: onCancel) {
                    Image(systemName: "xmark.circle")
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
                .help(row.cancelHelp)
            }

            if row.showProgress {
                ProgressView(value: row.progress)
                    .progressViewStyle(.linear)
            }
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.primary.opacity(0.04))
        )
    }
}

/// Sheet to create a single-use file transfer tunnel (`Send File…`).
struct QuickSendSendSheet: View {
    let actions: QuickSendActions
    let close: () -> Void
    private let texts = quickSendTexts()

    @State private var filePath: String
    @State private var makeCopy: Bool
    @State private var expiresSecs: UInt64
    @State private var busy = false
    @State private var error: String?
    @State private var created: QuickSendRow?
    @State private var copied: Bool

    init(
        actions: QuickSendActions,
        initialPath: String = "",
        initialMakeCopy: Bool = false,
        initialExpiresSecs: UInt64? = nil,
        initialCreated: QuickSendRow? = nil,
        initialCopied: Bool = false,
        close: @escaping () -> Void
    ) {
        self.actions = actions
        self.close = close
        let defaultExp = quickSendTexts().defaultExpirySecs
        _filePath = State(initialValue: initialPath)
        _makeCopy = State(initialValue: initialMakeCopy)
        _expiresSecs = State(initialValue: initialExpiresSecs ?? defaultExp)
        _created = State(initialValue: initialCreated)
        _copied = State(initialValue: initialCopied)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(texts.sendTitle).font(Theme.headline)

            if let created, let link = created.link {
                Text(texts.linkReadyHint)
                    .font(Theme.secondary)
                    .foregroundStyle(.secondary)

                VStack(alignment: .leading, spacing: 6) {
                    Text("\(created.fileName) · \(created.sizeText)")
                        .font(Theme.body.weight(.medium))
                    Text(link)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .padding(8)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(0.06)))
                }

                HStack {
                    if copied {
                        Label(texts.linkCopied, systemImage: "checkmark.circle.fill")
                            .font(Theme.caption)
                            .foregroundStyle(.green)
                    }
                    Spacer()
                    Button(texts.copyLink) {
                        actions.copyLink(link)
                        copied = true
                    }
                    .buttonStyle(.bordered)
                    Button(texts.done, action: close)
                        .keyboardShortcut(.defaultAction)
                        .buttonStyle(.borderedProminent)
                }
            } else {
                HStack(spacing: 8) {
                    TextField(texts.sendPlaceholder, text: $filePath)
                        .textFieldStyle(.roundedBorder)
                    Button(texts.chooseButton, action: chooseFile)
                }

                Toggle(isOn: $makeCopy) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(texts.tempCopyLabel).font(Theme.body)
                        Text(texts.tempCopyHelp)
                            .font(Theme.caption)
                            .foregroundStyle(.secondary)
                    }
                }

                Picker(texts.expiresLabel, selection: $expiresSecs) {
                    ForEach(texts.expiryOptions, id: \.seconds) { opt in
                        Text(opt.label).tag(opt.seconds)
                    }
                }
                .pickerStyle(.segmented)

                if let error {
                    Text(error).font(Theme.caption).foregroundStyle(.red)
                }

                HStack {
                    Spacer()
                    Button(texts.cancel, role: .cancel, action: close)
                        .keyboardShortcut(.cancelAction)
                    Button(busy ? texts.preparing : (actions.onSendCreated == nil ? texts.createLink : texts.insertLink), action: create)
                        .keyboardShortcut(.defaultAction)
                        .buttonStyle(.borderedProminent)
                        .disabled(!quickSendCanCreate(path: filePath, busy: busy))
                }
            }
        }
        .padding(20)
        .frame(width: 480)
        .onAppear {
            if let prefill = actions.sendPrefillPath, !prefill.isEmpty {
                filePath = prefill
            }
        }
    }

    private func chooseFile() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.prompt = texts.selectPrompt
        if panel.runModal() == .OK, let url = panel.url {
            filePath = url.path
            error = nil
        }
    }

    private func create() {
        let path = filePath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !path.isEmpty else { return }
        busy = true
        error = nil
        let core = actions.core
        let copy = makeCopy
        let exp = expiresSecs
        Task {
            do {
                let row = try await core.quickSendCreate(path: path, makeCopy: copy, expiresSecs: exp)
                created = row
                if let link = row.link {
                    actions.copyLink(link)
                    copied = true
                    if let handler = actions.onSendCreated {
                        actions.onSendCreated = nil
                        handler(link)
                        actions.onChanged()
                        close()
                        return
                    }
                }
                actions.onChanged()
            } catch {
                self.error = SyncText.message(error)
            }
            busy = false
        }
    }
}

/// Sheet to accept a `seedwell://send/…` link and pick a download folder (defaulting to Seedwell's default download folder).
struct QuickSendReceiveSheet: View {
    let actions: QuickSendActions
    let close: () -> Void
    private let texts = quickSendTexts()

    @State private var link: String
    @State private var destDir: String
    @State private var defaultDir: String
    @State private var state: QuickSendReceiveState?
    @State private var busy = false
    @State private var error: String?

    init(
        actions: QuickSendActions,
        initialLink: String = "",
        initialDestDir: String = "",
        initialPreview: QuickSendPreview? = nil,
        close: @escaping () -> Void
    ) {
        self.actions = actions
        self.close = close
        _link = State(initialValue: initialLink)
        _destDir = State(initialValue: initialDestDir)
        _defaultDir = State(initialValue: initialDestDir)
        if let p = initialPreview {
            let meta = p.problem ?? [p.senderText, p.expiresText].filter { !$0.isEmpty }.joined(separator: " · ")
            _state = State(initialValue: QuickSendReceiveState(
                preview: p,
                canDownload: p.valid && !p.expired && !initialDestDir.isEmpty,
                showDefaultButton: !p.defaultDownloadDir.isEmpty && initialDestDir != p.defaultDownloadDir,
                summaryLine: p.valid ? "\(p.fileName) (\(p.sizeText))" : "",
                metaLine: meta,
                buttonLabel: quickSendTexts().downloadButton
            ))
        } else {
            _state = State(initialValue: nil)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(texts.receiveTitle).font(Theme.headline)

            TextField(texts.linkPlaceholder, text: $link)
                .textFieldStyle(.roundedBorder)
                .onChange(of: link) { _, _ in
                    refreshState()
                }

            if let s = state {
                if let problem = s.preview.problem {
                    Text(problem).font(Theme.caption).foregroundStyle(.red)
                } else if s.preview.valid {
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 6) {
                            Image(systemName: "doc.fill").foregroundStyle(Color.accentColor)
                            Text(s.summaryLine).font(Theme.body.weight(.semibold)).lineLimit(1)
                        }
                        if !s.metaLine.isEmpty {
                            Text(s.metaLine).font(Theme.caption).foregroundStyle(.secondary)
                        }
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(0.05)))
                }
            }

            VStack(alignment: .leading, spacing: 6) {
                Text(texts.downloadToLabel).font(Theme.caption).foregroundStyle(.secondary)
                HStack(spacing: 8) {
                    Text(destDir)
                        .font(Theme.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(RoundedRectangle(cornerRadius: 6).fill(Color.primary.opacity(0.05)))
                    Button(texts.chooseFolderButton, action: chooseFolder)
                    if state?.showDefaultButton == true {
                        Button(texts.defaultFolderButton) {
                            destDir = defaultDir
                            refreshState()
                        }
                        .help(texts.defaultFolderHelp)
                    }
                }
            }

            if let error {
                Text(error).font(Theme.caption).foregroundStyle(.red)
            }

            HStack {
                Spacer()
                Button(texts.cancel, role: .cancel, action: close)
                    .keyboardShortcut(.cancelAction)
                Button(state?.buttonLabel ?? texts.downloadButton, action: startDownload)
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(state?.canDownload != true)
            }
        }
        .padding(20)
        .frame(width: 480)
        .onAppear {
            let def = actions.core.quickSendDefaultDir()
            if defaultDir.isEmpty { defaultDir = def }
            if destDir.isEmpty { destDir = def }
            if let prefill = actions.receivePrefillLink, !prefill.isEmpty {
                link = prefill
            }
            if state == nil { refreshState() }
        }
    }

    private func refreshState() {
        error = nil
        state = actions.core.quickSendReceiveState(link: link, destDir: destDir, busy: busy)
    }

    private func chooseFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.prompt = texts.chooseFolderPrompt
        if !destDir.isEmpty { panel.directoryURL = URL(fileURLWithPath: destDir) }
        if panel.runModal() == .OK, let url = panel.url {
            destDir = url.path
            refreshState()
        }
    }

    private func startDownload() {
        let trimmed = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        busy = true
        refreshState()
        let core = actions.core
        let dest = destDir
        Task {
            do {
                _ = try await core.quickSendReceive(link: trimmed, destDir: dest)
                actions.onChanged()
                close()
            } catch {
                busy = false
                refreshState()
                self.error = SyncText.message(error)
            }
        }
    }
}
