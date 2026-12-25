//! seedwell-ffi: the UniFFI surface between the Rust core and the Swift shell.
//!
//! The UI *pulls* a compact [`Snapshot`] (about once a second, only while something is visible)
//! and sends commands. The core pushes only rare events through [`CoreListener`]. Everything the
//! UI needs about transfers goes through the internal [`Backend`] trait: the real engine
//! (`seedwell_engine::Host`, in-process) in the app, a simulated library behind `--mock`. Settings,
//! rules and tracker profiles are read and written straight through `seedwell-state`, in both modes.

mod agent_requests;
mod app_commands;
mod app_place;
mod async_calls;
mod backend;
mod battery;
mod calls;
mod chat_dialogs;
mod chat_files;
mod chat_groups;
mod chat_images;
mod chat_markdown;
mod chat_page;
mod chat_sync_cards;
mod chat_text;
mod chooser;
mod content;
mod devices_text;
mod display;
mod favorite_editor;
mod favorites;
mod file_list;
mod files;
mod held;
mod host;
mod info_card;
mod library;
mod library_rows;
mod library_window;
mod links;
mod mail;
mod menu;
mod mock;
mod notify;
mod others;
mod play;
mod player;
mod power;
mod prompts;
mod quick_send;
mod real;
mod removal;
mod row_commands;
mod row_text;
mod rows;
mod rule_run;
mod settings;
mod settings_parse;
mod settings_rules;
mod settings_text;
mod settings_view;
mod settings_view_apply;
mod settings_view_host;
mod sidebar;
mod sources;
mod starting;
mod sync;
mod sync_host;
mod sync_menu;
mod sync_dialogs;
mod read_only_text;
mod sync_page;
mod sync_share;
mod sync_reach;
mod sync_rendezvous;
mod sync_removal;
mod sync_text;
mod tracker_folders;
mod tracker_log;
mod proxy_countries;
mod torrent_proxy;
mod tracker_page;
mod types;
#[cfg(test)]
mod ui_wait_tests;
mod ui_watch;
mod updates;

use std::path::PathBuf;
use std::sync::Arc;

pub use agent_requests::{AgentRequestAnswer, AgentRequestRow, AgentRequestsModel};
pub use app_commands::*;
pub use backend::{AttrRow, Backend, ShutdownInfo};
pub use chat_dialogs::*;
pub use chat_groups::{chat_group_failure_title, chat_group_icon_label, chat_new_group_dialog, chat_rename_group_dialog, ChatGroupIcon, SyncChatGroup};
pub use chat_sync_cards::*;
pub use chat_text::*;
pub use chooser::*;
pub use content::{content_icons, ContentIconChoice, ContentTag};
pub use display::RateDirection;
pub use favorite_editor::{FavoriteEditor, FavoriteEditorView, FavoriteEffect, FavoriteRemoval, FavoriteTarget};
pub use file_list::*;
pub use held::{CancelNote, CancelQuestion};
pub use host::{host_features_all, host_windows_all, HostFeature, HostWindow};
pub use info_card::*;
pub use library::*;
pub use library_rows::*;
pub use library_window::*;
pub use links::*;
pub use menu::*;
pub use notify::*;
pub use player::*;
pub use prompts::*;
pub use quick_send::*;
pub use removal::*;
pub use rule_run::{RuleRunPlan, RuleRunReport};
pub use updates::{EnvVar, InstallCommand, UpdateButton, Updates, UpdatesModel};
pub use row_commands::*;
pub use row_text::*;
pub use settings::*;
pub use settings_text::*;
pub use sidebar::*;
pub use starting::*;
pub use sync::*;
pub use sync_host::hub::SyncHostMode;
pub use sync_host::{SyncHostBatch, SyncHostDomain, SyncHostFolderState, SyncHostListener, SyncHostNotice, SyncHostRemoval, SyncHostText};
pub use sync_menu::*;
pub use sync_dialogs::*;
pub use sync_page::*;
pub use sync_reach::{SyncReach, SyncReachAction, SyncReachModel, SyncReachNotice};
pub use sync_share::*;
pub use sync_rendezvous::{RendezvousState, RendezvousView};
pub use sync_text::*;
pub use torrent_proxy::{ProxyCountry, ProxyIcon, ProxyKind, ProxyModel, ProxyPaste, ProxyWindowModel};
pub use tracker_page::*;
pub use types::*;
pub use ui_watch::*;


uniffi::setup_scaffolding!();

/// Blocks of 128 KiB and more are mapped and unmapped directly, so the buffers of a start-up burst
/// (hash scratch, piece buffers, grown tables) do not stay resident in the system allocator next to
/// the small long-lived records: about 3.5 MB less footprint for a seeder (`seedwell_storage::MappedAlloc`).
#[global_allocator]
static ALLOC: seedwell_storage::MappedAlloc = seedwell_storage::MappedAlloc;

/// How to start the core.
#[derive(Clone, Debug, uniffi::Record)]
pub struct CoreOptions {
    /// The state directory (`config.toml`, `state.redb`, `control.sock`, ...).
    pub config_dir: String,
    /// The simulated library instead of the engine (design work, snapshot renderer).
    pub mock: bool,
    /// QA only: allow trackers on loopback (a local mock tracker). Never set by the app itself.
    pub allow_loopback_trackers: bool,
    /// Isolated runs (QA): refuse to start when the state folder or any folder in `config.toml`
    /// (download, incomplete, watch, archive, categories) lies inside this path (the real home: `~` on the Mac, the
    /// user profile on Windows), a temporary folder excepted. Set, it also makes the run's Trash `Trash` in its state
    /// folder, never the user's.
    pub forbidden_root: Option<String>,
}

/// What a shutdown achieved.
#[derive(Clone, Copy, Debug, uniffi::Record)]
pub struct ShutdownSummary {
    pub confirmed: u32,
    pub abandoned: u32,
    /// False when the wait ran out before the engine was done.
    pub finished: bool,
}

/// The core's log in `<state>/logs/`: its standard error, when the app's goes nowhere ([`Core::new`]).
pub const CORE_LOG: &str = "core.log";

/// The one object the shell talks to.
#[derive(uniffi::Object)]
pub struct Core {
    backend: Arc<dyn Backend>,
    settings: Arc<SettingsStore>,
    dir: PathBuf,
    /// An isolated (test) run (`forbidden_root` set): it reaches no real tracker and no real update server.
    isolated: bool,
    /// "On battery" (SPEC §8.4), fed by `power_changed` and by changes of `config.toml`.
    battery: Arc<battery::Battery>,
    /// Where the control server finds the updater (`update.*`), once the host has made one.
    builds: seedwell_control::BuildsSlot,
    /// The File Provider extension's server, while the app runs it (`sync_host_start`).
    #[cfg(unix)]
    host: std::sync::Mutex<Option<sync_host::Server>>,
    /// The in-process host of on-demand folders (Windows' Cloud Files), while the app runs it (`sync_host_attach`).
    host_attached: std::sync::Mutex<Option<sync_host::Attached>>,
    /// The user's commands to the engine, run one after another in the order they came (`async_calls`).
    commands: calls::Lane,
    /// The user's changes to folder sync and chat settings (a channel muted then unmuted, a port, the rendezvous), one
    /// after another in the order they came, apart from the engine's commands (`async_calls`).
    sync_commands: calls::Lane,
    /// Reads a host makes while it draws, never waiting for a busy engine (`async_calls::Polls`).
    polls: async_calls::Polls,
    /// What Settings shows of this computer's agent tools, as found last (`settings_view_host`).
    host_facts: settings_view_host::HostFacts,
    /// The torrent proxy's key state and last action (`torrent_proxy`).
    proxy: torrent_proxy::ProxyCell,
}

impl Core {
    /// Saves the update preferences (`[updates]`) as `change` sets them, on `config.toml` as it is now: every other
    /// setting keeps the file's value (a speed limit an agent set meanwhile). The engine applies the file within seconds.
    pub(crate) fn save_updates(&self, change: impl FnOnce(&mut seedwell_state::config::Updates)) -> Result<(), CoreError> {
        self.settings.save_updates(change)?;
        self.backend.settings_saved();
        Ok(())
    }

    /// Opens the state and starts the engine (or the mock), and folder sync with its keys in `vault`
    /// (`None`: a 0600 file in the state folder).
    fn open(options: CoreOptions, vault: Option<Arc<dyn SecretVault>>) -> Result<Arc<Self>, CoreError> {
        let dir = PathBuf::from(&options.config_dir);
        // What the core says on standard error (every crate's `eprintln!`, a panic) goes to `<state>/logs/core.log`
        // when it would go nowhere: a Windows app has no console, a Mac app started from the Finder writes to
        // /dev/null. A terminal or a test run keeps it.
        let log = dir.join("logs").join(CORE_LOG);
        match seedwell_platform::proc::stderr_to_log(&log) {
            Ok(true) => {
                let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                eprintln!("seedwell: {} Seedwell {} started (process {})", seedwell_devlog::iso_time(ms), env!("CARGO_PKG_VERSION"), std::process::id());
            }
            Ok(false) => {}
            Err(e) => eprintln!("seedwell: standard error could not go to {}: {e}", log.display()),
        }
        // The app's updater registers once the host starts it (`Updates::new`), a moment after the socket answers.
        let builds = seedwell_control::BuildsSlot::expected();
        let proxy_slot = seedwell_control::ProxySlot::new();
        let backend: Arc<dyn Backend> = if options.mock {
            let _ = std::fs::create_dir_all(&dir);
            mock::MockBackend::start(options.config_dir.clone())
        } else {
            real::RealBackend::start(real::StartOptions {
                socket: dir.join("control.sock"),
                dir: dir.clone(),
                allow_loopback_trackers: options.allow_loopback_trackers,
                forbidden_root: options.forbidden_root.clone().map(PathBuf::from),
                secret_vault: vault,
                builds: builds.clone(),
                proxy: proxy_slot.clone(),
            })?
        };
        // The Play entries of the first menu need the players: looked up now, in the background.
        player::look_up_players();
        // One settings store for the core and the battery rule (it keeps what it read while the file stays the same).
        let settings = Arc::new(SettingsStore::new(&dir));
        let battery = Arc::new(battery::Battery::new(backend.clone(), settings.clone()));
        let isolated = options.forbidden_root.is_some();
        let core = Arc::new(Self {
            backend,
            settings,
            dir,
            isolated,
            battery,
            builds,
            #[cfg(unix)]
            host: std::sync::Mutex::new(None),
            host_attached: std::sync::Mutex::new(None),
            commands: calls::Lane::new("seedwell-commands"),
            sync_commands: calls::Lane::new("seedwell-sync-commands"),
            polls: async_calls::Polls::default(),
            host_facts: Default::default(),
            proxy: Default::default(),
        });
        // Whether a torrent proxy key is installed: read here, once, so the icon's poll never waits for the Keychain.
        core.proxy_has_key();
        // `seedwell proxy` takes the same calls as Settings' proxy box.
        proxy_slot.set(Arc::new(torrent_proxy::ControlHook(Arc::downgrade(&core))));
        Ok(core)
    }

}

