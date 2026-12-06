import FileProvider
import Foundation
import SeedwellFileProviderShared
import Testing
@testable import SeedwellApp

/// On-demand folders in the Finder (SPEC 7G.11): the extension's wire and its mapping onto File Provider's types, the
/// socket client against a fake app, and the app's domains against fake ones. No domain is ever registered here.
@Suite(.timeLimit(.minutes(1))) struct FileProviderTests {
    /// The item `sync_host_tests.rs` (`an_item_on_the_wire`) writes: the two sides must stay in step.
    static let rustItem = #"{"id":"a","parent":"d","name":"a.txt","kind":"file","size":5,"mtime_ns":1792000000000000000,"content_version":"c-a","metadata_version":"m-a","state":"online_only","keep":true,"pinned":true,"exec":false,"symlink_target":null,"caps":["read","write","rename","reparent","delete"],"full":false}"#

    static func decoder() -> JSONDecoder {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }

    @Test func theAppsItemIsRead() throws {
        let i = try Self.decoder().decode(FPItem.self, from: Data(Self.rustItem.utf8))
        #expect(i == FPItem(id: "a", parent: "d", name: "a.txt", kind: "file", size: 5, mtimeNs: 1_792_000_000_000_000_000,
                            contentVersion: "c-a", metadataVersion: "m-a", state: "online_only", keep: true, pinned: true,
                            caps: ["read", "write", "rename", "reparent", "delete"]))
    }

    @Test func aRequestIsOneLineInSnakeCase() throws {
        var r = FPRequest("create", folder: "F")
        r.parent = "root"
        r.name = "a b.txt"
        r.mayExist = true
        let line = String(decoding: try r.line(), as: UTF8.self)
        #expect(line == #"{"v":1,"op":"create","folder":"F","parent":"root","name":"a b.txt","may_exist":true}"# + "\n")
        // A new link says where it points (a full folder in the hub syncs links).
        var l = FPRequest("create", folder: "seedwell")
        l.kind = "symlink"
        l.symlinkTarget = "a.txt"
        #expect(String(decoding: try l.line(), as: UTF8.self) == #"{"v":1,"op":"create","folder":"seedwell","kind":"symlink","symlink_target":"a.txt"}"# + "\n")
    }

    @Test func aBigReportComesInNumberedParts() {
        let ids = (0..<12_001).map { "i\($0)" }
        let parts = FPRequest.materialized(folder: "F", ids: ids, report: 7)
        #expect(parts.map { $0.ids?.count ?? 0 } == [5000, 5000, 2001])
        #expect(parts.map(\.part) == [0, 1, 2] && parts.allSatisfy { $0.report == 7 && $0.parts == 3 })
        // An empty set is one part too.
        #expect(FPRequest.materialized(folder: "F", ids: [], report: 8).map(\.parts) == [1])
    }

    @Test func identifiers() {
        #expect(FPIdentifiers.provider("root") == .rootContainer)
        #expect(FPIdentifiers.core(.rootContainer) == "root")
        // The Finder's Trash as a new parent: the core's name for it, and back.
        #expect(FPIdentifiers.core(.trashContainer) == "trash" && FPIdentifiers.provider("trash") == .trashContainer)
        #expect(FPIdentifiers.core(NSFileProviderItemIdentifier("7f3a")) == "7f3a")
        #expect(FPIdentifiers.provider("7f3a").rawValue == "7f3a")
    }

    @Test func errorsMeanWhatTheAppSays() {
        func code(_ k: FPFailure.Kind) -> Int { FPErrors.error(FPFailure(k, "why")).code }
        #expect(code(.unreachable) == NSFileProviderError.Code.serverUnreachable.rawValue)
        #expect(code(.notRunning) == NSFileProviderError.Code.serverUnreachable.rawValue)
        #expect(code(.anchorExpired) == NSFileProviderError.Code.syncAnchorExpired.rawValue)
        #expect(code(.deletionRejected) == NSFileProviderError.Code.deletionRejected.rawValue)
        #expect(code(.notEmpty) == NSFileProviderError.Code.directoryNotEmpty.rawValue)
        #expect(code(.excluded) == NSFileProviderError.Code.excludedFromSync.rawValue)
        #expect(code(.failed) == NSFileProviderError.Code.cannotSynchronize.rawValue)
        #expect(code(.noSuchItem) == NSFileProviderError.Code.noSuchItem.rawValue)
        #expect(FPErrors.error(FPFailure(.cancelled, "x")).code == NSUserCancelledError)
        // The core's words are what the user reads.
        #expect(FPErrors.error(FPFailure(.failed, "Renaming needs a device that has these files to be connected.")).localizedDescription
            == "Renaming needs a device that has these files to be connected.")
    }

    @Test func capabilitiesAndPolicyFollowTheApp() {
        let file = FPProviderItem(FPItem(id: "a", parent: "d", name: "a.txt", kind: "file", size: 5, contentVersion: "c", metadataVersion: "m",
                                         caps: ["read", "write", "rename", "reparent", "delete"]))
        #expect(file.capabilities == [.allowsReading, .allowsWriting, .allowsRenaming, .allowsReparenting, .allowsDeleting])
        #expect(file.contentPolicy == .inherited && file.documentSize?.intValue == 5)
        #expect(file.itemVersion.contentVersion == Data("c".utf8) && file.itemVersion.metadataVersion == Data("m".utf8))
        #expect(file.parentItemIdentifier.rawValue == "d" && file.contentType == .plainText)
        // A read-only member: read, and a delete that frees.
        let ro = FPProviderItem(FPItem(id: "a", parent: "root", name: "a.txt", kind: "file", caps: ["read", "delete"]))
        #expect(ro.capabilities == [.allowsReading, .allowsDeleting] && !ro.fileSystemFlags.contains(.userWritable))
        #expect(ro.parentItemIdentifier == .rootContainer)
        let kept = FPProviderItem(FPItem(id: "d", parent: "root", name: "Docs", kind: "dir", keep: true, pinned: true, caps: ["read", "write"]))
        #expect(kept.contentPolicy == .downloadEagerlyAndKeepDownloaded && kept.contentType == .folder)
        #expect(kept.capabilities == [.allowsContentEnumerating, .allowsAddingSubItems])
        #expect(kept.userInfo?["pinned"] as? Bool == true)
        // A package is a folder the Finder shows as one file.
        #expect(FPProviderItem(FPItem(id: "p", parent: "root", name: "Tool.app", kind: "dir")).contentType.conforms(to: .package))
        #expect(FPProviderItem(FPItem(id: "q", parent: "root", name: "v1.2", kind: "dir")).contentType.conforms(to: .folder))
        let root = FPProviderItem(FPItem(id: "root", parent: "root", name: "", kind: "dir"), rootName: "Team")
        #expect(root.itemIdentifier == .rootContainer && root.filename == "Team" && root.contentPolicy == .downloadLazily)
        // The hub's domain has no name (the Finder shows the app's alone): its root takes the core's, never an empty one.
        #expect(FPProviderItem(FPItem(id: "root", parent: "root", name: "Seedwell", kind: "dir"), rootName: "").filename == "Seedwell")
    }

    @Test func pagesAndAnchors() {
        #expect(FPPages.token(FPPages.page("Docs/a.txt")) == "Docs/a.txt")
        #expect(FPPages.token(NSFileProviderPage.initialPageSortedByName as NSFileProviderPage) == nil)
        #expect(FPPages.token(NSFileProviderPage.initialPageSortedByDate as NSFileProviderPage) == nil)
        #expect(FPPages.anchor(FPPages.anchor("18446744073709551614")) == "18446744073709551614")
        #expect(FPPages.version(NSFileProviderItemVersion(contentVersion: Data("c-a".utf8), metadataVersion: Data())) == "c-a")
    }

    // MARK: The socket

    @Test func theClientReadsProgressAndTheAnswer() throws {
        let app = try FakeApp { req in
            #expect(req["op"] as? String == "fetch" && req["item"] as? String == "a")
            return [#"{"v":1,"progress":{"done":0,"total":5}}"#, #"{"v":1,"progress":{"done":3,"total":5}}"#,
                    #"{"v":1,"ok":{"item":\#(Self.rustItem),"path":"/tmp/x"}}"#]
        }
        var seen: [UInt64] = []
        let got = FPClient(dir: app.dir, gate: nil).ask(FPRequest("fetch", folder: "F", item: "a"), as: FPFetched.self,
                                                        progress: { done, _ in seen.append(done) })
        #expect(try got.get().path == "/tmp/x" && seen == [0, 3])
    }

    /// Long work sends a line now and then: the client keeps waiting, and takes the answer that follows.
    @Test func theClientWaitsThroughKeepAlives() throws {
        let app = try FakeApp { _ in [#"{"v":1,"alive":true}"#, #"{"v":1,"alive":true}"#, #"{"v":1,"ok":{"deleted":1}}"#] }
        #expect(try FPClient(dir: app.dir, gate: nil).ask(FPRequest("delete", folder: "F", item: "a"), as: FPDeleted.self).get().deleted == 1)
    }

    @Test func theAppsErrorsComeBackAsTheyWere() throws {
        let app = try FakeApp { _ in [#"{"v":1,"err":{"kind":"anchor_expired","message":"list again"}}"#] }
        let got = FPClient(dir: app.dir, gate: nil).ask(FPRequest("changes", folder: "F"), as: FPChanges.self)
        #expect(got == .failure(FPFailure(.anchorExpired, "list again")))
    }

    @Test func noAppIsNotRunning() {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let got = FPClient(dir: dir, gate: nil).ask(FPRequest("hello", folder: ""), as: FPHello.self)
        #expect(got == .failure(FPFailure(.notRunning, "Seedwell isn't running.")))
    }

    /// The app is started when nothing listens, once, and the request waits for it.
    @Test func theAppIsStartedWhenItIsNotRunning() throws {
        let dir = try FakeApp.tempDir()
        let launched = Counter()
        let holder = Holder()
        let gate = FPLaunchGate(every: 30, wait: 5) {
            launched.add()
            holder.app = try? FakeApp(dir: dir) { _ in [#"{"v":1,"ok":{"app":"Seedwell 0.1.11"}}"#] }
        }
        let client = FPClient(dir: dir, gate: gate)
        #expect(try client.ask(FPRequest("hello", folder: ""), as: FPHello.self).get().app == "Seedwell 0.1.11")
        #expect(launched.n == 1)
        // A moment later it is not started again: the request fails at once.
        holder.app = nil
        #expect(client.ask(FPRequest("hello", folder: ""), as: FPHello.self) == .failure(FPFailure(.notRunning, "Seedwell isn't running.")))
        #expect(launched.n == 1)
    }

    @Test func aCancelledRequestEnds() throws {
        let app = try FakeApp(hold: true) { _ in [#"{"v":1,"progress":{"done":0,"total":5}}"#] }
        let got = FPClient(dir: app.dir, gate: nil).ask(FPRequest("fetch", folder: "F", item: "a"), as: FPFetched.self,
                                                        progress: { _, _ in }, opened: { c in
                                                            DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) { c.cancel() }
                                                        })
        #expect(got == .failure(FPFailure(.cancelled, "Cancelled.")))
    }

    /// The failure: **a fake app's thread answers another test's requests** (`aCancelledRequestEnds` got another fake's
    /// answer under load). A fake app dropped while its thread held a connection closed its listening socket under it;
    /// the next socket opened took that number (another fake app's listener), and the thread, back at `accept` once its
    /// connection ended, answered that fake's requests with its own lines. Here A is dropped while it holds a fetch, B
    /// opens (with A's old number, if it was freed) and holds a fetch of its own, A's fetch ends, and a request to B:
    /// never A's answer.
    @Test func aDroppedFakeAppNeverAnswersForAnother() throws {
        @Sendable func fake(_ name: String) throws -> FakeApp {
            let asked = Counter()
            return try FakeApp(hold: true) { _ in
                asked.add()
                return asked.n == 1 ? [#"{"v":1,"progress":{"done":0,"total":5}}"#] : [#"{"v":1,"ok":{"app":"\#(name)"}}"#]
            }
        }
        /// A fetch from the fake at `dir` on a thread of its own, held until its connection is cancelled; returns once
        /// the fake has answered its first line.
        func held(_ dir: URL) -> (FPConnection, Thread) {
            let conn = Holder2<FPConnection>(), answered = DispatchSemaphore(value: 0)
            let t = Thread {
                _ = FPClient(dir: dir, gate: nil).ask(FPRequest("fetch", folder: "F", item: "a"), as: FPFetched.self,
                                                      progress: { _, _ in answered.signal() }, opened: { conn.value = $0 })
            }
            t.start()
            _ = answered.wait(timeout: .now() + 20)
            return (conn.value!, t)
        }
        var a: FakeApp? = try fake("A")
        let (fetchA, _) = held(a!.dir)
        a = nil
        let b = try fake("B")
        let (fetchB, _) = held(b.dir)
        defer { fetchB.cancel() }
        // A's fetch ends: A's thread is done with its connection (and, before, went back to `accept`).
        fetchA.cancel()
        Thread.sleep(forTimeInterval: 0.3)
        var probe = FPClient(dir: b.dir, gate: nil)
        probe.readTimeout = 2
        if case .success(let hello) = probe.ask(FPRequest("hello", folder: ""), as: FPHello.self) {
            #expect(hello.app != "A", "A's thread answered B's request (B's socket took A's number: \(b.listener))")
        }
    }

    /// A container whose socket path is longer than a socket path may be: reached relative to the folder.
    @Test func aSocketInADeepFolder() throws {
        let deep = try FakeApp.tempDir().appendingPathComponent(String(repeating: "a", count: 60)).appendingPathComponent(String(repeating: "b", count: 60))
        try FileManager.default.createDirectory(at: deep, withIntermediateDirectories: true)
        let app = try FakeApp(dir: deep) { _ in [#"{"v":1,"ok":{"app":"deep"}}"#] }
        #expect(app.dir.appendingPathComponent("fp").path.utf8.count > 104)
        #expect(try FPClient(dir: deep, gate: nil).ask(FPRequest("hello", folder: ""), as: FPHello.self).get().app == "deep")
    }

    // MARK: The hub

    /// Fails if the Finder gets more than one entry: the host registers only the hub the core names (*Seedwell*),
    /// renames it when told, and asks the user to allow it once, when it is registered, never again per folder.
    @MainActor @Test func theHubIsTheOneDomainAndIsAskedForOnce() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        var asked = 0
        host.showSetup = { asked += 1 }
        let hub = core.syncHostHubDomain()
        #expect(hub.name.isEmpty, "no name of its own: the Finder shows the app's name alone")
        await host.reconcile([hub])
        #expect(await fake.domains == [FileProviderDomainState(id: hub.id, name: "", enabled: false)])
        #expect(host.disabled == [hub.id] && asked == 1, "a new domain starts switched off: the user is asked once")
        #expect(host.isOff("F"), "every on-demand folder's page says so")
        // A folder made on demand: no domain of its own, and nobody is asked again.
        var f = SyncTests.folder("Team", id: "F")
        f.onDemand = true
        await host.added(f)
        await host.reconcile([hub])
        let (adds, count) = (await fake.adds, await fake.domains.count)
        #expect(asked == 1 && adds == 1 && count == 1)
        // The user allowed it in System Settings.
        await fake.enable(hub.id)
        await host.refreshEnabled()
        #expect(host.disabled.isEmpty && !host.isOff("F"))
        host.stop()
    }

    /// A Mac on 0.1.20 has the hub named *Seedwell* ("Seedwell - Seedwell" in the Finder). Fails if the host removes
    /// and adds it to rename it (the system would drop what it has on disk and keep the new one off until the user
    /// allows it again), renames it before the system handed over its pending changes (macOS may move its folder in
    /// ~/Library/CloudStorage), asks the user when the hub stayed on, renames it again on the next report, or fails to
    /// ask when the rename left it switched off.
    @MainActor @Test func aHubNamedBeforeIsRenamedInPlace() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        var asked = 0
        host.showSetup = { asked += 1 }
        let hub = core.syncHostHubDomain()
        await fake.set([FileProviderDomainState(id: hub.id, name: "Seedwell", enabled: true)])
        await host.reconcile([hub])
        #expect(await fake.steps == ["wait \(hub.id)", "add \(hub.id)"], "handed over, then renamed in place")
        #expect(await fake.waited == ["\(hub.id)/root"])
        #expect(await fake.removals == 0)
        #expect(await fake.domains == [FileProviderDomainState(id: hub.id, name: "", enabled: true)])
        #expect(asked == 0 && host.disabled.isEmpty, "still allowed: nobody is asked")
        // Told again (a folder joined): the name is right now, nothing more is done to the domain.
        await host.reconcile([hub])
        #expect(await fake.adds == 1)
        // A rename macOS answers by switching the hub off: the user is asked to allow it again.
        let (core2, fake2) = try Self.host()
        let second = FileProviderHost(core: core2, domains: fake2)
        second.showSetup = { asked += 1 }
        await fake2.set([FileProviderDomainState(id: hub.id, name: "Seedwell", enabled: true)])
        await fake2.disableOnRename()
        await second.reconcile([hub])
        #expect(second.disabled == [hub.id] && asked == 1)
        host.stop()
        second.stop()
    }

    /// Fails if the migration from the per-folder domains removes one before the system handed over its pending
    /// changes, registers the hub before every old domain went, gives up the rest when one cannot be removed (the next
    /// start must go on), or runs again once it is done.
    @MainActor @Test func theMigrationMovesTheOldDomainsOverOnce() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        await fake.set([FileProviderDomainState(id: "F", name: "Team", enabled: true), FileProviderDomainState(id: "G", name: "Off", enabled: false),
                        FileProviderDomainState(id: "H", name: "Stuck", enabled: true)])
        await fake.failRemovals(of: ["H"])
        host.beginMigration()
        await host.reconcile([hub])
        // F's pending changes were handed over first; G was switched off (nothing pending); H could not go.
        #expect(await fake.waited == ["F/root", "H/root"])
        let steps = await fake.steps
        #expect(steps.prefix(2) == ["wait F", "remove F"], "\(steps)")
        #expect(await fake.domains.map(\.id).sorted() == ["H", hub.id])
        #expect(await fake.steps.last == "add \(hub.id)", "the hub comes after the old domains went")
        #expect(core.syncHostUnfinishedReleases().isEmpty, "every removal was noted done")
        // The next start goes on with what is left.
        await fake.failRemovals(of: [])
        let next = FileProviderHost(core: core, domains: fake)
        next.beginMigration()
        await next.reconcile([hub])
        #expect(await fake.domains.map(\.id) == [hub.id])
        // Done: never again, also for a domain that turns up later.
        await fake.set(await fake.domains + [FileProviderDomainState(id: "X", name: "Later", enabled: true)])
        let third = FileProviderHost(core: core, domains: fake)
        third.beginMigration()
        await third.reconcile([hub])
        #expect(await fake.domains.map(\.id).contains("X"))
        host.stop()
        next.stop()
        third.stop()
    }

    /// The core lets go of a folder: fails if the hub's pending changes below the folder are not handed over before
    /// the core's let-go, or if the hub goes with the folder. Without a hub: nothing to do.
    @MainActor @Test func releasingAFolderHandsOverFirstAndKeepsTheHub() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        #expect(await host.releaseDomain("F") == SyncHostRemoval(error: nil), "no hub: nothing to hand over")
        let lets = Steps()
        host.letGo = { f, visible in lets.add("let go \(f) \(visible ?? "-")"); return nil }
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        await fake.setVisible("/tmp/hub/Team")
        let r = await host.releaseDomain("F")
        #expect(r.error == nil)
        #expect(await fake.waited == ["\(hub.id)/\(core.syncHostHubItem(id: "F"))"])
        #expect(lets.all == ["let go F /tmp/hub/Team"])
        #expect(await fake.domains.map(\.id) == [hub.id], "the hub stays")
        host.stop()
    }

    /// Fails if a let-go that was refused goes ahead late: the core gives up (the test says when) while the system is
    /// still handing over, and the folder must stay in the hub, never let go of after the core said no.
    @MainActor @Test func aRemovalTheCoreGaveUpOnLeavesTheFolder() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        let lets = Steps()
        host.letGo = { f, _ in lets.add("let go \(f)"); return nil }
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        await fake.hold(.handOver)
        let cutoff = DispatchSemaphore(value: 0)
        let listener = FileProviderListener(host, waitForHost: { _ in _ = cutoff.wait(timeout: .now() + 30); return .timedOut })
        let call = Task { await Self.fromCoreThread { listener.removeDomain(folderId: "F") } }
        let began = await Self.within("the hand-over started") { await fake.hasStarted(.handOver) }
        cutoff.signal()
        #expect(await call.value.error == syncHostText(t: .noAnswer))
        await fake.finish(.handOver)
        guard began else { return host.stop() }
        // The late hand-over finishes; nothing is let go of.
        try await Task.sleep(nanoseconds: 200_000_000)
        #expect(lets.all.isEmpty, "nothing was let go of late")
        host.stop()
    }

    /// Fails if a folder stays out of the hub after the core gave up during its let-go: the core refused, the folder
    /// stays, so the let-go must be undone. The give-up happens while the let-go runs by construction: the fake holds
    /// the signal that follows it, and the test ends the core's wait only once it started.
    @MainActor @Test func aFolderLetGoOfAfterTheCoreGaveUpComesBack() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        let lets = Steps()
        host.letGo = { f, _ in lets.add("let go \(f)"); return nil }
        host.undoLetGo = { f in lets.add("undo \(f)") }
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        await fake.hold(.signal)
        let cutoff = DispatchSemaphore(value: 0)
        let listener = FileProviderListener(host, waitForHost: { _ in _ = cutoff.wait(timeout: .now() + 30); return .timedOut })
        let call = Task { await Self.fromCoreThread { listener.removeDomain(folderId: "F") } }
        let began = await Self.within("the let-go started") { await fake.hasStarted(.signal) }
        cutoff.signal()
        #expect(await call.value.error == syncHostText(t: .noAnswer))
        await fake.finish(.signal)
        guard began else { return host.stop() }
        _ = await Self.within("the let-go undone") { lets.all.contains("undo F") }
        #expect(lets.all == ["let go F", "undo F"])
        host.stop()
    }

    /// Fails if the core is told "no answer" for a folder already let go of: the core's wait ends just as the host
    /// finished (after its last look at the give-up, before its signal reached the core). The core must take the
    /// removal, not refuse it and leave a folder out of the hub that it keeps.
    @MainActor @Test func aGiveUpRacingTheFinishedLetGoTakesIt() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        let lets = Steps()
        host.letGo = { f, _ in lets.add("let go \(f)"); return nil }
        host.undoLetGo = { f in lets.add("undo \(f)") }
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        // The host signals first; the core's wait reports a timeout all the same (the two crossed).
        let listener = FileProviderListener(host, waitForHost: { done in _ = done.wait(timeout: .now() + 30); return .timedOut })
        let r = await Self.fromCoreThread { listener.removeDomain(folderId: "F") }
        #expect(r.error == nil, "the folder was let go of: the core removes or switches it")
        #expect(lets.all == ["let go F"], "not undone")
        host.stop()
    }

    /// Fails if a let-go that could not keep something lets the core remove or switch the folder anyway (the system would
    /// delete what was not kept): the removal is refused with the core's words, and the let-go is undone.
    @MainActor @Test func aLetGoThatCannotKeepAFileRefusesTheRemoval() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        let lets = Steps()
        host.letGo = { f, _ in
            lets.add("let go \(f)")
            throw CoreError.Failed(message: "Seedwell could not keep “late.txt”, so the folder stays as it is.")
        }
        host.undoLetGo = { f in lets.add("undo \(f)") }
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        let listener = FileProviderListener(host, waitForHost: { done in done.wait(timeout: .now() + 30) })
        let r = await Self.fromCoreThread { listener.removeDomain(folderId: "F") }
        #expect(r.error?.contains("late.txt") == true, "\(String(describing: r.error))")
        #expect(lets.all == ["let go F", "undo F"])
        host.stop()
    }

    /// Fails if a hand-over the system never ends (a stuck extension: `waitForChanges` ignores cancellation) holds the
    /// migration, and so the hub's registration, past the cap. Told by order, not by a clock: the fake holds the
    /// hand-over until the test ends it, so a hub registered while it is still held was registered because the cap
    /// ended the wait. (A 10 s bound ran out once while another suite held check.sh's one pool thread for seconds.)
    @MainActor @Test func aHandOverThatNeverEndsGivesUpAtTheCap() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        host.handOverWait = 50_000_000
        let hub = core.syncHostHubDomain()
        await fake.set([FileProviderDomainState(id: "F", name: "Team", enabled: true)])
        await fake.hold(.handOver)
        host.beginMigration()
        let registering = Task { @MainActor in await host.reconcile([hub]) }
        let done = await Self.within("the hub registered") { await fake.domains.contains { $0.id == hub.id } }
        #expect(await fake.addedWhileHeld == [hub.id], "the hub was registered only once the hand-over ended, not at the cap")
        await fake.finish(.handOver)
        await registering.value
        #expect(done)
        #expect(await fake.domains.map(\.id) == [hub.id], "the old domain went (keeping what is unsynced)")
        host.stop()
    }

    /// Fails if a folder made on demand elsewhere (the command line, an agent) never has its held files shown
    /// downloaded: the core tells the hub again, and each telling looks at what is on disk again.
    @MainActor @Test func heldFilesAreShownAgainWhenTheCoreTellsTheHubAgain() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        await host.reconcile([hub])
        _ = await Self.within("held files looked at") { await fake.materializedReads == 1 }
        await host.reconcile([hub])
        _ = await Self.within("looked at again") { await fake.materializedReads == 2 }
        #expect(await fake.materializedReads == 2)
        host.stop()
    }

    /// A domain the system refuses to add is tried again by itself, not only when the core's list changes.
    @MainActor @Test func aDomainTheSystemRefusesIsTriedAgain() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        host.addRetries = [20_000_000, 20_000_000, 20_000_000]
        let hub = core.syncHostHubDomain()
        await fake.failAdds(2)
        await host.reconcile([hub])
        for _ in 0..<50 {
            if await fake.domains.contains(where: { $0.id == hub.id }) { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        #expect(await fake.domains.map(\.id) == [hub.id])
        host.stop()
    }

    /// A new install on a macOS that refuses the hub's empty name. Fails if the hub is left unregistered (no entry in
    /// the Finder), if it is not registered under the core's fallback name, if the empty name is tried again in the same
    /// run (one refusal per report), or if the user is not asked to allow the hub.
    @MainActor @Test func aRefusedEmptyNameFallsBackOnce() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        var asked = 0
        host.showSetup = { asked += 1 }
        let hub = core.syncHostHubDomain()
        let fallback = core.syncHostDomainFallbackName()
        #expect(!fallback.isEmpty)
        // Refused for the name itself: the fallback at once.
        await fake.refuseEmptyNames(CocoaError(.fileWriteInvalidFileName))
        await host.reconcile([hub])
        #expect(await fake.steps == ["refused \(hub.id)", "add \(hub.id)"])
        #expect(await fake.domains == [FileProviderDomainState(id: hub.id, name: fallback, enabled: false)])
        #expect(asked == 1 && host.refusedEmpty == [hub.id])
        // Reported again (a folder joined) and allowed: the fallback name is what was asked for, so nothing is added.
        await fake.enable(hub.id)
        await host.reconcile([hub])
        await host.reconcile([hub])
        #expect(await fake.steps == ["refused \(hub.id)", "add \(hub.id)"])

        // Refused by every try, for no reason it names: the fallback after the last one, and the user asked.
        let (core2, fake2) = try Self.host()
        let second = FileProviderHost(core: core2, domains: fake2)
        second.showSetup = { asked += 1 }
        second.addRetries = [1_000_000, 1_000_000]
        await fake2.refuseEmptyNames(CocoaError(.fileWriteUnknown))
        await second.reconcile([hub])
        _ = await Self.within("the fallback registered") { await fake2.domains.contains { $0.id == hub.id } }
        #expect(await fake2.domains == [FileProviderDomainState(id: hub.id, name: fallback, enabled: false)])
        #expect(await fake2.steps == Array(repeating: "refused \(hub.id)", count: 3) + ["add \(hub.id)"])
        _ = await Self.within("asked to allow it") { asked == 2 }
        #expect(second.disabled == [hub.id])
        host.stop()
        second.stop()
    }

    /// The next launch after the fallback was used (macOS still refusing the empty name, the hub allowed). Fails if a
    /// later launch tries the empty name again, hands over (up to a minute) and adds, or asks the user again: the
    /// fallback chosen once is kept.
    @MainActor @Test func aLaterLaunchKeepsTheFallback() async throws {
        let (core, fake) = try Self.host()
        let hub = core.syncHostHubDomain()
        let first = FileProviderHost(core: core, domains: fake)
        await fake.refuseEmptyNames(CocoaError(.fileWriteInvalidFileName))
        await first.reconcile([hub])
        await fake.enable(hub.id)
        await first.refreshEnabled()
        first.stop()
        let before = await fake.steps
        let next = FileProviderHost(core: core, domains: fake)
        var asked = 0
        next.showSetup = { asked += 1 }
        for _ in 0..<2 { await next.reconcile([hub]) }
        let (steps, waited) = (await fake.steps, await fake.waited)
        #expect(steps == before && waited.isEmpty && asked == 0, "steps \(steps), hand-overs \(waited)")
        next.stop()
    }

    /// What counts as the system refusing a name: fails if an invalid name or argument is taken for a passing failure
    /// (the empty name would be tried a minute longer before the fallback), or a passing failure for a refusal.
    @Test func refusalsOfTheNameAreToldFromPassingFailures() {
        #expect(FileProviderHost.refusesName(CocoaError(.fileWriteInvalidFileName)))
        #expect(FileProviderHost.refusesName(POSIXError(.EINVAL)))
        #expect(FileProviderHost.refusesName(NSError(domain: "NSFileProviderErrorDomain", code: -1, userInfo: [NSLocalizedDescriptionKey: "Invalid displayName"])))
        #expect(FileProviderHost.refusesName(NSError(domain: "NSFileProviderErrorDomain", code: -1, userInfo: [NSDebugDescriptionErrorKey: "invalid argument"])))
        #expect(!FileProviderHost.refusesName(CocoaError(.fileWriteUnknown)))
        #expect(!FileProviderHost.refusesName(NSError(domain: "NSFileProviderErrorDomain", code: -2001)))
    }

    /// macOS reports the hub added with an empty name under another name. Fails if the host adds it again on each report
    /// (a hand-over and an add every time a folder joins, for nothing).
    @MainActor @Test func aNameReportedBackOtherwiseIsNotAddedAgain() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        await fake.readBackEmptyAs("Seedwell")
        await host.reconcile([hub])
        await fake.enable(hub.id)
        for _ in 0..<3 { await host.reconcile([hub]) }
        let (adds, waited) = (await fake.adds, await fake.waited)
        #expect(adds == 1 && waited.isEmpty, "\(adds) adds, hand-overs \(waited)")
        host.stop()
        // The next launch: a fresh host, the domain as macOS reports it. Fails if it hands over and adds again (a minute's
        // wait and maybe the user asked again, on every launch).
        let next = FileProviderHost(core: core, domains: fake)
        var asked = 0
        next.showSetup = { asked += 1 }
        for _ in 0..<2 { await next.reconcile([hub]) }
        let (adds2, waited2) = (await fake.adds, await fake.waited)
        #expect(adds2 == 1 && waited2.isEmpty && asked == 0, "\(adds2) adds, hand-overs \(waited2)")
        next.stop()
    }

    /// Reconciles run one at a time: a burst adds the hub once.
    @MainActor @Test func reconcilesRunInOrder() async throws {
        let (core, fake) = try Self.host()
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        let burst = (0..<5).map { _ in Task { @MainActor in await host.reconcile([hub]) } }
        for t in burst { await t.value }
        #expect(await fake.adds == 1)
        host.stop()
    }

    /// A full folder in the hub is a real folder (the user's decision, 2026-12-02): fails if its items are locked (an
    /// item with no capability to change it is made read only and immutable by fileproviderd, and the Finder's copy out
    /// then fails "you don't have permission"), if the Finder cannot move them to the Trash, if the system keeps a copy
    /// of a file whose original at the folder's place changed (it must let go of it, not download a second copy), or
    /// if the Finder offers to keep one on this Mac (it is here already).
    @Test func aFullFolderIsARealFolder() throws {
        let top = FPProviderItem(FPItem(id: "F:root", parent: "root", name: "Music", kind: "dir", caps: ["read", "write", "delete", "trash"], full: true))
        #expect(top.contentType == .folder && top.parentItemIdentifier == .rootContainer && top.symlinkTargetPath == nil)
        #expect(top.capabilities == [.allowsContentEnumerating, .allowsAddingSubItems, .allowsDeleting, .allowsTrashing])
        #expect(!top.capabilities.contains(.allowsRenaming) && !top.capabilities.contains(.allowsReparenting))
        let song = FPProviderItem(FPItem(id: "F:s", parent: "F:root", name: "song.mp3", kind: "file",
                                         caps: ["read", "write", "rename", "reparent", "delete", "trash"], full: true))
        #expect(song.capabilities == [.allowsReading, .allowsWriting, .allowsRenaming, .allowsReparenting, .allowsDeleting, .allowsTrashing])
        #expect(song.fileSystemFlags.contains(.userWritable))
        #expect(song.contentPolicy == .downloadLazilyAndEvictOnRemoteUpdate && top.contentPolicy == .downloadLazilyAndEvictOnRemoteUpdate)
        #expect(song.userInfo?["full"] as? Bool == true && song.userInfo?["keep"] as? Bool == false)
        // A read-only member's: read and delete, so never locked either.
        let ro = FPProviderItem(FPItem(id: "F:s", parent: "F:root", name: "song.mp3", kind: "file", caps: ["read", "delete", "trash"], full: true))
        #expect(!ro.capabilities.isEmpty && ro.capabilities != [.allowsReading])
        // An on-demand folder's item is none of that.
        let od = FPProviderItem(FPItem(id: "G:a", parent: "G:root", name: "a.txt", kind: "file", caps: ["read", "delete"]))
        #expect(od.contentPolicy == .inherited && od.userInfo?["full"] as? Bool == false && !od.capabilities.contains(.allowsTrashing))
        // A change answered without an item: it left the domain (trashed from its place), the system lets go of its copy.
        let gone = try Self.decoder().decode(FPModified.self, from: Data(#"{"item":null,"fetch_content":false,"conflict_copy":null}"#.utf8))
        #expect(gone.item == nil && !gone.fetchContent)
    }

    @Test func theNoticeIsTheCores() {
        let off = syncOnDemandNotice(enabled: false)
        #expect(off.title == "Allow Seedwell in the Finder" && off.button == "Open Settings")
        #expect(off.caption == "Folder Sync" && off.done == "Done" && !off.help.isEmpty)
        #expect(syncOnDemandNotice(enabled: true).button == nil)
        #expect(syncOnDemandOffLine().contains("System Settings"))
    }

    // MARK: The setup choice

    @Test func theAddModalChoosesFilesOnDemand() {
        var form = syncAddFormNew()
        #expect(!form.onDemand, "full unless chosen")
        form.onDemand = true
        #expect(syncOnDemandLabel() == "Files on demand")
        #expect(syncOnDemandNote(change: .join, placeShown: "").contains("until you open it"))
        #expect(syncOnDemandNote(change: .add, placeShown: "").contains("nothing is moved"))
    }

    @MainActor @Test func theEditModalSaysWhatASwitchDoes() async throws {
        let (core, _) = try Self.host()
        var folders: [SyncFolder] = []
        for _ in 0..<100 where folders.isEmpty {
            folders = core.syncSnapshot().folders
            if folders.isEmpty { try await Task.sleep(nanoseconds: 50_000_000) }
        }
        let f = try #require(folders.first)
        let m = SyncEditModel(core: core, id: f.id)
        #expect(!m.onDemand && m.onDemandNote == nil && !m.changed)
        m.onDemand = true
        #expect(m.changed && m.onDemandNote?.contains("nothing is moved") == true)
        // An on-demand folder switched back: everything is downloaded, into its place.
        _ = try await core.syncSetOnDemand(id: f.id, onDemand: true, path: nil)
        let back = SyncEditModel(core: core, id: f.id)
        #expect(back.onDemand && back.onDemandNote?.contains("Every file is listed") == true)
        back.onDemand = false
        #expect(back.onDemandNote?.contains("downloaded to this Mac again, into \(Notifier.abbreviate(f.path))") == true)
        #expect(syncPlaceLine(folder: core.syncSnapshot().folders.first { $0.id == f.id }!, pathShown: "x") == "In the Finder’s sidebar, under Locations")
    }

    /// A folder switched to on demand has its files here: they are asked for under the hub's identifiers, so the
    /// Finder shows them downloaded; what the system has on disk already, and what is online only, is not. Fails if a
    /// held file is asked for under its folder's own id (the hub would not know it) or not at all.
    @MainActor @Test func filesHeldHereAreShownDownloaded() async throws {
        let (core, fake) = try Self.host()
        var folders: [SyncFolder] = []
        for _ in 0..<100 where folders.isEmpty {
            folders = core.syncSnapshot().folders
            if folders.isEmpty { try await Task.sleep(nanoseconds: 50_000_000) }
        }
        let f = try await core.syncSetOnDemand(id: try #require(folders.first).id, onDemand: true, path: nil)
        // The server, in a temporary folder (no domain is registered: the domains are fake).
        let dir = try FakeApp.tempDir()
        defer { core.syncHostStop(); try? FileManager.default.removeItem(at: dir) }
        _ = try core.syncHostStart(dir: dir.path, listener: QuietListener(), mode: .hub)
        let host = FileProviderHost(core: core, domains: fake)
        let hub = core.syncHostHubDomain()
        await fake.set([FileProviderDomainState(id: hub.id, name: hub.name, enabled: true)])
        await fake.setOnDisk([core.syncHostHubItem(id: f.id), "\(f.id):m:notes.txt"])
        await host.reconcile([hub])
        for _ in 0..<100 {
            if await fake.requested.count >= 2 { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        // The mock's held files: plan.md (downloaded), draft.pages (only here); notes.txt is on disk already.
        #expect(Set(await fake.requested) == ["\(f.id):m:Projects/plan.md", "\(f.id):m:Projects/draft.pages"])
        // Once a run: checking again asks for nothing more.
        await host.refreshEnabled()
        try await Task.sleep(nanoseconds: 100_000_000)
        #expect(await fake.requested.count == 2)
        host.stop()
    }

    /// The hub through the core's server, as the extension asks: fails if a full folder is not a folder of its own (a
    /// link would be locked, and the Finder could not copy it out), or an on-demand folder's items are not under the
    /// hub's identifiers.
    @Test func theHubListsEveryFolder() async throws {
        let (core, _) = try Self.host()
        var folders: [SyncFolder] = []
        for _ in 0..<100 where folders.isEmpty {
            folders = core.syncSnapshot().folders
            if folders.isEmpty { try await Task.sleep(nanoseconds: 50_000_000) }
        }
        let f = try await core.syncSetOnDemand(id: try #require(folders.first).id, onDemand: true, path: nil)
        let dir = try FakeApp.tempDir()
        defer { core.syncHostStop(); try? FileManager.default.removeItem(at: dir) }
        _ = try core.syncHostStart(dir: dir.path, listener: QuietListener(), mode: .hub)
        let hub = core.syncHostHubDomain()
        var req = FPRequest("children", folder: hub.id, item: "root")
        req.limit = 500
        // The client blocks its thread until the core answers: never a thread of Swift's cooperative pool (check.sh
        // runs the tests with one; blocked here, the other tests' tasks stalled and a 10 s wait timed out).
        let top = try await offPool { [req] in try FPClient(dir: dir, gate: nil).ask(req, as: FPPage.self).get().items }
        #expect(top.count == core.syncSnapshot().folders.count)
        let od = try #require(top.first { $0.id == core.syncHostHubItem(id: f.id) })
        #expect(od.kind == "dir" && od.parent == "root")
        #expect(top.allSatisfy { $0.kind == "dir" && $0.id.hasSuffix(":root") }, "every folder is a folder: \(top)")
        let (hubId, odId) = (hub.id, od.id)
        let kids = try await offPool { try FPClient(dir: dir, gate: nil).ask(FPRequest("children", folder: hubId, item: odId), as: FPPage.self).get().items }
        #expect(!kids.isEmpty && kids.allSatisfy { $0.id.hasPrefix("\(f.id):") && $0.parent == od.id })
    }

    /// Waits until `ok` holds, polling, at most `seconds`: when it does not, an issue names `what` (no wait in a test
    /// is unbounded: a signal that never comes fails the test instead of hanging the run).
    @MainActor static func within(_ what: String, seconds: Double = 30, _ ok: () async -> Bool) async -> Bool {
        let end = Date().addingTimeInterval(seconds)
        while Date() < end {
            if await ok() { return true }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        Issue.record("timed out after \(Int(seconds)) s waiting for: \(what)")
        return false
    }

    /// Calls the listener as the core's server does: from a thread of its own. Never from a thread of Swift's
    /// cooperative pool: the call blocks its thread until the host answers, and the host's work (the main actor, the
    /// fake's actor) runs on that pool. CI's Mac has three such threads; three tests blocking one each hung the run.
    static func fromCoreThread(_ call: @escaping @Sendable () -> SyncHostRemoval) async -> SyncHostRemoval {
        await withCheckedContinuation { c in Thread { c.resume(returning: call()) }.start() }
    }

    static func host() throws -> (Core, FakeDomains) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("seedwell-fp-\(UUID().uuidString)").path
        let core = try Core(options: CoreOptions(configDir: dir, mock: true, allowLoopbackTrackers: false, forbiddenRoot: nil))
        return (core, FakeDomains())
    }
}

/// Runs blocking work on a thread of its own, never on a thread of Swift's cooperative pool: the socket client waiting
/// for the core, a core call that opens a state folder or draws pictures. check.sh runs the tests with one pool thread,
/// shared by every test running at once (CI's Mac has three), and the host's work in other tests (the fake's actor, its
/// detached calls) runs there: while one test blocks it, every other test's tasks stall. `chatImageLayoutSamples` held
/// it about 5 s in a debug build, and `aHandOverThatNeverEndsGivesUpAtTheCap`'s wait ran out meanwhile.
func offPool<T: Sendable>(_ work: @escaping @Sendable () throws -> T) async throws -> T {
    try await withCheckedThrowingContinuation { c in Thread { c.resume(with: Result { try work() }) }.start() }
}

/// `offPool` for work that cannot fail.
func offPool<T: Sendable>(_ work: @escaping @Sendable () -> T) async -> T {
    await withCheckedContinuation { c in Thread { c.resume(returning: work()) }.start() }
}

/// Domains in memory: added switched off, as macOS adds them.
actor FakeDomains: FileProviderDomains {
    private(set) var domains: [FileProviderDomainState] = []
    /// What happened, in order: `wait <id>`, `remove <id>`, `add <id>`.
    private(set) var steps: [String] = []

    func set(_ d: [FileProviderDomainState]) { domains = d }

    func enable(_ id: String) {
        for i in domains.indices where domains[i].id == id { domains[i].enabled = true }
    }

    func list() async throws -> [FileProviderDomainState] { domains }

    private(set) var adds = 0
    /// Hand-overs waited for: `<domain>/<item>`.
    private(set) var waited: [String] = []
    private var preserved: URL?
    func setPreserved(_ u: URL?) { preserved = u }
    func waitForChanges(id: String, below item: String) async throws {
        waited.append("\(id)/\(item)")
        steps.append("wait \(id)")
        await pass(.handOver)
    }

    /// The system's steps a test holds: a held step waits for `finish` (30 s at most), and `hasStarted` says when it
    /// began. All in the actor, so the step and the test meet in a fixed order whatever the scheduling.
    enum Step { case handOver, signal }
    private struct Gate {
        var held = false
        var started = false
        var waiting: CheckedContinuation<Void, Never>?
    }
    private var gates: [Step: Gate] = [:]
    func hold(_ step: Step) { gates[step, default: Gate()].held = true }
    func hasStarted(_ step: Step) -> Bool { gates[step]?.started == true }
    func finish(_ step: Step) {
        gates[step, default: Gate()].held = false
        gates[step]?.waiting?.resume()
        gates[step]?.waiting = nil
    }
    private func pass(_ step: Step) async {
        gates[step, default: Gate()].started = true
        guard gates[step]?.held == true else { return }
        // Let go after 30 s whatever the test does (one that failed before it said so).
        Task {
            try? await Task.sleep(nanoseconds: 30_000_000_000)
            self.finish(step)
        }
        await withCheckedContinuation { gates[step]?.waiting = $0 }
    }

    /// Domains added while a held hand-over had not ended (the host went on without it).
    private(set) var addedWhileHeld: [String] = []

    private var failing = 0
    func failAdds(_ n: Int) { failing = n }
    private var stuck: Set<String> = []
    func failRemovals(of ids: Set<String>) { stuck = ids }
    private(set) var removals = 0

    func add(id: String, name: String) async throws {
        if failing > 0 {
            failing -= 1
            throw CocoaError(.fileWriteUnknown)
        }
        if name.isEmpty, let refusal = emptyRefusal {
            steps.append("refused \(id)")
            throw refusal
        }
        adds += 1
        steps.append("add \(id)")
        if gates[.handOver]?.waiting != nil { addedWhileHeld.append(id) }
        await Task.yield()
        let name = name.isEmpty ? (emptyReadBack ?? name) : name
        if let i = domains.firstIndex(where: { $0.id == id }) {
            domains[i].name = name
            if offOnRename { domains[i].enabled = false }
        } else {
            domains.append(FileProviderDomainState(id: id, name: name, enabled: false))
        }
    }

    /// A rename switches the domain off (macOS never did so in a test of ours; the host must still cope).
    private var offOnRename = false
    func disableOnRename() { offOnRename = true }

    /// Every add with an empty name throws this (a system that refuses the hub's empty name; `refused <id>` in steps).
    private var emptyRefusal: Error?
    func refuseEmptyNames(_ e: Error?) { emptyRefusal = e }
    /// A domain added with an empty name is reported back under this name (a system that names it itself).
    private var emptyReadBack: String?
    func readBackEmptyAs(_ name: String) { emptyReadBack = name }

    func remove(id: String) async throws -> URL? {
        removals += 1
        steps.append("remove \(id)")
        if stuck.contains(id) { throw CocoaError(.fileWriteUnknown) }
        domains.removeAll { $0.id == id }
        defer { preserved = nil }
        return preserved
    }

    func signal(id: String) async throws { await pass(.signal) }

    /// Where the Finder shows the items (one path for all of them).
    private var visible: String?
    func setVisible(_ path: String?) { visible = path }
    func itemURL(id: String, item: String) async throws -> URL? { visible.map { URL(fileURLWithPath: $0) } }

    /// What the system has on disk, and what it was asked to download.
    var onDisk: [String] = []
    private(set) var requested: [String] = []
    func setOnDisk(_ ids: [String]) { onDisk = ids }
    private(set) var materializedReads = 0
    func materialized(id: String) async throws -> [String] {
        materializedReads += 1
        return onDisk
    }
    func requestDownload(id: String, item: String) async throws { requested.append(item) }

    /// What the host keeps across launches (a fresh host on the same fake is the next launch).
    private(set) var seen: [String: SeenDomainName] = [:]
    func seenNames() async -> [String: SeenDomainName] { seen }
    func setSeenNames(_ seen: [String: SeenDomainName]) async { self.seen = seen }
}

/// Steps recorded from any thread (the host's let-go runs off the main actor).
final class Steps: @unchecked Sendable {
    private let lock = NSLock()
    private var steps: [String] = []
    var all: [String] { lock.withLock { steps } }
    func add(_ s: String) { lock.withLock { steps.append(s) } }
}

/// A listener that hears nothing (a server started by a test).
final class QuietListener: SyncHostListener, @unchecked Sendable {
    func feedMoved(folderId: String) {}
    func domains(domains: [SyncHostDomain]) {}
    func verifyPeer(auditToken: Data) -> Bool { true }
    func removeDomain(folderId: String) -> SyncHostRemoval { SyncHostRemoval(error: nil) }
    func notice(title: String, text: String) {}
    func navPane(entry: SyncNavPane) {}
}

/// Only the app's own extension may use the socket.
@Suite(.timeLimit(.minutes(1))) struct PeerVerifierTests {
    @Test func theRequirementIsTheTeamsExtensionOrThisVeryOne() {
        #expect(PeerVerifier.requirementText(teamSigned: true, cdhash: nil)
            == #"identifier "io.github.kkollsga.Seedwell.FileProvider" and anchor apple generic and certificate leaf[subject.OU] = "6GND8Z2C7Z""#)
        #expect(PeerVerifier.requirementText(teamSigned: false, cdhash: Data([0xab, 0x01]))
            == #"identifier "io.github.kkollsga.Seedwell.FileProvider" and cdhash H"ab01""#)
        // Neither: nobody is served.
        #expect(PeerVerifier.requirementText(teamSigned: false, cdhash: nil) == nil)
    }

    @Test func anotherProcessIsRefused() {
        // The test runner: not the extension (and no extension in its bundle to pin).
        var token = audit_token_t()
        var count = mach_msg_type_number_t(MemoryLayout<audit_token_t>.size / MemoryLayout<natural_t>.size)
        let r = withUnsafeMutablePointer(to: &token) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { task_info(mach_task_self_, task_flavor_t(TASK_AUDIT_TOKEN), $0, &count) }
        }
        #expect(r == KERN_SUCCESS)
        let mine = withUnsafeBytes(of: &token) { Data($0) }
        // A real requirement (the team's extension), which the test runner does not satisfy.
        let v = PeerVerifier(text: PeerVerifier.requirementText(teamSigned: true, cdhash: nil))
        #expect(v.hasRequirement)
        #expect(!v.verify(mine))
        #expect(!v.verify(Data(count: 32)) && !v.verify(Data([1, 2, 3])))
        // Pinned to another build's cdhash: refused too.
        let pinned = PeerVerifier(text: PeerVerifier.requirementText(teamSigned: false, cdhash: Data(repeating: 0xab, count: 20)))
        #expect(pinned.hasRequirement && !pinned.verify(mine))
        // No requirement at all (no team, nothing to pin): nobody.
        #expect(!PeerVerifier(appBundle: URL(fileURLWithPath: "/nonexistent.app")).verify(mine))
    }
}

final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0
    var n: Int { lock.withLock { value } }
    func add() { lock.withLock { value += 1 } }
}

final class Holder: @unchecked Sendable {
    var app: FakeApp?
}

final class Holder2<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var held: T?
    var value: T? {
        get { lock.withLock { held } }
        set { lock.withLock { held = newValue } }
    }
}

/// The app's side of the socket, faked: each connection reads one request and writes the lines `answer` gives (and,
/// with `hold`, keeps the connection open until the client closes it).
final class FakeApp: @unchecked Sendable {
    let dir: URL
    /// The listening socket. Only the fake's thread closes it, once told to stop: closed from `deinit` while that thread
    /// still served a connection, its number went to the next socket opened (another test's fake app), and the thread,
    /// back at `accept`, answered that one's requests with its own lines.
    let listener: Int32
    private let stopped = Counter()

    static func tempDir() throws -> URL {
        // A short folder: /tmp, not the per-user temporary folder (its path is long already).
        let d = URL(fileURLWithPath: "/tmp/swfp-\(UUID().uuidString.prefix(8))")
        try FileManager.default.createDirectory(at: d, withIntermediateDirectories: true)
        return d
    }

    convenience init(hold: Bool = false, answer: @escaping @Sendable ([String: Any]) -> [String]) throws {
        try self.init(dir: try Self.tempDir(), hold: hold, answer: answer)
    }

    init(dir: URL, hold: Bool = false, answer: @escaping @Sendable ([String: Any]) -> [String]) throws {
        self.dir = dir
        let s = socket(AF_UNIX, SOCK_STREAM, 0)
        listener = s
        let stopped = stopped
        let path = dir.appendingPathComponent("fp").path
        unlink(path)
        @Sendable func bindName(_ name: String) -> Bool {
            var a = sockaddr_un()
            a.sun_family = sa_family_t(AF_UNIX)
            withUnsafeMutableBytes(of: &a.sun_path) { p in
                for (i, b) in name.utf8.enumerated() { p[i] = b }
            }
            return withUnsafePointer(to: &a) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(s, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } } == 0
        }
        // A long path is bound from a thread whose own working folder is the container, as the app does.
        let ok = path.utf8.count <= 103 ? bindName(path) : FPTestSupport.inFolder(dir.path) { bindName("fp") }
        guard ok, listen(s, 8) == 0 else { close(s); throw POSIXError(.EADDRINUSE) }
        Thread {
            defer { close(s) }
            while true {
                // A connection waiting, or a look at `stopped` every 50 ms.
                var p = pollfd(fd: s, events: Int16(POLLIN), revents: 0)
                let ready = poll(&p, 1, 50)
                if stopped.n > 0 { return }
                guard ready > 0 else { continue }
                let c = accept(s, nil, nil)
                if c < 0 { return }
                var line = [UInt8]()
                var b: UInt8 = 0
                while read(c, &b, 1) == 1, b != 10 { line.append(b) }
                let req = (try? JSONSerialization.jsonObject(with: Data(line))) as? [String: Any] ?? [:]
                for l in answer(req) {
                    let d = Array((l + "\n").utf8)
                    _ = d.withUnsafeBytes { write(c, $0.baseAddress, $0.count) }
                }
                if hold { while read(c, &b, 1) == 1 {} }
                close(c)
            }
        }.start()
    }

    deinit {
        stopped.add()
        unlink(dir.appendingPathComponent("fp").path)
    }
}

/// Binding by a name relative to a folder, from a thread of its own (the client's way, for the fake app).
enum FPTestSupport {
    static func inFolder(_ folder: String, _ body: @escaping @Sendable () -> Bool) -> Bool {
        typealias FChdir = @convention(c) (Int32) -> Int32
        guard let sym = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "pthread_fchdir_np") else { return false }
        let fchdir = unsafeBitCast(sym, to: FChdir.self)
        let dirfd = open(folder, O_RDONLY | O_DIRECTORY)
        defer { close(dirfd) }
        let done = DispatchSemaphore(value: 0)
        let result = Counter()
        Thread {
            if fchdir(dirfd) == 0, body() { result.add() }
            done.signal()
        }.start()
        done.wait()
        return result.n == 1
    }
}