impl Core {
    /// Lifetime totals of one tracker; call when its header is shown, not every second.
    pub fn tracker_stats(&self, tracker_id: String) -> TrackerStats {
        self.backend.tracker_stats(&tracker_id)
    }

    /// Daily up/down buckets for the last `days` days, oldest first.
    pub fn tracker_daily(&self, tracker_id: String, days: u32) -> Vec<DailyStat> {
        self.backend.tracker_daily(&tracker_id, days)
    }

    /// The real announce URL of one tracker line of Get Info, passkey included: for "Copy URL" only.
    pub fn tracker_url(&self, id: String, index: u32) -> Result<String, CoreError> {
        self.backend.tracker_url(&id, index)
    }

    /// Adds a magnet link, `.torrent` file path or http(s) URL.
    pub fn add_source(&self, source: String) -> Result<String, CoreError> {
        // A path to a file that is not there (or cannot be read) is said as such, before the backend
        // would call it "not a .torrent file".
        if let Some(e) = sources::file_problem(&source) {
            return Err(e);
        }
        self.backend.add_source(&source)
    }

    pub fn pause(&self, ids: Vec<String>) {
        self.backend.pause(&ids);
    }

    pub fn resume(&self, ids: Vec<String>) {
        self.backend.resume(&ids);
    }

    pub fn move_to_top(&self, id: String) {
        self.backend.move_to_top(&id);
    }

    pub fn remove(&self, ids: Vec<String>, delete_files: bool) {
        self.backend.remove(&ids, delete_files);
    }

    pub fn set_priority(&self, ids: Vec<String>, priority: Priority) {
        self.backend.set_priority(&ids, priority);
    }

    pub fn set_category(&self, ids: Vec<String>, category: Category) {
        self.backend.set_category(&ids, category);
    }

    pub fn set_seeding_goal(&self, ids: Vec<String>, goal: SeedingGoal) {
        self.backend.set_seeding_goal(&ids, goal);
    }

    /// Forces a rule (by id) on torrents; `None` lets the rules decide again.
    pub fn set_rule(&self, ids: Vec<String>, rule: Option<String>) {
        self.backend.set_rule(&ids, rule);
    }

    /// Re-verifies the files of the torrents.
    pub fn verify(&self, ids: Vec<String>) {
        self.backend.verify(&ids);
    }

    /// "Ask Tracker Again": a manual re-announce. Seedwell's own backoff never delays it; the tracker's
    /// minimum interval does.
    pub fn ask_tracker_again(&self, ids: Vec<String>) -> AskAgainOutcome {
        self.backend.ask_tracker_again(&ids, false)
    }

    /// "Announce anyway": also past the tracker's minimum interval (one per tracker per 5 minutes).
    pub fn announce_anyway(&self, ids: Vec<String>) -> AskAgainOutcome {
        self.backend.ask_tracker_again(&ids, true)
    }

    /// Stops sharing (pauses a seeding torrent).
    pub fn stop_sharing(&self, ids: Vec<String>) {
        self.backend.pause(&ids);
    }

    pub fn pause_all(&self) {
        self.backend.pause_all();
    }

    pub fn resume_all(&self) {
        self.backend.resume_all();
    }

    /// Forgets the Recent list (the finished torrents keep seeding).
    pub fn clear_recent(&self) {
        self.backend.clear_recent();
    }

    /// Global limits in bytes/s; `None` is unlimited.
    pub fn set_limits(&self, down: Option<u64>, up: Option<u64>) {
        self.backend.set_limits(down, up);
    }

    /// The user's Limit Speed toggle (⌥⌘L). Kept in `config.toml` like the CLI's, so a later change of
    /// any setting (the engine applies the whole file again) and the next start keep it.
    pub fn set_alt_speed(&self, on: bool) {
        self.backend.set_alt_speed(on);
        let _ = self.settings.save_alt_speed(on);
    }

    /// Validates and saves the fields of `settings` that differ from `base` (what the host read or last saved, and
    /// edited into `settings`): a field the host did not change keeps the file's value, so a change made meanwhile
    /// elsewhere (the menu's speed limit, an agent's `settings set`) is kept. The engine applies the file within
    /// seconds. Hosts call it off their UI thread (`settings_save_since_async`), in order with their other commands.
    pub fn settings_save_since(&self, base: AppSettings, settings: AppSettings) -> Result<(), CoreError> {
        self.settings.save_settings_since(&base, &settings)?;
        self.backend.settings_saved();
        self.battery.settings_changed();
        Ok(())
    }

    /// Validates and saves the whole rule list; returns it with ids filled in.
    pub fn rules_save(&self, doc: RulesDoc) -> Result<RulesDoc, CoreError> {
        let saved = self.settings.save_rules(&doc)?;
        self.backend.settings_saved();
        Ok(saved)
    }

    /// Run on Existing (Settings › Rules): what running the saved entry `rule_id` would do to the torrents already
    /// here, for the question before it runs. Plans the moves without moving anything (the engine reads each stored
    /// `.torrent` once: slow with many torrents, so hosts call `rule_run_plan` off their UI thread).
    pub fn rule_run_plan(&self, rule_id: String) -> rule_run::RuleRunPlan {
        let set = self.settings.load_rules_set();
        let title = match set.target(&rule_id) {
            Some(seedwell_state::rules::RuleTarget::Rule(id)) => set.get(&id).map(|r| r.name.clone()).unwrap_or(id),
            Some(seedwell_state::rules::RuleTarget::Content(id)) => set.content_group(&id).map(|r| r.name.clone()).unwrap_or(id),
            Some(seedwell_state::rules::RuleTarget::Default) => "Default".into(),
            Some(seedwell_state::rules::RuleTarget::Category(c)) => category_label(settings::category_to_ffi(c)),
            None => rule_id.clone(),
        };
        let profiles = self.settings.load_profiles_set();
        let rows = self.backend.torrent_attrs();
        rule_run::plan(&set, &profiles, &rows, &self.backend.location_moves(), &rule_id, &title)
    }

    /// Runs a plan of [`Core::rule_run_plan`] the user agreed to: its moves are queued (one after the other, seeding
    /// goes on; the rows show "Moving… 42%" and a failed move leaves the torrent seeding where it was), its torrents
    /// set by hand follow their rules again. Says what was done and what was not, with the reasons. Returns once
    /// queued, not when the moves end.
    pub fn rule_run(&self, plan: rule_run::RuleRunPlan) -> rule_run::RuleRunReport {
        let moved = if plan.move_ids.is_empty() { MoveResult { queued: 0, refused: Vec::new() } } else { self.backend.move_torrents(&plan.move_ids) };
        if !plan.follow_goal_ids.is_empty() {
            self.backend.follow_rules(&plan.follow_goal_ids, true, false);
        }
        if !plan.follow_priority_ids.is_empty() {
            self.backend.follow_rules(&plan.follow_priority_ids, false, true);
        }
        rule_run::report(&plan, &moved)
    }

    /// Validates and saves the whole list; returns it with ids filled in.
    pub fn profiles_save(&self, profiles: Vec<ProfileRecord>) -> Result<Vec<ProfileRecord>, CoreError> {
        let saved = self.settings.save_profiles(&profiles)?;
        self.backend.settings_saved();
        Ok(saved)
    }

    /// Incomplete/finished pairs on different disks (the orange warning of SPEC §7A.4), for the
    /// saved settings. Cheap: a few `stat` calls.
    pub fn volume_warnings(&self) -> Vec<VolumeWarning> {
        settings::volume_warnings(&self.settings.config())
    }

    /// The different-disk warnings of a favorite's own folders, from the editor's draft.
    pub fn tracker_volume_warnings(&self, profile: ProfileRecord) -> Vec<VolumeWarning> {
        settings::tracker_volume_warnings(&self.settings.config(), &profile)
    }

    /// The torrents a change of locations leaves elsewhere than the settings say (nothing moves).
    pub fn location_moves(&self) -> MoveProposalInfo {
        self.backend.location_moves()
    }

    /// Moves torrents to where the settings say they belong; they move one after the other,
    /// seeding goes on, rows show "Moving… 42%".
    pub fn move_torrents(&self, ids: Vec<String>) -> MoveResult {
        self.backend.move_torrents(&ids)
    }

    /// "Move to…": below `path`, pinned there.
    pub fn move_to(&self, ids: Vec<String>, path: String) -> Result<MoveResult, CoreError> {
        self.backend.move_to(&ids, &settings::expand_home(&path))
    }

    pub fn cancel_moves(&self, ids: Vec<String>) {
        self.backend.cancel_moves(&ids);
    }

    /// The chooser of a torrent that waits for a choice (or, with `reopen`, of a running one:
    /// Get Info ▸ Files).
    pub fn choice(&self, id: String, reopen: bool) -> Result<ChoiceInfo, CoreError> {
        self.backend.choice(&id, reopen)
    }

    /// Answers a chooser: one flag per torrent file index (`true` = download). A held torrent
    /// starts; a running one changes which files it wants.
    pub fn confirm_choice(&self, id: String, files: Vec<bool>) -> Result<(), CoreError> {
        self.backend.confirm_choice(&id, &files)
    }

    /// Start on a torrent that waits for a choice, with nothing ticked by the user (a row's Start, the menu's): it
    /// downloads what [`held::choice_default_files`] says, everything but the Extras.
    pub fn confirm_choice_default(&self, id: String) -> Result<(), CoreError> {
        let info = self.backend.choice(&id, false)?;
        // A torrent that does not fit has nothing ticked by default: say why.
        if let Some(free) = info.free_bytes.filter(|_| held::too_big(&info)) {
            return Err(CoreError::Failed { message: seedwell_engine::not_enough_space_text(free) });
        }
        self.backend.confirm_choice(&id, &held::choice_default_files(&info))
    }

    /// Stops the countdown of a torrent that waits to start (SPEC §7A.7). It stays held and silent.
    pub fn pending_pause(&self, id: String) -> Result<(), CoreError> {
        self.backend.pending_act(&id, backend::PendingAct::Pause).map(|_| ())
    }

    /// Runs a stopped countdown again (at least 3 s are left).
    pub fn pending_resume(&self, id: String) -> Result<(), CoreError> {
        self.backend.pending_act(&id, backend::PendingAct::Resume).map(|_| ())
    }

    /// Starts a waiting torrent now.
    pub fn pending_start_now(&self, id: String) -> Result<(), CoreError> {
        self.backend.pending_act(&id, backend::PendingAct::StartNow).map(|_| ())
    }

    /// "Choose Files…": cancels the countdown and keeps the torrent held. `true`: the chooser can
    /// open now. `false`: a magnet link, whose metadata is fetched first; the chooser follows as a
    /// needs-choice event.
    pub fn pending_choose(&self, id: String) -> Result<bool, CoreError> {
        self.backend.pending_act(&id, backend::PendingAct::Choose)
    }

    /// Cancels a held torrent: it is removed and nothing was ever written.
    pub fn cancel_choice(&self, id: String) -> Result<(), CoreError> {
        self.backend.cancel_choice(&id)
    }

    /// Starts a read-only per-file availability probe for `id` (typically a held chooser torrent)
    /// without downloading pieces or creating files on disk. Returns immediately; poll
    /// [`Self::availability_probe`] until `state == Done`.
    pub fn probe_availability(&self, id: String) -> Result<AvailabilityProbeInfo, CoreError> {
        self.backend.probe_availability(&id)
    }

    /// Current status of any read-only availability probe started by [`Self::probe_availability`].
    pub fn availability_probe(&self, id: String) -> Result<AvailabilityProbeInfo, CoreError> {
        self.backend.availability_probe(&id)
    }

    /// Cancel on a held torrent (SPEC 7A.6), the whole of it: the torrent is removed (one in its countdown, which the
    /// engine does not cancel, is removed without its files) and, unless `keep_file` (⇧-Cancel), the `.torrent` file it
    /// came from goes to the Trash. A file that cannot be moved never stops the removal: the note says so, for a quiet
    /// notification. `None`: nothing to say. Blocks briefly (the removal and a file move).
    pub fn cancel_held(&self, id: String, keep_file: bool) -> Option<CancelNote> {
        held::cancel_held(&*self.backend, &id, keep_file)
    }

    /// The `.torrent` file a torrent that waits for a decision came from, if it still lies where Seedwell
    /// left it: read now, and only returned when it is a regular `.torrent` file (not a link) with this
    /// torrent's info-hash (`cancel_held` reads it itself, before the cancel). `None` for magnet links,
    /// web addresses, and files that are gone or changed.
    pub fn held_source_file(&self, id: String) -> Option<String> {
        self.backend.held_source(&id)
    }

    /// Whether `held_source_file` has a file to offer, without reading it (cheap, for a button's label).
    pub fn has_held_source_file(&self, id: String) -> bool {
        self.backend.has_held_source(&id)
    }

    /// `.torrent` files that were in a watch folder before it joined the list; the app may offer
    /// to add them once. Empty for an unknown folder.
    pub fn watch_backlog(&self, folder: String) -> Vec<String> {
        self.backend.watch_backlog(&settings::expand_home(&folder))
    }

    /// The files of a torrent, for the Play entries (video files, whether they are selected, how far
    /// they are). Padding files are left out.
    pub fn files(&self, id: String) -> Result<Vec<TorrentFile>, CoreError> {
        self.backend.files(&id)
    }

    /// Sets the priority of the listed files (indices from `files`). Skip stops downloading and
    /// seeding a file; nothing is deleted from disk. One call changes any number of files.
    pub fn set_file_priorities(&self, id: String, changes: Vec<FilePriorityChange>) -> Result<(), CoreError> {
        self.backend.set_file_priorities(&id, &changes)
    }

    /// Deletes every skipped (`Skip`) file of a torrent from disk (preserving shared boundary piece data
    /// in `.seedwell-partial` so adjacent wanted files stay verified and seedable).
    pub fn clear_skipped_files(&self, id: String) -> Result<u32, CoreError> {
        self.backend.clear_skipped_files(&id)
    }

    /// A local URL to play a downloading file in the user's own player. Finished files do not need
    /// it (the app opens the file itself; `complete` says it finished meanwhile). A
    /// skipped file is selected for download first. Errors carry a plain sentence for the user.
    pub fn stream_url(&self, torrent_id: String, file_index: u32) -> Result<StreamInfo, CoreError> {
        self.backend.stream_url(&torrent_id, file_index)
    }

    /// Deletes the tracker log. The setting is untouched.
    pub fn tracker_log_clear(&self) {
        self.backend.tracker_log_clear(&self.dir.join("logs"));
    }
}

#[uniffi::export]
impl Core {
    /// Opens (or creates) the state in `options.config_dir` and starts the engine.
    #[uniffi::constructor]
    pub fn new(options: CoreOptions) -> Result<Arc<Self>, CoreError> {
        Self::open(options, None)
    }

    /// Cheap; the shell calls it about once a second while something is visible. It carries the agents' requests
    /// waiting for the user too (the icon's dot), read from the same list as [`Core::agent_requests`].
    pub fn snapshot(&self) -> Snapshot {
        let mut s = self.backend.snapshot();
        let requests = self.backend.agent_requests();
        s.agent_requests = u32::try_from(requests.len()).unwrap_or(u32::MAX);
        s.agent_requests_expire_ms = requests.iter().map(|e| e.expires_ms).min();
        s
    }

    /// Registers the event listener, replacing any previous one.
    pub fn set_listener(&self, listener: Arc<dyn CoreListener>) {
        self.backend.set_listener(Arc::new(battery::Listener { inner: listener, battery: self.battery.clone() }));
    }

    /// The power source: `true` on battery. The host reports it at start and whenever it changes (macOS:
    /// IOPS; Windows: `GetSystemPowerStatus` and `WM_POWERBROADCAST`); repeating the same report does
    /// nothing. The "On battery" setting decides what follows: nothing, the app's own Limit Speed, or
    /// pausing the downloads until AC power is back (SPEC §8.4).
    pub fn power_changed(&self, on_battery: bool) {
        self.battery.power_changed(on_battery);
    }

    /// Finished torrents (the Sharing view), filtered and paged.
    pub fn sharing_rows(&self, query: RowQuery) -> Vec<TransferRow> {
        self.backend.rows(&query)
    }

    /// The sidebar tracker id of a transfer, hidden or not (notifications of hidden trackers are held back).
    pub fn tracker_of(&self, id: String) -> Option<String> {
        self.backend.tracker_of(&id)
    }

    /// Sizes of the Sharing groups, optionally within one tracker and matching a search text.
    pub fn sharing_counts(&self, tracker_id: Option<String>, category: Option<Category>, text: String) -> SharingCounts {
        self.backend.sharing_counts(tracker_id.as_deref(), category, &text)
    }

    /// Details for the Get Info popover and a context menu's checkmarks. Never waits for a busy engine: read within a
    /// few milliseconds, or as last read (an error when it has not been read yet). A Get Info card reads its own
    /// (`GetInfoCard`).
    pub fn info(&self, id: String) -> Result<TorrentInfo, CoreError> {
        self.info_now(&id)
    }

    /// A magnet link without any passkey (SPEC §7B.4).
    pub fn magnet_link(&self, id: String) -> Result<String, CoreError> {
        self.backend.magnet_link(&id)
    }

    // ---------------------------------------------------------------- settings

    /// A Settings window's edits not saved yet (`mine`, edited from `base`) on the settings read anew (`onto`, after
    /// the file changed elsewhere): what the window shows next, each field the user changed kept and every other as
    /// read anew. Reads nothing; cannot fail.
    pub fn settings_rebase(&self, base: AppSettings, mine: AppSettings, onto: AppSettings) -> AppSettings {
        settings::merge_settings(&mine, &base, &onto)
    }

    /// Every setting the Settings window edits.
    pub fn settings_load(&self) -> AppSettings {
        self.settings.load_settings()
    }

    /// Problems in the settings files, one sentence each, for the host to show (Settings, a
    /// notice at start). A bad value in `config.toml` costs only itself: the line names the key,
    /// the bad value and what is used instead and why ("config.toml: folders.torrent_after_add:
    /// \"keep\" is not a valid value (…); \"leave\", which leaves your files alone, is used until
    /// it is fixed"; or the last good value from the backup, or the default).
    /// Empty when the files are fine. Also why the folder and channel keys are not in the system's vault, when it
    /// failed (Windows: DPAPI; they stay in the plain file, nothing is lost).
    pub fn settings_problems(&self) -> Vec<String> {
        let mut out = self.settings.load_notes();
        out.extend(self.backend.sync().secrets_problem());
        out
    }

    /// Ordered rules and the Default rule.
    pub fn rules_load(&self) -> RulesDoc {
        self.settings.load_rules()
    }

    /// Dry run of saving `doc`: how many torrents the entry `rule_id` governs (a rule's or a content group's id,
    /// `"*"` = the Default rule, `type.<category>` = a content type of Folders by content, `""` = the rule that was
    /// appended last and has no id yet) ("affects 44 torrents"), the first 50 of them by name with what else decides
    /// for them, and how many would change their goal, priority or limit.
    ///
    /// Promise: hosts call it off their UI thread (the Mac app through `CoreCalls.run`; Windows' Rules tab moves there
    /// too): it reads `rules.toml` and `trackers.toml`, and a read of a file just written can wait for the virus
    /// scanner (462 ms on a Windows runner, 290 ms on a PC under a full test run). It reads each once (not once per
    /// step: a file that was just written is not kept by the settings cache for 2 s), the library through the bounded
    /// read (`UI_WAIT`, the last read when the engine is busy), and does one pass over the torrents with each name and
    /// term keyed once. It waits for no lock of folder sync, so it answers within a moment even while folder sync saves
    /// or holds its core.
    pub fn rule_preview(&self, doc: RulesDoc, rule_id: String) -> RulePreview {
        let before = self.settings.load_rules_set();
        let after = self.settings.build_rules_on(before.clone(), &doc);
        let profiles = self.settings.load_profiles_set();
        rule_run::preview(&before, &after, &profiles, &self.backend.torrent_attrs(), &rule_id, goal_change_note)
    }

    /// How many torrents each entry of Settings › Rules governs, for its list: every rule, the Default rule (`*`),
    /// every content group and every content type (`type.tv`), in one call (the host's list asks for them all at once).
    /// Same promise as [`rule_preview`](Self::rule_preview): one read of each settings file, one pass over the torrents.
    pub fn rule_counts(&self, doc: RulesDoc) -> Vec<settings_rules::RuleCount> {
        let set = self.settings.build_rules(&doc);
        rule_run::counts(&set, &self.settings.load_profiles_set(), &self.backend.torrent_attrs())
    }

    /// Tracker profiles (SPEC §7E.1).
    pub fn profiles_load(&self) -> Vec<ProfileRecord> {
        self.settings.load_profiles()
    }

    /// A profile named after an announce URL's host, ready for "Create tracker profile…".
    pub fn profile_suggest(&self, announce_url: String) -> Result<ProfileRecord, CoreError> {
        self.settings.suggest_profile(&announce_url)
    }

    /// `~/` expanded against the home folder in use (`--home-root` aware).
    pub fn expand_path(&self, path: String) -> String {
        settings::expand_home(&path).display().to_string()
    }

    /// Counters for the Advanced tab.
    pub fn diagnostics(&self) -> DiagnosticsInfo {
        self.backend.diagnostics()
    }

    // ---------------------------------------------------------------- play while downloading (SPEC §7F)

    /// The files of a torrent for a list about to be shown at once (the menu bar's inline list): read within a few
    /// milliseconds, or as last read; `None` while they have not been read yet (the read goes on, a later call has it).
    /// `files` waits for the engine instead.
    pub fn files_shown(&self, id: String) -> Option<Vec<TorrentFile>> {
        self.files_read(&id)
    }

    /// The OS path monitor reports whether a usable network path exists (SPEC 7C.4c). The app
    /// debounces it (3 s). While unsatisfied the engine sends nothing; when it is satisfied
    /// again the engine probes once and lets the announces that came due go out, spread.
    pub fn network_path_changed(&self, satisfied: bool) {
        self.backend.network_path_changed(satisfied);
    }

    /// The Mac is about to sleep (nothing expensive happens).
    pub fn system_will_sleep(&self) {
        self.backend.system_will_sleep();
    }

    /// The Mac woke: the engine waits for the network, then probes once (SPEC 7C.4c).
    pub fn system_did_wake(&self) {
        self.backend.system_did_wake();
    }

    /// A volume was mounted or unmounted. The engine looks at the folders torrents save to
    /// (once each) and marks torrents on a drive that is gone "Drive not connected", or resumes
    /// those on a drive that came back, verifying only what it must, two torrents at a time.
    pub fn volumes_changed(&self) {
        self.backend.volumes_changed();
    }

    /// The port the engine listens on now: the manual one, or the random one picked at this start. It changes
    /// when the setting is applied (live, no restart).
    pub fn listen_port(&self) -> u16 {
        self.backend.listen_port()
    }

    /// Whether peers on the Internet can reach the listening port: a peer that connected in, or else
    /// what the router said to the port mapping. Cheap; the Network settings poll it.
    pub fn reachability(&self) -> Option<ReachabilityInfo> {
        self.backend.reachability()
    }

    /// Present when the configured listening port was in use by another app at start and the engine
    /// listens on another one for now.
    pub fn port_fallback(&self) -> Option<PortFallbackInfo> {
        self.backend.port_fallback()
    }

    /// Closes the stream with this token.
    pub fn stop_stream(&self, token: String) {
        self.backend.stop_stream(&token);
    }

    // ---------------------------------------------------------------- developer mode

    /// The newest lines of the tracker log that pass `query`, oldest first (a live tail: the shell
    /// calls it about once a second while the viewer is open).
    pub fn tracker_log(&self, query: TrackerLogQuery) -> Vec<TrackerLogRow> {
        let q = seedwell_devlog::read::Query {
            torrent: None,
            tracker: (!query.tracker.is_empty()).then(|| query.tracker.clone()),
            event: (!query.event.is_empty()).then(|| query.event.clone()),
            errors_only: query.errors_only,
            text: (!query.text.is_empty()).then(|| query.text.clone()),
            limit: if query.limit == 0 { 300 } else { query.limit as usize },
        };
        seedwell_devlog::read::tail(&self.dir.join("logs"), &q)
            .iter()
            .filter_map(|l| seedwell_devlog::view::Row::parse(l))
            .map(|r| TrackerLogRow {
                ts_ms: r.ts_ms,
                kind: r.kind,
                torrent: r.torrent,
                id: r.id,
                title: r.title,
                tracker: r.tracker,
                host: r.host,
                transport: r.transport,
                event: r.event,
                error: r.error,
                summary: r.summary,
                detail: r.detail,
            })
            .collect()
    }

    /// Path of `trackers.log` (Show Log in Finder).
    pub fn tracker_log_path(&self) -> String {
        self.dir.join("logs").join("trackers.log").display().to_string()
    }

    /// Lines dropped because the writer could not keep up (0 normally).
    pub fn tracker_log_dropped(&self) -> u64 {
        self.backend.tracker_log_dropped()
    }

    // ---------------------------------------------------------------- agents

    /// The newest agent actions, newest first.
    pub fn agent_activity(&self, limit: u32) -> Vec<AgentActivity> {
        self.backend.agent_activity(limit)
    }

    /// Agents that asked to keep the Mac awake while they work (`None`: none). Cheap; the app holds a
    /// power assertion while this is `Some` and "Keep awake while agents work" is on.
    pub fn agents_awake(&self) -> Option<AgentsAwake> {
        self.backend.agents_awake()
    }

    /// Path of the control socket, or `None` when agents cannot connect.
    pub fn control_socket(&self) -> Option<String> {
        self.backend.control_socket()
    }

    /// The state directory in use.
    pub fn state_dir(&self) -> String {
        self.dir.display().to_string()
    }

    // ---------------------------------------------------------------- shutdown

    /// Stops the engine: sends the `stopped` announces and flushes state. Waits at most
    /// `deadline_secs` (SPEC §12 #16: 120 s for Quit, 3 s on logout). Blocks; call it off the
    /// main thread.
    pub fn shutdown(&self, deadline_secs: u32) -> ShutdownSummary {
        let r = self.backend.shutdown(deadline_secs);
        ShutdownSummary { confirmed: r.confirmed, abandoned: r.abandoned, finished: r.finished }
    }

    /// Cuts a shutdown that is already running short (logout or power off).
    pub fn shorten_shutdown(&self, secs: u32) {
        self.backend.shorten_shutdown(secs);
    }
}

fn goal_change_note(g: &seedwell_state::rules::SeedingGoal) -> String {
    use seedwell_state::rules::SeedingGoal as G;
    match g {
        G::StopWhenFinished => "they stop sharing as soon as the download finishes".into(),
        G::Ratio { ratio } => format!("they stay seeding until ratio {ratio:.1}"),
        G::Time { time } => format!("they stay seeding for {} days", time.0 / 86_400),
        G::RatioOrTime { ratio, time } => format!("they seed to ratio {ratio:.1} or {} days", time.0 / 86_400),
        G::RatioAndTime { ratio, time } => format!("they seed to ratio {ratio:.1} and {} days", time.0 / 86_400),
        G::Forever => "they seed forever".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_core() -> (Arc<Core>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(CoreOptions {
            config_dir: dir.path().display().to_string(),
            mock: true,
            allow_loopback_trackers: false,
            forbidden_root: None,
        })
        .unwrap();
        (core, dir)
    }

    #[test]
    fn mock_snapshot_matches_concepts() {
        let (core, _d) = mock_core();
        let s = core.snapshot();
        assert_eq!(s.downloading.len(), 2);
        assert!(s.sharing_total >= 212);
        assert_eq!(s.sharing.total(), s.sharing_total);
        assert!(s.sharing.error + s.sharing.dead >= 3);
        assert!(s.trackers.iter().map(|t| t.count).sum::<u32>() >= 212);
        // No favorites: the trackers come from the torrents themselves, Public is last.
        assert!(s.trackers.iter().all(|t| !t.favorite));
        assert_eq!(s.trackers.last().map(|t| t.id.as_str()), Some("public"));
        assert!(s.trackers.iter().any(|t| t.id == "tracker-z.cc" && t.count > 0));
    }

    #[test]
    fn sharing_rows_page_and_filter() {
        let (core, _d) = mock_core();
        let q = |group, tracker: Option<&str>| RowQuery {
            group,
            tracker_id: tracker.map(str::to_owned),
            text: String::new(),
            category: None,
            offset: 0,
            limit: 1000,
        };
        let dormant = core.sharing_rows(q(Some(SeedGroup::Dormant), None));
        assert!(dormant.len() > 150);
        let z = core.sharing_rows(q(None, Some("tracker-z.cc")));
        assert!(!z.is_empty() && z.iter().all(|r| r.tracker_id == "tracker-z.cc"));
        let counts = core.sharing_counts(Some("tracker-z.cc".into()), None, String::new());
        assert_eq!(counts.total() as usize, z.len());
        // A category narrows rows and counts alike.
        let cat = z[0].category;
        let only = core.sharing_rows(RowQuery { category: Some(cat), ..q(None, Some("tracker-z.cc")) });
        assert!(!only.is_empty() && only.len() <= z.len() && only.iter().all(|r| r.category == cat));
        assert_eq!(core.sharing_counts(Some("tracker-z.cc".into()), Some(cat), String::new()).total() as usize, only.len());
    }

    #[test]
    fn a_bad_settings_value_is_named_and_the_rest_is_kept() {
        let (core, d) = mock_core();
        assert_eq!(core.settings_problems(), Vec::<String>::new());
        std::fs::write(d.path().join("config.toml"), "[agents]\npermission = \"full\"\n[folders]\ntorrent_after_add = \"keep\"\n").unwrap();
        let p = core.settings_problems();
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("config.toml: folders.torrent_after_add: \"keep\" is not a valid value ("), "{}", p[0]);
        assert!(p[0].ends_with("\"leave\", which leaves your files alone, is used until it is fixed"), "{}", p[0]);
        let s = core.settings_load();
        assert_eq!(s.agents.permission, AgentPermission::Full, "the rest of the file is in force");
        assert_eq!(s.folders.torrent_after_add, TorrentFileAction::Leave, "not the default (Trash): no backup has a value");
    }

    #[test]
    fn pause_resume_and_remove() {
        let (core, _d) = mock_core();
        let id = core.snapshot().downloading[0].id.clone();
        core.pause(vec![id.clone()]);
        assert!(core.snapshot().downloading.iter().all(|r| r.id != id));
        core.resume(vec![id.clone()]);
        core.remove(vec![id.clone()], false);
        assert!(core.info(id).is_err());
    }

    #[test]
    fn mock_files_and_stream_url() {
        let (core, _d) = mock_core();
        let s = core.snapshot();
        // Every single-file row lists one file named with its extension, so a video is a video (Play offers it). (The film
        // pack lists three: mock.rs tests it.)
        let singles: Vec<&TransferRow> =
            s.downloading.iter().chain(&s.sharing_busiest).filter(|r| !r.file_ext.is_empty() && r.file_count == 1).collect();
        assert!(singles.iter().any(|r| row_text::is_video_ext(&r.file_ext)), "a single-file video");
        for r in &singles {
            let files = core.files(r.id.clone()).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].index, 0);
            assert!(files[0].name.ends_with(&format!(".{}", r.file_ext)), "{}", files[0].name);
            assert_eq!(files[0].is_video, row_text::is_video_ext(&r.file_ext), "{}", files[0].name);
            if files[0].is_video {
                let s = core.stream_url(r.id.clone(), 0).unwrap();
                assert!(s.url.starts_with("http://127.0.0.1:"));
            }
        }
        let row = singles[0];
        assert!(matches!(core.stream_url(row.id.clone(), 99), Err(CoreError::Failed { .. })));
        assert!(matches!(core.files("nope".into()), Err(CoreError::NotFound { .. })));
        core.set_file_priorities(row.id.clone(), vec![FilePriorityChange { index: 0, priority: FilePriority::Low }]).unwrap();
        assert_eq!(core.files(row.id.clone()).unwrap()[0].priority, FilePriority::Low);
        assert!(core.set_file_priorities("nope".into(), vec![]).is_err());
        core.stop_stream("no-such-token".into());
    }

    #[test]
    fn add_source_validates() {
        let (core, _d) = mock_core();
        assert!(core.add_source("garbage".into()).is_err());
        assert!(
            core.add_source(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Test".into()
            )
            .is_ok()
        );
    }

    #[test]
    fn adding_a_missing_torrent_file_says_it_is_missing() {
        let (core, d) = mock_core();
        let gone = d.path().join("debian.torrent").display().to_string();
        let e = core.add_source(gone.clone()).unwrap_err();
        assert!(matches!(&e, CoreError::InvalidSource { message } if *message == format!("File not found: {gone}")), "{e:?}");
        assert!(matches!(core.add_source("garbage".into()), Err(CoreError::InvalidSource { .. })));
    }

    #[test]
    fn a_magnet_link_has_no_source_file() {
        let (core, _d) = mock_core();
        let id = core
            .add_source("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Test".into())
            .unwrap();
        assert!(!core.has_held_source_file(id.clone()));
        assert_eq!(core.held_source_file(id), None);
        assert_eq!(core.held_source_file("not-an-id".into()), None);
    }

    #[test]
    fn rule_preview_counts_torrents() {
        let (core, _d) = mock_core();
        let mut doc = core.rules_load();
        doc.rules.push(RuleRecord {
            id: String::new(),
            name: "Everything high".into(),
            enabled: true,
            tracker_ids: vec!["public".into()],
            private_match: PrivateMatch::Any,
            categories: vec![],
            goal: Some(GoalKind::RatioOnly { ratio: 3.0 }),
            min_seed_secs: None,
            priority: Some(Priority::High),
            on_goal: None,
            finished_location: None,
            up_limit: None,
            idle_below_bytes: None,
            idle_hours: 150,
        });
        let p = core.rule_preview(doc, String::new());
        assert!(p.affected > 10, "{p:?}");
        assert!(p.changed > 0);
    }

    /// The Rules tab as the app drives it (SettingsModel.rules): every change through `rules_editor_apply`, every save
    /// and read through the core calls the host makes, the input rebuilt from what they return. A content group made
    /// this way must reach the file, tag the rows it takes, be counted and previewed by name, and Run on Existing must
    /// plan and report within the time a host waits. Failure: any step of the loop drops what the one before did.
    #[test]
    fn the_rules_tab_driven_like_the_host_makes_a_content_group_that_tags_counts_and_runs() {
        use crate::settings_rules::*;
        use crate::settings_view::{SettingKey, SettingsValue};
        let (core, _d) = mock_core();
        let input = |state: &RulesEditorState| {
            let rules = core.rules_load();
            let q = rules_editor_preview_query(state.clone(), rules.clone());
            RulesEditorInput {
                state: state.clone(),
                preview: core.rule_preview(q.rules, q.rule_id),
                counts: core.rule_counts(rules.clone()),
                rules,
                profiles: core.profiles_load(),
                problems: Vec::new(),
                categories: core.settings_load().folders.categories,
                incomplete_dir: String::new(),
                finished_dir: String::new(),
                volume_warnings: Vec::new(),
            }
        };
        // Like SettingsModel.rules: apply, then run the effect and feed back what the core returned.
        let step = |state: RulesEditorState, change: RulesChange| -> (RulesEditorState, Option<RulesEffect>) {
            let a = rules_editor_apply(input(&state), change);
            match a.effect {
                Some(RulesEffect::SaveRules { rules }) => {
                    let saved = core.rules_save(rules).expect("the editor's doc saves");
                    (rules_editor_apply(input(&a.state), RulesChange::RulesSaved { rules: saved }).state, None)
                }
                other => (a.state, other),
            }
        };
        let s = rules_editor_state();
        let (s, _) = step(s, RulesChange::AddContent);
        let id = s.folder.clone().expect("the new group is shown");
        let (s, _) = step(s, RulesChange::Set { key: SettingKey::RuleName, value: SettingsValue::Typed { text: "Linux".into() } });
        let (s, _) = step(s, RulesChange::Set { key: SettingKey::ContentIcon, value: SettingsValue::Choice { id: "apps".into() } });
        let (s, _) = step(s, RulesChange::AddTerm);
        let (s, _) = step(s, RulesChange::Set { key: SettingKey::ContentTerm { index: 0 }, value: SettingsValue::Typed { text: "Ubuntu".into() } });
        let (s, _) = step(s, RulesChange::AddTerm);
        let (s, _) = step(s, RulesChange::Set { key: SettingKey::ContentTerm { index: 1 }, value: SettingsValue::Typed { text: "debian 13".into() } });
        let (s, _) = step(s, RulesChange::Save);
        let saved = core.rules_load();
        assert_eq!((saved.content[0].rule.name.as_str(), saved.content[0].terms.len()), ("Linux", 2), "in rules.toml");
        // The rows it takes carry its name and icon; the others do not.
        let ours = |name: &str| ["ubuntu", "debian 13"].iter().any(|t| seedwell_state::name_match::term_matches(name, t));
        let snap = core.snapshot();
        let rows: Vec<&TransferRow> = snap.downloading.iter().chain(&snap.queued).chain(&snap.recent).collect();
        assert!(rows.iter().any(|r| ours(&r.name)) && rows.iter().any(|r| !ours(&r.name)));
        for r in &rows {
            let tagged = r.content.as_ref().is_some_and(|c| c.name == "Linux" && c.icon == "apps");
            assert_eq!(tagged, ours(&r.name), "{}", r.name);
        }
        // Counted (every torrent, finished ones too), and previewed by name.
        let all = core.backend.torrent_attrs().iter().filter(|a| ours(&a.name)).count() as u32;
        let m = rules_editor_model(input(&s));
        assert_eq!(m.lists[1].rows[0].count, Some(all));
        assert!(m.groups.iter().flat_map(|g| &g.rows).any(|r| r.label.starts_with("ubuntu-26.04")), "the preview lists the matches");
        // Run on Existing: planned off the UI thread and answered within what a host waits for a slow read.
        let (s, effect) = step(s, RulesChange::RunOnExisting);
        assert_eq!(effect, Some(RulesEffect::PlanRun { rule_id: id.clone() }));
        let t = std::time::Instant::now();
        let plan = core.rule_run_plan(id);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        let (s, effect) = step(s, RulesChange::RunPlanned { plan });
        assert_eq!(effect, None, "nothing to move or hand back in the mock: no question");
        let f = rules_editor_model(input(&s)).footer.unwrap();
        assert_eq!(f.runs.iter().map(|r| r.text.as_str()).collect::<String>(), format!("Nothing to do: the {all} torrents it applies to already follow it."));
    }

    fn set_on_battery(core: &Core, mode: OnBatteryMode) {
        let mut s = core.settings_load();
        s.general.on_battery = mode;
        core.settings_save_since(core.settings_load(), s).unwrap();
    }

    fn state_of(core: &Core, id: &str) -> Option<TransferState> {
        let s = core.snapshot();
        s.downloading.iter().chain(&s.queued).find(|r| r.id == id).map(|r| r.state)
    }

    #[test]
    fn on_battery_the_downloads_pause_and_on_ac_what_the_app_paused_resumes() {
        let (core, _d) = mock_core();
        set_on_battery(&core, OnBatteryMode::Pause);
        let running: Vec<String> = core.snapshot().downloading.iter().filter(|r| r.state == TransferState::Downloading).map(|r| r.id.clone()).collect();
        assert!(running.len() >= 2, "{running:?}");
        core.power_changed(false);
        assert!(running.iter().all(|id| state_of(&core, id) == Some(TransferState::Downloading)), "a start on AC power changes nothing");
        core.power_changed(true);
        assert!(running.iter().all(|id| state_of(&core, id) == Some(TransferState::Paused)));
        // The user resumes one on battery (it keeps running) and pauses another (it stays paused on AC).
        core.resume(vec![running[0].clone()]);
        core.pause(vec![running[1].clone()]);
        core.power_changed(true);
        assert_ne!(state_of(&core, &running[0]), Some(TransferState::Paused), "a repeated report does not pause again");
        core.power_changed(false);
        assert_eq!(state_of(&core, &running[1]), Some(TransferState::Paused), "the user's pause is the user's");
        assert!(running[2..].iter().all(|id| state_of(&core, id) != Some(TransferState::Paused)), "the rest resumed");
    }

    #[test]
    fn on_battery_limit_speed_is_the_apps_own_and_the_setting_can_change_on_battery() {
        let (core, d) = mock_core();
        core.power_changed(true);
        assert!(core.snapshot().alt_speed, "Limit (the default) switches Limit Speed on at once");
        assert!(!SettingsStore::new(d.path()).config().transfers.alt.enabled, "the app's limit is not the user's toggle");
        // The setting changes on battery: the limit goes and the downloads pause.
        set_on_battery(&core, OnBatteryMode::Pause);
        let s = core.snapshot();
        assert!(!s.alt_speed);
        assert!(s.downloading.iter().all(|r| r.state != TransferState::Downloading));
        set_on_battery(&core, OnBatteryMode::KeepGoing);
        assert!(core.snapshot().downloading.iter().any(|r| r.state == TransferState::Downloading), "they run again");
        // The user's toggle ends the app's limit; back on AC it is left as the user set it.
        set_on_battery(&core, OnBatteryMode::Limit);
        assert!(core.snapshot().alt_speed);
        core.set_alt_speed(false);
        assert!(!core.snapshot().alt_speed);
        core.set_alt_speed(true);
        core.power_changed(false);
        assert!(core.snapshot().alt_speed, "the user's Limit Speed stays on AC");
    }

    /// A real core in temporary folders (HOME too: the engine's guard treats it as the real home), with
    /// no watch folder and no port mapping.
    fn real_core() -> (Arc<Core>, PathBuf, [tempfile::TempDir; 2]) {
        real_core_with(|_| {})
    }

    /// The same, with `edit` applied to its settings before it starts.
    fn real_core_with(edit: impl FnOnce(&mut AppSettings)) -> (Arc<Core>, PathBuf, [tempfile::TempDir; 2]) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nextest runs every test in its own process.
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = work.path().join("state");
        let store = SettingsStore::new(&dir);
        let mut st = store.load_settings();
        st.folders.download_dir = work.path().join("done").display().to_string();
        st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
        st.folders.watch.clear();
        st.network.port_mapping = false;
        st.transfers.start_delay_secs = 0;
        edit(&mut st);
        store.save_settings_since(&store.load_settings(), &st).unwrap();
        let options = CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None };
        (Core::new(options).unwrap(), dir, [home, work])
    }

    /// Run on Existing right after Save, as the Rules tab does it: the plan must already see the group just saved. The
    /// engine reads `rules.toml` on its own every 2 s or more; before the save handed it the saved rules at once, a run
    /// made in that window planned against the old rules and moved nothing (found in QA). Failure: the plan misses the
    /// group's torrent.
    #[test]
    fn run_on_existing_right_after_a_save_plans_with_the_rules_just_saved() {
        let (core, _dir, tmp) = real_core_with(|st| {
            st.transfers.ask_before_adding = AskMode::Never;
            st.transfers.start_delay_secs = 0;
        });
        let work = tmp[1].path().to_path_buf();
        // A `.torrent` file of one 40 kB file, nobody serving it: it waits for peers, where the rules can still move it.
        let name = "Below.Deck.S11E02.1080p.WEB.mkv";
        let mut t = format!("d4:infod6:lengthi40000e4:name{}:{name}12:piece lengthi65536e6:pieces20:", name.len()).into_bytes();
        t.extend_from_slice(&[7; 20]);
        t.extend_from_slice(b"ee");
        let file = work.join(format!("{name}.torrent"));
        std::fs::write(&file, &t).unwrap();
        let id = core.add_source(file.display().to_string()).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !core.snapshot().downloading.iter().chain(&core.snapshot().queued).any(|r| r.id == id) {
            assert!(std::time::Instant::now() < end, "the torrent did not show");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut doc = core.rules_load();
        doc.content.push(crate::settings::ContentGroupRecord {
            rule: crate::settings::RuleRecord { name: "Reality".into(), finished_location: Some(work.join("Reality").display().to_string()), ..crate::settings_view::settings_blank_rule() },
            icon: "reality".into(),
            terms: vec!["below deck".into()],
            incomplete_location: None,
        });
        let saved = core.rules_save(doc).unwrap();
        let plan = core.rule_run_plan(saved.content[0].rule.id.clone());
        assert_eq!(plan.move_ids, vec![id], "{plan:?}");
        core.shutdown(5);
    }

    /// Records which files the engine reloaded.
    #[derive(Default)]
    struct Reloads(std::sync::Mutex<Vec<String>>);
    impl CoreListener for Reloads {
        fn on_transfer_finished(&self, _: TransferRow) {}
        fn on_error(&self, _: Option<String>, _: String) {}
        fn on_goal_reached(&self, _: TransferRow) {}
        fn on_needs_choice(&self, _: TransferRow) {}
        fn on_auto_added(&self, _: AutoAdded) {}
        fn on_duplicate(&self, _: String, _: String, _: u32) {}
        fn on_space_low(&self, _: String, _: u64, _: u32) {}
        fn on_add_request(&self, _: AddRequestInfo) {}
        fn on_agent_activity(&self, _: AgentActivity) {}
        fn on_settings_changed(&self, file: String, _: Vec<String>, _: Vec<String>) {
            self.0.lock().unwrap().push(file);
        }
        fn on_settings_rejected(&self, _: String, _: String) {}
        fn on_locations_changed(&self, _: u32, _: u64) {}
        fn on_attention_changed(&self) {}
        fn on_pending_changed(&self) {}
    }

    /// Failure: a setting an agent changes from the command line (`seedwell settings set`, over the control socket) is
    /// written but not applied as the Settings window's change is: the host is not told (the Mac and Windows apps
    /// apply launch at login, keeping the computer awake and the updater when `on_settings_changed` comes, and read
    /// the settings again), or the engine keeps listening on the old port.
    #[test]
    fn a_setting_an_agent_changes_reaches_the_host_and_the_engine() {
        let (core, dir, _tmp) = real_core_with(|st| st.agents.permission = AgentPermission::Full);
        let seen = Arc::new(Reloads::default());
        core.set_listener(seen.clone());
        let port = seedwell_platform::net::free_listen_port(std::net::Ipv4Addr::LOCALHOST.into());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let changes = serde_json::json!({"general.launch_at_login": true, "general.keep_awake_for_agents": false, "network.listen_port": port, "updates.auto_install": true});
        rt.block_on(async {
            let mut c = seedwell_control::Client::connect(dir.join("control.sock"), "agent-test").await.unwrap();
            let req = seedwell_control::Request::SettingsSet(seedwell_control::proto::SettingsSetParams { changes: changes.as_object().unwrap().clone(), ..Default::default() });
            c.call(&req).await.unwrap();
        });
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let told = seen.0.lock().unwrap().iter().any(|f| f == "config.toml");
            let s = core.settings_load();
            if told && s.general.launch_at_login && !s.general.keep_awake_for_agents && s.updates.auto_install && core.listen_port() == port {
                break;
            }
            assert!(std::time::Instant::now() < end, "told {told}, settings {:?}, listening on {}", s.general, core.listen_port());
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(core.shutdown(5).finished);
    }

    #[test]
    fn an_isolated_run_trashes_into_its_own_state_never_the_users_trash() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nextest runs every test in its own process.
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = work.path().join("state");
        let store = SettingsStore::new(&dir);
        let mut st = store.load_settings();
        st.folders.download_dir = work.path().join("done").display().to_string();
        st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
        st.folders.watch.clear();
        st.folders.torrent_after_add = TorrentFileAction::Trash;
        st.network.port_mapping = false;
        store.save_settings_since(&store.load_settings(), &st).unwrap();
        let options = CoreOptions {
            config_dir: dir.display().to_string(),
            mock: false,
            allow_loopback_trackers: false,
            forbidden_root: Some(home.path().display().to_string()),
        };
        let core = Core::new(options).unwrap();
        assert_eq!(core.backend.trash_dir(), Some(dir.join("Trash")));
        // An added .torrent file that its setting sends to the Trash lands there.
        let mut t = b"d4:infod6:lengthi40000e4:name5:a.bin12:piece lengthi65536e6:pieces20:".to_vec();
        t.extend_from_slice(&[7u8; 20]);
        t.extend_from_slice(b"ee");
        let tf = work.path().join("one.torrent");
        std::fs::write(&tf, &t).unwrap();
        core.add_source(tf.display().to_string()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while tf.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!tf.exists(), "the .torrent file was finished");
        let trashed: Vec<_> = std::fs::read_dir(dir.join("Trash")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(trashed.len(), 1, "{trashed:?}");
        core.shutdown(5);
    }

    #[test]
    fn limit_speed_from_the_app_outlives_a_settings_change_and_a_restart() {
        let (core, dir, _tmp) = real_core();
        core.set_alt_speed(true);
        assert!(core.snapshot().alt_speed);
        assert!(SettingsStore::new(&dir).config().transfers.alt.enabled, "kept in config.toml, as the CLI keeps it");
        // Any other change of the settings: the engine applies the file again a moment later.
        let mut s = core.settings_load();
        (s.transfers.download_limit, s.transfers.alt_download_limit) = (7_000_000, 3_000_000);
        core.settings_save_since(core.settings_load(), s).unwrap();
        let applied = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            matches!(core.snapshot().down_limit, Some(3_000_000 | 7_000_000))
        });
        assert!(applied, "the saved file was applied");
        let s = core.snapshot();
        assert!(s.alt_speed && s.down_limit == Some(3_000_000), "Limit Speed is still on: {:?}", s.down_limit);
        assert!(core.shutdown(5).finished);
        drop(core);
        let options = CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None };
        let core = Core::new(options).unwrap();
        assert!(core.snapshot().alt_speed, "and after a restart");
        core.set_alt_speed(false);
        assert!(!SettingsStore::new(&dir).config().transfers.alt.enabled);
        assert!(core.shutdown(5).finished);
    }

    /// A download nobody serves (it stays downloading), named so that the classifier is sure of it and it
    /// starts without asking.
    fn add_movie(core: &Core, dir: &std::path::Path) -> String {
        let name = "Sintel.2010.1080p.BluRay.x264-GRP.mkv";
        let mut t = format!("d4:infod6:lengthi40000e4:name{}:{name}12:piece lengthi65536e6:pieces20:", name.len()).into_bytes();
        t.extend_from_slice(&[5u8; 20]);
        t.extend_from_slice(b"ee");
        let tf = dir.join("movie.torrent");
        std::fs::write(&tf, &t).unwrap();
        core.add_source(tf.display().to_string()).unwrap()
    }

    /// Waits up to 5 s for the state of `id` to satisfy `want`.
    fn wait_state(core: &Core, id: &str, want: impl Fn(Option<TransferState>) -> bool) -> bool {
        (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            want(state_of(core, id))
        })
    }

    fn running(s: Option<TransferState>) -> bool {
        matches!(s, Some(TransferState::Downloading | TransferState::Queued | TransferState::Checking))
    }

    struct Quiet;
    impl CoreListener for Quiet {
        fn on_transfer_finished(&self, _: TransferRow) {}
        fn on_error(&self, _: Option<String>, _: String) {}
        fn on_goal_reached(&self, _: TransferRow) {}
        fn on_needs_choice(&self, _: TransferRow) {}
        fn on_auto_added(&self, _: AutoAdded) {}
        fn on_duplicate(&self, _: String, _: String, _: u32) {}
        fn on_space_low(&self, _: String, _: u64, _: u32) {}
        fn on_add_request(&self, _: AddRequestInfo) {}
        fn on_agent_activity(&self, _: AgentActivity) {}
        fn on_settings_changed(&self, _: String, _: Vec<String>, _: Vec<String>) {}
        fn on_settings_rejected(&self, _: String, _: String) {}
        fn on_locations_changed(&self, _: u32, _: u64) {}
        fn on_attention_changed(&self) {}
        fn on_pending_changed(&self) {}
    }

    /// The setting changed in `config.toml` by something else than Settings (the CLI, an edit) while on
    /// battery: the engine's reload tells the rule (from inside the engine's runtime).
    #[test]
    fn a_setting_changed_in_the_file_on_battery_applies() {
        let (core, dir, tmp) = real_core();
        core.set_listener(Arc::new(Quiet));
        let id = add_movie(&core, tmp[1].path());
        assert!(wait_state(&core, &id, running));
        core.power_changed(true);
        assert!(core.snapshot().alt_speed, "Limit, the default");
        let store = SettingsStore::new(&dir);
        let mut s = store.load_settings();
        s.general.on_battery = OnBatteryMode::Pause;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        // No snapshot is read meanwhile, so the rule has to read a fresh one when the reload comes.
        core.resume(Vec::new());
        std::thread::sleep(std::time::Duration::from_millis(3500));
        assert_eq!(state_of(&core, &id), Some(TransferState::Paused));
        assert!(!core.snapshot().alt_speed);
        assert!(core.shutdown(5).finished);
    }

    /// The app's pause on battery is stored as running: after a quit on battery the download comes back
    /// running, and the host's report at start pauses it again.
    #[test]
    fn a_quit_on_battery_brings_the_downloads_back_and_the_report_at_start_pauses_them_again() {
        let (core, dir, tmp) = real_core();
        set_on_battery(&core, OnBatteryMode::Pause);
        let id = add_movie(&core, tmp[1].path());
        let wait = |core: &Core, want: &dyn Fn(Option<TransferState>) -> bool| wait_state(core, &id, want);
        assert!(wait(&core, &running), "{:?}", state_of(&core, &id));
        core.power_changed(true);
        assert!(wait(&core, &|s| s == Some(TransferState::Paused)), "paused on battery: {:?}", state_of(&core, &id));
        assert!(core.shutdown(5).finished);
        drop(core);

        let options = CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None };
        let core = Core::new(options).unwrap();
        assert!(running(state_of(&core, &id)), "back running after the quit: {:?}", state_of(&core, &id));
        core.power_changed(true);
        assert!(wait(&core, &|s| s == Some(TransferState::Paused)), "paused again at start: {:?}", state_of(&core, &id));
        core.power_changed(false);
        assert!(wait(&core, &running), "and running on AC: {:?}", state_of(&core, &id));
        assert!(core.shutdown(5).finished);
    }

    #[test]
    fn real_core_starts_snapshots_and_stops() {
        // The engine's guard treats $HOME as the real home under test: point HOME at one temp
        // folder and every folder of the config at another.
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = work.path().join("state");
        let store = SettingsStore::new(&dir);
        let mut st = store.load_settings();
        st.folders.download_dir = work.path().join("done").display().to_string();
        st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
        st.folders.watch.clear();
        st.folders.torrent_after_add = TorrentFileAction::Leave;
        st.network.port_mapping = false;
        assert_eq!(st.transfers.start_delay_secs, 10, "the grace period defaults to ten seconds");
        assert_eq!(st.transfers.private_min_seed_secs, 10 * 86_400, "private torrents are held 10 days by default");
        st.transfers.private_min_seed_secs = 3 * 86_400;
        st.transfers.start_delay_secs = 4;
        store.save_settings_since(&store.load_settings(), &st).unwrap();
        // Saved and read back.
        assert_eq!(store.load_settings().transfers.start_delay_secs, 4);
        assert_eq!(store.load_settings().transfers.private_min_seed_secs, 3 * 86_400);
        let core = Core::new(CoreOptions {
            config_dir: dir.display().to_string(),
            mock: false,
            allow_loopback_trackers: false,
            forbidden_root: None,
        })
        .unwrap();
        let s = core.snapshot();
        assert_eq!(s.sharing_total, 0);
        assert!(s.trackers.iter().any(|t| t.id == "public"));
        assert!(core.control_socket().is_some());
        let st = core.settings_load();
        assert_eq!(st.network.listen_port, 0, "an automatic port is not written back");
        assert!(s.listen_port > 0, "the engine listens on a random port");
        assert!(core.add_source("garbage".into()).is_err());

        // File priorities through the FFI: a three-file torrent (hashes are not checked until data arrives).
        let mut t = b"d4:infod5:filesld6:lengthi40000e4:pathl5:a.binee".to_vec();
        t.extend_from_slice(b"d6:lengthi40000e4:pathl3:sub5:b.mkvee");
        t.extend_from_slice(b"d4:attr1:p6:lengthi40000e4:pathl4:.pad5:40000ee");
        t.extend_from_slice(b"e4:name4:pack12:piece lengthi65536e6:pieces40:");
        t.extend_from_slice(&[7u8; 40]);
        t.extend_from_slice(b"ee");
        let tf = work.path().join("pack.torrent");
        std::fs::write(&tf, &t).unwrap();
        let id = core.add_source(tf.display().to_string()).unwrap();
        core.pause(vec![id.clone()]);
        let files = core.files(id.clone()).unwrap();
        assert_eq!(files.iter().map(|f| f.index).collect::<Vec<_>>(), [0, 1], "padding is not listed");
        assert!(files.iter().all(|f| f.priority == FilePriority::Normal && f.wanted));
        assert!(files[1].is_video);
        core.set_file_priorities(
            id.clone(),
            vec![
                FilePriorityChange { index: 0, priority: FilePriority::Skip },
                FilePriorityChange { index: 1, priority: FilePriority::High },
                FilePriorityChange { index: 2, priority: FilePriority::Skip },
            ],
        )
        .unwrap();
        let files = core.files(id.clone()).unwrap();
        assert_eq!((files[0].priority, files[0].wanted), (FilePriority::Skip, false));
        assert_eq!((files[1].priority, files[1].wanted), (FilePriority::High, true));
        assert!(core.set_file_priorities(id.clone(), vec![FilePriorityChange { index: 9, priority: FilePriority::Low }]).is_err());
        assert!(matches!(core.set_file_priorities("nope".into(), vec![]), Err(CoreError::NotFound { .. })));

        // The grace period (SPEC 7A.7) through the FFI: a new torrent is pending with a deadline.
        let pack = |name: &str| {
            let mut t = format!("d4:infod6:lengthi40000e4:name{}:{name}12:piece lengthi65536e6:pieces20:", name.len()).into_bytes();
            t.extend_from_slice(&[9u8; 20]);
            t.extend_from_slice(b"ee");
            let f = work.path().join(format!("{name}.torrent"));
            std::fs::write(&f, &t).unwrap();
            f.display().to_string()
        };
        // A snapshot answers within 40 ms and shows the last read when the engine is slower (a loaded machine), so a
        // change shows in a later one: wait for the row to show it, rather than expect it in the first.
        let row_until = |id: &str, what: &str, ok: &dyn Fn(&TransferRow) -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let row = core.snapshot().downloading.into_iter().find(|r| r.id == id);
                match row {
                    Some(r) if ok(&r) => return r,
                    _ if std::time::Instant::now() > end => panic!("no row {what} within 10 s: {row:?}"),
                    _ => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
        };
        let is_pending = |r: &TransferRow| r.pending.is_some();
        let night = pack("Night.of.the.Living.Dead.1968.1080p.BluRay.x264-GRP.mkv");
        let a = core.add_source(night.clone()).unwrap();
        let r = row_until(&a, "pending", &is_pending);
        let p = r.pending.as_ref().unwrap();
        assert!(!p.paused && p.remaining_ms > 2500 && p.remaining_ms <= 4000, "{p:?}");
        assert_eq!(r.state, TransferState::Queued);
        assert!(!r.awaiting_choice);
        core.pending_pause(a.clone()).unwrap();
        row_until(&a, "paused", &|r| r.pending.as_ref().is_some_and(|p| p.paused));
        core.pending_resume(a.clone()).unwrap();
        row_until(&a, "resumed", &|r| r.pending.as_ref().is_some_and(|p| !p.paused));
        // Choose Files…: the countdown ends, the torrent stays held for the chooser.
        assert!(core.pending_choose(a.clone()).unwrap());
        row_until(&a, "held for the chooser", &|r| r.pending.is_none() && r.awaiting_choice);
        assert!(matches!(core.pending_pause(a.clone()), Err(CoreError::InvalidSource { .. })), "no longer pending");
        // Cancel: removed, and its .torrent file in the Trash (the QA one: a test never uses the real Trash).
        let bin = work.path().join("bin");
        // SAFETY: as for HOME above; the core reads it only during the cancel.
        unsafe { std::env::set_var("SEEDWELL_QA_TRASH_DIR", &bin) };
        assert!(core.has_held_source_file(a.clone()));
        assert_eq!(core.cancel_held(a.clone(), false), None);
        let night = std::path::Path::new(&night);
        assert!(!night.exists() && bin.join(night.file_name().unwrap()).is_file(), "the file is in the Trash");
        assert!(core.info(a).is_err(), "and the torrent is gone");
        // Cancel in the countdown, keeping the file: the engine does not cancel it, so it is removed.
        let c = core.add_source(pack("Big.Buck.Bunny.2008.1080p.BluRay.x264-GRP.mkv")).unwrap();
        row_until(&c, "pending", &is_pending);
        assert_eq!(core.cancel_held(c.clone(), true), None);
        let gone = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            core.info(c.clone()).is_err()
        });
        assert!(gone, "removed");
        assert!(work.path().join("Big.Buck.Bunny.2008.1080p.BluRay.x264-GRP.mkv.torrent").is_file(), "the file is kept");
        // Start Now.
        let b = core.add_source(pack("Sintel.2010.1080p.BluRay.x264-GRP.mkv")).unwrap();
        row_until(&b, "pending", &is_pending);
        core.pending_start_now(b.clone()).unwrap();
        let started = (0..500).any(|_| {
            let s = core.snapshot();
            let done = s.downloading.iter().chain(&s.queued).all(|r| r.id != b || r.pending.is_none());
            done || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                false
            }
        });
        assert!(started, "Start Now ends the countdown");
        assert!(core.pending_start_now("nope".into()).is_err());
        let r = core.shutdown(5);
        assert!(r.finished);
    }

    /// Hears the duplicates the core reports.
    struct Dups(std::sync::Mutex<Vec<(String, String, u32)>>);
    impl CoreListener for Dups {
        fn on_transfer_finished(&self, _: TransferRow) {}
        fn on_error(&self, _: Option<String>, _: String) {}
        fn on_goal_reached(&self, _: TransferRow) {}
        fn on_needs_choice(&self, _: TransferRow) {}
        fn on_auto_added(&self, _: AutoAdded) {}
        fn on_duplicate(&self, id: String, name: String, added: u32) {
            self.0.lock().unwrap().push((id, name, added));
        }
        fn on_space_low(&self, _: String, _: u64, _: u32) {}
        fn on_add_request(&self, _: AddRequestInfo) {}
        fn on_agent_activity(&self, _: AgentActivity) {}
        fn on_settings_changed(&self, _: String, _: Vec<String>, _: Vec<String>) {}
        fn on_settings_rejected(&self, _: String, _: String) {}
        fn on_locations_changed(&self, _: u32, _: u64) {}
        fn on_attention_changed(&self) {}
        fn on_pending_changed(&self) {}
    }

    /// A torrent added again while the first copy counts down to its start: the core reports the duplicate with the
    /// held torrent's id, the notice opens the starting notifier on it, and the notifier shows it again even when the
    /// user had put it away.
    #[test]
    fn a_torrent_added_again_while_it_counts_down_is_announced_and_opens_its_notifier() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nextest runs every test in its own process.
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = work.path().join("state");
        let store = SettingsStore::new(&dir);
        let mut st = store.load_settings();
        st.folders.download_dir = work.path().join("done").display().to_string();
        st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
        st.folders.watch.clear();
        st.network.port_mapping = false;
        st.transfers.start_delay_secs = 60;
        // The .torrent stays where it is, so it can be added again (the default would move it to the Trash, which a
        // test may never use; the real Trash is refused under test on every system).
        st.folders.torrent_after_add = TorrentFileAction::Leave;
        store.save_settings_since(&store.load_settings(), &st).unwrap();
        let options = CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None };
        let core = Core::new(options).unwrap();
        let dups = Arc::new(Dups(std::sync::Mutex::new(Vec::new())));
        core.set_listener(dups.clone());
        let id = add_movie(&core, work.path());
        assert!(core.snapshot().downloading.iter().any(|r| r.id == id && r.pending.is_some()), "it counts down");
        let starting = Starting::new(core.clone(), Choices::new(core.clone()));
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        starting.refresh(core.snapshot().downloading, now(), false);
        starting.dismiss_all();
        assert_eq!(starting.refresh(core.snapshot().downloading, now(), false).show, StartingShow::Quiet, "put away");

        let again = work.path().join("movie.torrent");
        let refused = core.add_source(again.display().to_string()).expect_err("nothing is added twice");
        let heard = (0..100).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            dups.0.lock().unwrap().first().cloned()
        });
        let Some((dup_id, name, added)) = heard else {
            panic!("the core reports the duplicate; the second add said {refused:?}; the .torrent is still there: {}", again.exists())
        };
        assert_eq!((dup_id.as_str(), added), (id.as_str(), 0));
        let notices = Notices::new(core.clone());
        let NoticeOutcome::Post { notice } = notices.event(NoticeEvent::Duplicate { id: dup_id, name, trackers_added: added }) else {
            panic!("a notice")
        };
        assert_eq!((notice.kind, notice.route.clone()), (NoticeKind::Duplicate, NoticeRoute::Starting { id: id.clone() }));
        assert!(notice.body.ends_with("is about to start"), "{}", notice.body);
        // Its click: the notifier shows the torrent again.
        starting.reveal(id.clone());
        assert!(matches!(starting.refresh(core.snapshot().downloading, now(), false).show, StartingShow::Show { .. }));
        core.shutdown(5);
    }
}
