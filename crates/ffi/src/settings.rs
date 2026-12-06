//! Settings, rules and tracker profiles over FFI: typed records per Settings tab, backed by the
//! TOML documents of `seedwell-state` (SPEC §8.4, §7, §7E).
//!
//! Every save is "load the document, overwrite the fields this record knows, validate, write".
//! Unknown keys survive, and a field this module does not know about is never reset. The engine
//! (a `Host` with hot reload) applies the written file within its 2 s poll; nothing here talks to it.

use std::path::{Path, PathBuf};

use seedwell_state::config::{
    AfterAdd, AskBeforeAdding, Config, DaySet, Encryption, OnBattery, Permission, Preallocation, TimeOfDay, WatchFolder, WatchMode,
};
use seedwell_state::duration::Secs;
use seedwell_state::rules::{self, ContentRule, DefaultRule, Match, OnGoal, Rule, RuleSet};
use seedwell_state::trackers::{Profile, TrackerProfiles, UrlPattern};
use seedwell_state::{DocError, DocStore, FieldError};

use crate::types::{Category, CoreError, Priority};

// ---------------------------------------------------------------- enums

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum TorrentFileAction {
    Trash,
    Archive,
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum WatchModeSetting {
    Auto,
    Ask,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum OnBatteryMode {
    KeepGoing,
    Limit,
    Pause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AskMode {
    Never,
    MultiFile,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AgentPermission {
    Off,
    ReadOnly,
    Control,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PreallocationMode {
    Sparse,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ScheduleDays {
    Weekdays,
    Weekends,
    EveryDay,
    /// Bit 0 = Monday.
    Custom { mask: u8 },
}

// ---------------------------------------------------------------- records

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct WatchFolderSetting {
    pub path: String,
    pub enabled: bool,
    pub mode: WatchModeSetting,
    pub after_add: TorrentFileAction,
    pub archive_dir: Option<String>,
    /// Always treat torrents from this folder as this category.
    pub category: Option<Category>,
    pub rule: Option<String>,
    /// Baseline stamped by the engine: older `.torrent` files are the "backlog". Pass it through.
    pub since: Option<u64>,
}

/// Per-category overrides of the two locations (SPEC §7A.4); `None` = the app default.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct CategoryLocationSetting {
    pub category: Category,
    pub incomplete_dir: Option<String>,
    pub finished_dir: Option<String>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct GeneralSettings {
    pub launch_at_login: bool,
    pub notify_finished: bool,
    pub notify_errors: bool,
    pub notify_goal: bool,
    pub menu_bar_show_speed: bool,
    pub menu_bar_split_by_tracker: bool,
    pub prevent_sleep_while_downloading: bool,
    /// Keep the Mac awake while an agent says it is working (SPEC §9A.7).
    pub keep_awake_for_agents: bool,
    pub on_battery: OnBatteryMode,
    /// "Play videos with": `"auto"` or a player's bundle identifier (SPEC §7F.3).
    pub play_with: String,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct UpdatePreferences {
    /// Look for a newer release once a day (release builds only).
    pub check: bool,
    /// Install it by itself when nothing is downloading (release builds only).
    pub auto_install: bool,
    /// Install each newer development build put in `dev_folder`, instead of releases (SPEC 12A).
    pub dev_builds: bool,
    /// Where development builds are put (empty: none chosen yet).
    pub dev_folder: String,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct TransferSettings {
    /// Bytes per second; 0 = unlimited.
    pub download_limit: u64,
    pub upload_limit: u64,
    pub alt_download_limit: u64,
    pub alt_upload_limit: u64,
    pub schedule_enabled: bool,
    pub schedule_days: ScheduleDays,
    /// Minutes after local midnight.
    pub schedule_from_minute: u32,
    pub schedule_to_minute: u32,
    pub max_active_downloads: u32,
    pub max_connections_per_host: u32,
    pub ask_before_adding: AskMode,
    /// Torrents larger than this many GB ask before downloading (SPEC §7A.6); 0 = never.
    pub large_torrent_gb: u32,
    /// Seconds a torrent that would start without asking is held, silent, before it starts
    /// (SPEC §7A.7); 0 = start at once. At most 600.
    pub start_delay_secs: u32,
    /// Hit-and-run floor for private torrents, seconds: their goal cannot count as reached before
    /// they have seeded this long unless their rule has its own floor (SPEC §7). 0 = off.
    pub private_min_seed_secs: u64,
    /// Stop seeding a finished torrent that uploaded less than this many bytes in the last
    /// `idle_window_hours` hours of seeding (SPEC §7.5). 0 = off.
    #[uniffi(default = 0)]
    pub idle_min_upload_bytes: u64,
    /// The window of `idle_min_upload_bytes`, hours of seeding.
    #[uniffi(default = 150)]
    pub idle_window_hours: u32,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct FolderSettings {
    /// The app default **finished location**.
    pub download_dir: String,
    /// The app default **incomplete location**.
    pub incomplete_dir: String,
    /// Per-category overrides, always seven entries in category order.
    pub categories: Vec<CategoryLocationSetting>,
    /// Organize finished torrents into `Active/`, `Dormant/`, `Stopped/` and `Dead/` folders
    /// below their finished location (SPEC §7A.3).
    pub by_status: bool,
    pub torrent_after_add: TorrentFileAction,
    pub archive_dir: Option<String>,
    pub watch: Vec<WatchFolderSetting>,
    pub skip_junk: bool,
    pub ask_when_unsure: bool,
    pub confidence_threshold: f64,
    pub online_lookup: bool,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct NetworkSettings {
    pub listen_port: u16,
    /// Trackers on a private network (LAN, VPN) are refused unless this is on. Needs a restart.
    pub allow_lan_trackers: bool,
    /// UPnP and NAT-PMP / PCP together: one switch in the UI.
    pub port_mapping: bool,
    pub dht: bool,
    pub pex: bool,
    pub max_connections: u32,
    pub max_connections_per_torrent: u32,
    /// Peer-wire encryption policy. Takes effect for new connections at once.
    pub encryption: EncryptionSetting,
    /// uTP on the UDP port. Turning it off is live; turning it on applies after a restart.
    pub utp: bool,
}

/// Peer-wire encryption policy (`network.encryption`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum EncryptionSetting {
    Off,
    Prefer,
    Require,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AgentSettings {
    pub permission: AgentPermission,
    pub notify_changes: bool,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AdvancedSettings {
    pub write_cache_mib: u32,
    pub preallocation: PreallocationMode,
    pub verify_on_completion: bool,
    pub background_scrub: bool,
    /// Log every tracker exchange, secrets masked (SPEC 8.7).
    pub developer_mode: bool,
}

/// Every setting the UI edits, one record so a tab can save atomically.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AppSettings {
    pub general: GeneralSettings,
    pub transfers: TransferSettings,
    pub folders: FolderSettings,
    pub network: NetworkSettings,
    pub agents: AgentSettings,
    pub updates: UpdatePreferences,
    pub advanced: AdvancedSettings,
}

// ---------------------------------------------------------------- conversions: enums

fn category_to(c: seedwell_classify::Category) -> Category {
    use seedwell_classify::Category as C;
    match c {
        C::Movie => Category::Movie,
        C::Tv => Category::Tv,
        C::Music => Category::Music,
        C::Audiobook => Category::Audiobook,
        C::Book => Category::Book,
        C::Software => Category::Software,
        C::Other => Category::Other,
        C::Game => Category::Game,
    }
}

pub(crate) fn category_from(c: Category) -> seedwell_classify::Category {
    use seedwell_classify::Category as C;
    match c {
        Category::Movie => C::Movie,
        Category::Tv => C::Tv,
        Category::Music => C::Music,
        Category::Audiobook => C::Audiobook,
        Category::Book => C::Book,
        Category::Software => C::Software,
        Category::Other => C::Other,
        Category::Game => C::Game,
    }
}

pub(crate) fn category_to_ffi(c: seedwell_classify::Category) -> Category {
    category_to(c)
}

fn prio_to(p: rules::Priority) -> Priority {
    match p {
        rules::Priority::High => Priority::High,
        rules::Priority::Normal => Priority::Normal,
        rules::Priority::Low => Priority::Low,
    }
}

fn prio_from(p: Priority) -> rules::Priority {
    match p {
        Priority::High => rules::Priority::High,
        Priority::Normal => rules::Priority::Normal,
        Priority::Low => rules::Priority::Low,
    }
}

fn after_to(a: AfterAdd) -> TorrentFileAction {
    match a {
        AfterAdd::Trash => TorrentFileAction::Trash,
        AfterAdd::Archive => TorrentFileAction::Archive,
        AfterAdd::Leave => TorrentFileAction::Leave,
    }
}

fn after_from(a: TorrentFileAction) -> AfterAdd {
    match a {
        TorrentFileAction::Trash => AfterAdd::Trash,
        TorrentFileAction::Archive => AfterAdd::Archive,
        TorrentFileAction::Leave => AfterAdd::Leave,
    }
}

fn days_to(d: DaySet) -> ScheduleDays {
    match d {
        DaySet::WEEKDAYS => ScheduleDays::Weekdays,
        DaySet::WEEKENDS => ScheduleDays::Weekends,
        DaySet::EVERY_DAY => ScheduleDays::EveryDay,
        DaySet(mask) => ScheduleDays::Custom { mask },
    }
}

fn days_from(d: ScheduleDays) -> DaySet {
    match d {
        ScheduleDays::Weekdays => DaySet::WEEKDAYS,
        ScheduleDays::Weekends => DaySet::WEEKENDS,
        ScheduleDays::EveryDay => DaySet::EVERY_DAY,
        ScheduleDays::Custom { mask } => DaySet(mask & 0b111_1111),
    }
}

// ---------------------------------------------------------------- Config <-> AppSettings

const CATEGORIES: [seedwell_classify::Category; 8] = [
    seedwell_classify::Category::Movie,
    seedwell_classify::Category::Tv,
    seedwell_classify::Category::Music,
    seedwell_classify::Category::Audiobook,
    seedwell_classify::Category::Book,
    seedwell_classify::Category::Software,
    seedwell_classify::Category::Other,
    seedwell_classify::Category::Game,
];

/// A watch folder of `config.toml` as Settings holds it.
pub(crate) fn watch_to(w: &WatchFolder) -> WatchFolderSetting {
    WatchFolderSetting {
        path: w.path.clone(),
        enabled: w.enabled,
        mode: match w.mode {
            WatchMode::Auto => WatchModeSetting::Auto,
            WatchMode::Ask => WatchModeSetting::Ask,
        },
        after_add: after_to(w.after_add),
        archive_dir: w.archive_dir.clone(),
        category: w.category.map(category_to),
        rule: w.rule.clone(),
        since: w.since,
    }
}

pub(crate) fn from_config(c: &Config) -> AppSettings {
    AppSettings {
        general: GeneralSettings {
            launch_at_login: c.general.launch_at_login,
            notify_finished: c.general.notify_finished,
            notify_errors: c.general.notify_errors,
            notify_goal: c.general.notify_goal,
            menu_bar_show_speed: c.general.menu_bar_show_speed,
            menu_bar_split_by_tracker: c.general.menu_bar_split_by_tracker,
            prevent_sleep_while_downloading: c.general.prevent_sleep_while_downloading,
            keep_awake_for_agents: c.general.keep_awake_for_agents,
            on_battery: match c.general.on_battery {
                OnBattery::KeepGoing => OnBatteryMode::KeepGoing,
                OnBattery::Limit => OnBatteryMode::Limit,
                OnBattery::Pause => OnBatteryMode::Pause,
            },
            play_with: c.general.play_with.clone(),
        },
        transfers: TransferSettings {
            download_limit: c.transfers.download_limit,
            upload_limit: c.transfers.upload_limit,
            alt_download_limit: c.transfers.alt.download_limit,
            alt_upload_limit: c.transfers.alt.upload_limit,
            schedule_enabled: c.transfers.alt.schedule.enabled,
            schedule_days: days_to(c.transfers.alt.schedule.days),
            schedule_from_minute: u32::from(c.transfers.alt.schedule.from.0),
            schedule_to_minute: u32::from(c.transfers.alt.schedule.to.0),
            max_active_downloads: c.transfers.max_active_downloads,
            max_connections_per_host: c.transfers.max_connections_per_host,
            large_torrent_gb: c.transfers.large_torrent_gb,
            start_delay_secs: c.transfers.start_delay_secs,
            private_min_seed_secs: c.transfers.private_min_seed_secs,
            idle_min_upload_bytes: c.transfers.idle_min_upload_bytes,
            idle_window_hours: c.transfers.idle_window_hours,
            ask_before_adding: match c.transfers.ask_before_adding {
                AskBeforeAdding::Never => AskMode::Never,
                AskBeforeAdding::MultiFile => AskMode::MultiFile,
                AskBeforeAdding::Always => AskMode::Always,
            },
        },
        folders: FolderSettings {
            download_dir: c.folders.download_dir.clone(),
            incomplete_dir: c.folders.incomplete_dir.clone(),
            categories: CATEGORIES
                .iter()
                .map(|&cat| {
                    let o = c.folders.categories.get(cat);
                    CategoryLocationSetting {
                        category: category_to(cat),
                        incomplete_dir: o.incomplete_dir.clone(),
                        finished_dir: o.finished_dir.clone(),
                    }
                })
                .collect(),
            by_status: c.folders.by_status,
            torrent_after_add: after_to(c.folders.torrent_after_add),
            archive_dir: c.folders.archive_dir.clone(),
            watch: c.folders.watch.iter().map(watch_to).collect(),
            skip_junk: c.detection.skip_junk,
            ask_when_unsure: c.detection.ask_when_unsure,
            confidence_threshold: c.detection.confidence_threshold,
            online_lookup: c.detection.online_lookup,
        },
        network: NetworkSettings {
            listen_port: c.network.listen_port,
            allow_lan_trackers: c.network.allow_lan_trackers,
            port_mapping: c.network.upnp || c.network.natpmp,
            dht: c.network.dht,
            pex: c.network.pex,
            max_connections: c.network.max_connections,
            max_connections_per_torrent: c.network.max_connections_per_torrent,
            encryption: match c.network.encryption {
                Encryption::Off => EncryptionSetting::Off,
                Encryption::Prefer => EncryptionSetting::Prefer,
                Encryption::Require => EncryptionSetting::Require,
            },
            utp: c.network.utp,
        },
        agents: AgentSettings {
            permission: match c.agents.permission {
                Permission::Off => AgentPermission::Off,
                Permission::ReadOnly => AgentPermission::ReadOnly,
                Permission::Control => AgentPermission::Control,
                Permission::Full => AgentPermission::Full,
            },
            notify_changes: c.agents.notify_changes,
        },
        updates: UpdatePreferences {
            check: c.updates.check,
            auto_install: c.updates.auto_install,
            dev_builds: c.updates.dev_builds,
            dev_folder: c.updates.dev_folder.clone(),
        },
        advanced: AdvancedSettings {
            write_cache_mib: c.advanced.write_cache_mib,
            preallocation: match c.advanced.preallocation {
                Preallocation::Sparse => PreallocationMode::Sparse,
                Preallocation::Full => PreallocationMode::Full,
            },
            verify_on_completion: c.advanced.verify_on_completion,
            background_scrub: c.advanced.background_scrub,
            developer_mode: c.advanced.developer_mode,
        },
    }
}

/// Writes the fields of `s` into `c`; everything else in `c` stays as it is.
pub(crate) fn apply_to_config(s: &AppSettings, c: &mut Config) {
    let g = &s.general;
    c.general.launch_at_login = g.launch_at_login;
    c.general.notify_finished = g.notify_finished;
    c.general.notify_errors = g.notify_errors;
    c.general.notify_goal = g.notify_goal;
    c.general.menu_bar_show_speed = g.menu_bar_show_speed;
    c.general.menu_bar_split_by_tracker = g.menu_bar_split_by_tracker;
    c.general.prevent_sleep_while_downloading = g.prevent_sleep_while_downloading;
    c.general.keep_awake_for_agents = g.keep_awake_for_agents;
    c.general.play_with = g.play_with.clone();
    c.general.on_battery = match g.on_battery {
        OnBatteryMode::KeepGoing => OnBattery::KeepGoing,
        OnBatteryMode::Limit => OnBattery::Limit,
        OnBatteryMode::Pause => OnBattery::Pause,
    };

    let t = &s.transfers;
    c.transfers.download_limit = t.download_limit;
    c.transfers.upload_limit = t.upload_limit;
    c.transfers.alt.download_limit = t.alt_download_limit;
    c.transfers.alt.upload_limit = t.alt_upload_limit;
    c.transfers.alt.schedule.enabled = t.schedule_enabled;
    c.transfers.alt.schedule.days = days_from(t.schedule_days);
    c.transfers.alt.schedule.from = TimeOfDay(t.schedule_from_minute.min(1439) as u16);
    c.transfers.alt.schedule.to = TimeOfDay(t.schedule_to_minute.min(1439) as u16);
    c.transfers.max_active_downloads = t.max_active_downloads;
    c.transfers.max_connections_per_host = t.max_connections_per_host;
    c.transfers.large_torrent_gb = t.large_torrent_gb;
    c.transfers.start_delay_secs = t.start_delay_secs.min(seedwell_state::config::MAX_START_DELAY_SECS);
    c.transfers.private_min_seed_secs = t.private_min_seed_secs.min(seedwell_state::duration::MAX_SECS);
    c.transfers.idle_min_upload_bytes = t.idle_min_upload_bytes.min(rules::MAX_IDLE_BYTES);
    c.transfers.idle_window_hours = t.idle_window_hours.clamp(1, rules::MAX_IDLE_HOURS);
    c.transfers.ask_before_adding = match t.ask_before_adding {
        AskMode::Never => AskBeforeAdding::Never,
        AskMode::MultiFile => AskBeforeAdding::MultiFile,
        AskMode::Always => AskBeforeAdding::Always,
    };

    let f = &s.folders;
    c.folders.download_dir = f.download_dir.clone();
    c.folders.incomplete_dir = f.incomplete_dir.clone();
    for o in &f.categories {
        let slot = c.folders.categories.get_mut(category_from(o.category));
        slot.incomplete_dir = o.incomplete_dir.clone().filter(|d| !d.trim().is_empty());
        slot.finished_dir = o.finished_dir.clone().filter(|d| !d.trim().is_empty());
    }
    c.folders.by_status = f.by_status;
    c.folders.torrent_after_add = after_from(f.torrent_after_add);
    c.folders.archive_dir = f.archive_dir.clone();
    c.folders.watch = f
        .watch
        .iter()
        .map(|w| WatchFolder {
            path: w.path.clone(),
            enabled: w.enabled,
            mode: match w.mode {
                WatchModeSetting::Auto => WatchMode::Auto,
                WatchModeSetting::Ask => WatchMode::Ask,
            },
            after_add: after_from(w.after_add),
            archive_dir: w.archive_dir.clone(),
            category: w.category.map(category_from),
            rule: w.rule.clone(),
            since: w.since,
        })
        .collect();
    c.detection.skip_junk = f.skip_junk;
    c.detection.ask_when_unsure = f.ask_when_unsure;
    c.detection.confidence_threshold = f.confidence_threshold;
    c.detection.online_lookup = f.online_lookup;

    let n = &s.network;
    c.network.listen_port = n.listen_port;
    c.network.allow_lan_trackers = n.allow_lan_trackers;
    c.network.upnp = n.port_mapping;
    c.network.natpmp = n.port_mapping;
    c.network.dht = n.dht;
    c.network.pex = n.pex;
    c.network.max_connections = n.max_connections;
    c.network.max_connections_per_torrent = n.max_connections_per_torrent;
    c.network.encryption = match n.encryption {
        EncryptionSetting::Off => Encryption::Off,
        EncryptionSetting::Prefer => Encryption::Prefer,
        EncryptionSetting::Require => Encryption::Require,
    };
    c.network.utp = n.utp;
    // `lsd` (BEP 14) and `ipv6` have no engine implementation yet: the keys stay in config.toml
    // untouched and the app shows no control for them (SPEC 5.2).

    c.agents.permission = match s.agents.permission {
        AgentPermission::Off => Permission::Off,
        AgentPermission::ReadOnly => Permission::ReadOnly,
        AgentPermission::Control => Permission::Control,
        AgentPermission::Full => Permission::Full,
    };
    c.agents.notify_changes = s.agents.notify_changes;
    c.updates.check = s.updates.check;
    c.updates.auto_install = s.updates.auto_install;
    c.updates.dev_builds = s.updates.dev_builds;
    c.updates.dev_folder = s.updates.dev_folder.clone();

    c.advanced.write_cache_mib = s.advanced.write_cache_mib;
    c.advanced.preallocation = match s.advanced.preallocation {
        PreallocationMode::Sparse => Preallocation::Sparse,
        PreallocationMode::Full => Preallocation::Full,
    };
    c.advanced.verify_on_completion = s.advanced.verify_on_completion;
    c.advanced.background_scrub = s.advanced.background_scrub;
    c.advanced.developer_mode = s.advanced.developer_mode;
}

// ---------------------------------------------------------------- rules

#[derive(Clone, Copy, Debug, PartialEq, uniffi::Enum)]
pub enum GoalKind {
    StopWhenFinished,
    /// (Not `Ratio`: in C# a variant becomes a nested type, and `Ratio` would clash with the `ratio` field of the
    /// combined variants below.)
    RatioOnly { ratio: f64 },
    Time { secs: u64 },
    RatioOrTime { ratio: f64, secs: u64 },
    RatioAndTime { ratio: f64, secs: u64 },
    Forever,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum OnGoalAction {
    StopKeep,
    RemoveKeepFiles,
    RemoveDeleteFiles,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PrivateMatch {
    Any,
    PrivateOnly,
    PublicOnly,
}

/// One rule of the ordered list (SPEC §7). An unset action falls back to the Default rule.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RuleRecord {
    /// Empty for a new rule: the id is made from the name on save.
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Tracker profile ids; `public` = torrents without a profile. Empty = any tracker.
    pub tracker_ids: Vec<String>,
    pub private_match: PrivateMatch,
    /// Empty = any content type.
    pub categories: Vec<Category>,
    pub goal: Option<GoalKind>,
    pub min_seed_secs: Option<u64>,
    pub priority: Option<Priority>,
    pub on_goal: Option<OnGoalAction>,
    /// Finished-location override, a plain folder (SPEC §7A.4: rule > category > app default).
    pub finished_location: Option<String>,
    /// Bytes per second; `None` = the Default rule's; 0 = unlimited.
    pub up_limit: Option<u64>,
    /// The inactive stop condition (SPEC §7.5): `None` = the global setting, `Some(0)` = off for
    /// this rule, otherwise stop below this many bytes uploaded in `idle_hours`.
    #[uniffi(default = None)]
    pub idle_below_bytes: Option<u64>,
    /// Window of `idle_below_bytes`, hours of seeding.
    #[uniffi(default = 150)]
    pub idle_hours: u32,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DefaultRuleRecord {
    pub goal: GoalKind,
    pub min_seed_secs: Option<u64>,
    pub priority: Priority,
    pub on_goal: OnGoalAction,
    pub finished_location: Option<String>,
    pub up_limit: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RulesDoc {
    /// Checked top to bottom; the first match wins.
    pub rules: Vec<RuleRecord>,
    /// Always last, cannot be deleted or moved.
    pub default_rule: DefaultRuleRecord,
    /// The user's own content groups (Folders by content), in order: the first that matches a torrent is its group.
    #[uniffi(default = [])]
    pub content: Vec<ContentGroupRecord>,
}

/// A content group of Settings › Rules › Folders by content (SPEC §7.1): the user's own kind of content ("Reality"),
/// matched by name terms, with its own folders and, optionally, seeding.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ContentGroupRecord {
    /// Its id, name, on/off, further conditions (trackers, private, content types), seeding actions and Finished
    /// folder (`finished_location`), as a rule has them. Its seeding fields are laid over the Seeding rules' field by
    /// field; its minimum seed time can only lengthen theirs.
    pub rule: RuleRecord,
    /// One of the icon ids `content_icons()` lists.
    pub icon: String,
    /// Name terms: a torrent matches when any is in its name (case, accents, spaces and punctuation ignored).
    pub terms: Vec<String>,
    /// Its own Incomplete folder.
    pub incomplete_location: Option<String>,
}

/// One torrent a rule's preview found ("Below.Deck.S11E02 · seeding from TL").
#[derive(Clone, Debug, PartialEq, Eq, Hash, uniffi::Record)]
pub struct RulePreviewMatch {
    pub name: String,
    /// What else decides for it, in words; empty when nothing.
    pub note: String,
}

/// "Applies to 44 torrents. Saving changes 3."
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct RulePreview {
    pub affected: u32,
    /// Torrents whose goal, priority or limit would change if this were saved.
    pub changed: u32,
    /// Plain-language description of the most common change, empty when none.
    pub change_note: String,
    /// The first torrents it applies to, by name (at most 50), so a too-short name term shows its false matches.
    #[uniffi(default = [])]
    pub matches: Vec<RulePreviewMatch>,
}

fn goal_to(g: rules::SeedingGoal) -> GoalKind {
    use rules::SeedingGoal as G;
    match g {
        G::StopWhenFinished => GoalKind::StopWhenFinished,
        G::Ratio { ratio } => GoalKind::RatioOnly { ratio },
        G::Time { time } => GoalKind::Time { secs: time.0 },
        G::RatioOrTime { ratio, time } => GoalKind::RatioOrTime { ratio, secs: time.0 },
        G::RatioAndTime { ratio, time } => GoalKind::RatioAndTime { ratio, secs: time.0 },
        G::Forever => GoalKind::Forever,
    }
}

fn goal_from(g: GoalKind) -> rules::SeedingGoal {
    use rules::SeedingGoal as G;
    match g {
        GoalKind::StopWhenFinished => G::StopWhenFinished,
        GoalKind::RatioOnly { ratio } => G::Ratio { ratio },
        GoalKind::Time { secs } => G::Time { time: Secs(secs) },
        GoalKind::RatioOrTime { ratio, secs } => G::RatioOrTime { ratio, time: Secs(secs) },
        GoalKind::RatioAndTime { ratio, secs } => G::RatioAndTime { ratio, time: Secs(secs) },
        GoalKind::Forever => G::Forever,
    }
}

fn on_goal_to(a: OnGoal) -> OnGoalAction {
    match a {
        OnGoal::StopKeep => OnGoalAction::StopKeep,
        OnGoal::RemoveKeepFiles => OnGoalAction::RemoveKeepFiles,
        OnGoal::RemoveDeleteFiles => OnGoalAction::RemoveDeleteFiles,
    }
}

fn on_goal_from(a: OnGoalAction) -> OnGoal {
    match a {
        OnGoalAction::StopKeep => OnGoal::StopKeep,
        OnGoalAction::RemoveKeepFiles => OnGoal::RemoveKeepFiles,
        OnGoalAction::RemoveDeleteFiles => OnGoal::RemoveDeleteFiles,
    }
}

fn rule_to(r: &Rule) -> RuleRecord {
    RuleRecord {
        id: r.id.clone(),
        name: r.name.clone(),
        enabled: r.enabled,
        tracker_ids: r.when.tracker.clone(),
        private_match: match r.when.private {
            None => PrivateMatch::Any,
            Some(true) => PrivateMatch::PrivateOnly,
            Some(false) => PrivateMatch::PublicOnly,
        },
        categories: r.when.category.iter().copied().map(category_to).collect(),
        goal: r.goal.map(goal_to),
        min_seed_secs: r.min_seed_time.map(|s| s.0),
        priority: r.priority.map(prio_to),
        on_goal: r.on_goal.map(on_goal_to),
        finished_location: r.finished_dir.clone(),
        up_limit: r.up_limit,
        idle_below_bytes: r.stop_when_idle.map(|i| i.stop().map_or(0, |s| s.below)),
        idle_hours: r.stop_when_idle.and_then(|i| i.stop()).map_or(rules::DEFAULT_IDLE_HOURS, |s| s.hours),
    }
}

pub(crate) fn rule_from(r: &RuleRecord) -> Rule {
    Rule {
        id: r.id.clone(),
        name: r.name.clone(),
        enabled: r.enabled,
        when: Match {
            tracker: r.tracker_ids.clone(),
            private: match r.private_match {
                PrivateMatch::Any => None,
                PrivateMatch::PrivateOnly => Some(true),
                PrivateMatch::PublicOnly => Some(false),
            },
            category: r.categories.iter().copied().map(category_from).collect(),
        },
        goal: r.goal.map(goal_from),
        min_seed_time: r.min_seed_secs.filter(|s| *s > 0).map(Secs),
        priority: r.priority.map(prio_from),
        on_goal: r.on_goal.map(on_goal_from),
        finished_dir: r.finished_location.clone().filter(|t| !t.trim().is_empty()),
        up_limit: r.up_limit,
        stop_when_idle: r.idle_below_bytes.map(|b| {
            if b == 0 {
                rules::IdleSetting::Off
            } else {
                rules::IdleSetting::On(rules::IdleStop { below: b, hours: r.idle_hours })
            }
        }),
    }
}

fn default_to(d: &DefaultRule) -> DefaultRuleRecord {
    DefaultRuleRecord {
        goal: goal_to(d.goal),
        min_seed_secs: d.min_seed_time.map(|s| s.0),
        priority: prio_to(d.priority),
        on_goal: on_goal_to(d.on_goal),
        finished_location: d.finished_dir.clone(),
        up_limit: d.up_limit,
    }
}

fn apply_default(d: &DefaultRuleRecord, out: &mut DefaultRule) {
    out.goal = goal_from(d.goal);
    out.min_seed_time = d.min_seed_secs.filter(|s| *s > 0).map(Secs);
    out.priority = prio_from(d.priority);
    out.on_goal = on_goal_from(d.on_goal);
    out.finished_dir = d.finished_location.clone().filter(|t| !t.trim().is_empty());
    out.up_limit = d.up_limit;
}

fn content_to(c: &ContentRule) -> ContentGroupRecord {
    let rule = Rule {
        id: c.id.clone(),
        name: c.name.clone(),
        enabled: c.enabled,
        when: c.when.clone(),
        goal: c.goal,
        min_seed_time: c.min_seed_time,
        stop_when_idle: c.stop_when_idle,
        priority: c.priority,
        on_goal: c.on_goal,
        finished_dir: c.finished_dir.clone(),
        up_limit: c.up_limit,
    };
    ContentGroupRecord { rule: rule_to(&rule), icon: c.icon.clone(), terms: c.terms.clone(), incomplete_location: c.incomplete_dir.clone() }
}

/// A group as saved: empty terms dropped, an empty folder is none.
pub(crate) fn content_from(g: &ContentGroupRecord) -> ContentRule {
    let r = rule_from(&g.rule);
    ContentRule {
        id: r.id,
        name: r.name,
        enabled: r.enabled,
        icon: g.icon.clone(),
        terms: g.terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).map(str::to_owned).collect(),
        when: r.when,
        incomplete_dir: g.incomplete_location.clone().filter(|t| !t.trim().is_empty()),
        finished_dir: r.finished_dir,
        goal: r.goal,
        min_seed_time: r.min_seed_time,
        stop_when_idle: r.stop_when_idle,
        priority: r.priority,
        on_goal: r.on_goal,
        up_limit: r.up_limit,
    }
}

pub(crate) fn rules_to_doc(set: &RuleSet) -> RulesDoc {
    RulesDoc {
        rules: set.rules.iter().map(rule_to).collect(),
        default_rule: default_to(&set.default),
        content: set.content.iter().map(content_to).collect(),
    }
}

// ---------------------------------------------------------------- tracker profiles

/// A tracker profile (SPEC §7E.1): a name and the announce URLs that belong to it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ProfileRecord {
    /// Empty for a new profile: the id is made from the name on save.
    pub id: String,
    pub name: String,
    /// Announce URLs or host patterns. Passkeys are dropped.
    pub urls: Vec<String>,
    /// Rule applied to this tracker's torrents.
    pub rule: Option<String>,
    pub color: Option<String>,
    pub icon: Option<String>,
    /// One shared download cap for all of this tracker's torrents, bytes/s; `None` = unlimited.
    pub down_limit: Option<u64>,
    /// One shared upload cap for all of this tracker's torrents, bytes/s; `None` = unlimited.
    pub up_limit: Option<u64>,
    /// This tracker's own incomplete folder (SPEC §7A.4); `None` = same as Settings.
    #[uniffi(default = None)]
    pub incomplete_dir: Option<String>,
    /// This tracker's own finished folder; `None` = same as Settings.
    #[uniffi(default = None)]
    pub finished_dir: Option<String>,
    /// Per-category folders of this tracker; a category not listed (or with both `None`) follows
    /// the tracker-wide folders.
    #[uniffi(default = [])]
    pub categories: Vec<CategoryLocationSetting>,
    /// Hidden mode (SPEC §7E.5): left out of the Downloads and Sharing tabs, the menu and the
    /// sidebar; opened from Settings.
    #[uniffi(default = false)]
    pub hidden: bool,
    /// With `hidden`: only the seeding torrents are hidden.
    #[uniffi(default = false)]
    pub hide_only_seeding: bool,
    /// Peer exchange (BEP 11) is allowed for this tracker's private torrents (SPEC §7B.4). Off by default.
    #[uniffi(default = false)]
    pub allow_pex: bool,
}

pub(crate) fn profile_to(p: &Profile) -> ProfileRecord {
    ProfileRecord {
        id: p.id.clone(),
        name: p.name.clone(),
        urls: p.urls.iter().map(|u| u.as_str().to_string()).collect(),
        rule: p.rule.clone(),
        color: p.color.clone(),
        icon: p.icon.clone(),
        down_limit: p.down_cap(),
        up_limit: p.up_cap(),
        incomplete_dir: p.location.incomplete_dir.clone(),
        finished_dir: p.location.finished_dir.clone(),
        categories: CATEGORIES
            .iter()
            .map(|&cat| {
                let o = p.categories.get(cat);
                CategoryLocationSetting {
                    category: category_to(cat),
                    incomplete_dir: o.incomplete_dir.clone(),
                    finished_dir: o.finished_dir.clone(),
                }
            })
            .filter(|o| o.incomplete_dir.is_some() || o.finished_dir.is_some())
            .collect(),
        hidden: p.hidden,
        hide_only_seeding: p.hide_only_seeding,
        allow_pex: p.allow_pex,
    }
}

// ---------------------------------------------------------------- the store

fn slug(name: &str, fallback: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-');
    let mut s = if s.is_empty() { fallback.to_string() } else { s.to_string() };
    s.truncate(48);
    s
}

fn unique_id(base: String, taken: &dyn Fn(&str) -> bool) -> String {
    if !taken(&base) && !["public", "other-private", "all"].contains(&base.as_str()) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken(c))
        .unwrap_or(base)
}

/// One field, three ways: `mine` where the host changed it (it differs from `base`, what the host read), else `cur`
/// (the file's value now).
fn pick<T: PartialEq + Clone>(mine: &T, base: &T, cur: &T) -> T {
    if mine != base { mine.clone() } else { cur.clone() }
}

/// A record of the view model, field by field ([`pick`]). The struct literal names every field, so a field added to
/// the record and not here does not compile.
macro_rules! pick_fields {
    ($ty:ident { $($f:ident),* $(,)? }, $m:expr, $b:expr, $c:expr) => {
        $ty { $($f: pick(&$m.$f, &$b.$f, &$c.$f)),* }
    };
}

/// The per-category locations: entry by entry, field by field, while all three list the same categories in the same
/// order (always, as [`from_config`] makes them); else the list as a whole.
fn pick_categories(mine: &[CategoryLocationSetting], base: &[CategoryLocationSetting], cur: &[CategoryLocationSetting]) -> Vec<CategoryLocationSetting> {
    let same = |a: &[CategoryLocationSetting], b: &[CategoryLocationSetting]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.category == y.category);
    if !(same(mine, base) && same(base, cur)) {
        return pick(&mine.to_vec(), &base.to_vec(), &cur.to_vec());
    }
    mine.iter()
        .zip(base)
        .zip(cur)
        .map(|((m, b), c)| CategoryLocationSetting {
            category: c.category,
            incomplete_dir: pick(&m.incomplete_dir, &b.incomplete_dir, &c.incomplete_dir),
            finished_dir: pick(&m.finished_dir, &b.finished_dir, &c.finished_dir),
        })
        .collect()
}

/// The settings a host edited (`mine`, from `base`, what it read or last saved) on `cur` (the settings as they are
/// now): each field the host changed takes its value, every other keeps `cur`'s, so a change made elsewhere meanwhile
/// (the menu's speed limit, an agent's `settings set`, a category's folder cleared) is kept, and a value the host
/// cleared stays cleared. Typed, field by field: every field of the view model, none skipped.
pub(crate) fn merge_settings(mine: &AppSettings, base: &AppSettings, cur: &AppSettings) -> AppSettings {
    let (m, b, c) = (&mine.folders, &base.folders, &cur.folders);
    AppSettings {
        general: pick_fields!(
            GeneralSettings {
                launch_at_login,
                notify_finished,
                notify_errors,
                notify_goal,
                menu_bar_show_speed,
                menu_bar_split_by_tracker,
                prevent_sleep_while_downloading,
                keep_awake_for_agents,
                on_battery,
                play_with,
            },
            mine.general,
            base.general,
            cur.general
        ),
        transfers: pick_fields!(
            TransferSettings {
                download_limit,
                upload_limit,
                alt_download_limit,
                alt_upload_limit,
                schedule_enabled,
                schedule_days,
                schedule_from_minute,
                schedule_to_minute,
                max_active_downloads,
                max_connections_per_host,
                ask_before_adding,
                large_torrent_gb,
                start_delay_secs,
                private_min_seed_secs,
                idle_min_upload_bytes,
                idle_window_hours,
            },
            mine.transfers,
            base.transfers,
            cur.transfers
        ),
        folders: FolderSettings {
            download_dir: pick(&m.download_dir, &b.download_dir, &c.download_dir),
            incomplete_dir: pick(&m.incomplete_dir, &b.incomplete_dir, &c.incomplete_dir),
            categories: pick_categories(&m.categories, &b.categories, &c.categories),
            by_status: pick(&m.by_status, &b.by_status, &c.by_status),
            torrent_after_add: pick(&m.torrent_after_add, &b.torrent_after_add, &c.torrent_after_add),
            archive_dir: pick(&m.archive_dir, &b.archive_dir, &c.archive_dir),
            watch: pick(&m.watch, &b.watch, &c.watch),
            skip_junk: pick(&m.skip_junk, &b.skip_junk, &c.skip_junk),
            ask_when_unsure: pick(&m.ask_when_unsure, &b.ask_when_unsure, &c.ask_when_unsure),
            confidence_threshold: pick(&m.confidence_threshold, &b.confidence_threshold, &c.confidence_threshold),
            online_lookup: pick(&m.online_lookup, &b.online_lookup, &c.online_lookup),
        },
        network: pick_fields!(
            NetworkSettings {
                listen_port,
                allow_lan_trackers,
                port_mapping,
                dht,
                pex,
                max_connections,
                max_connections_per_torrent,
                encryption,
                utp,
            },
            mine.network,
            base.network,
            cur.network
        ),
        agents: pick_fields!(AgentSettings { permission, notify_changes }, mine.agents, base.agents, cur.agents),
        updates: pick_fields!(UpdatePreferences { check, auto_install, dev_builds, dev_folder }, mine.updates, base.updates, cur.updates),
        advanced: pick_fields!(
            AdvancedSettings { write_cache_mib, preallocation, verify_on_completion, background_scrub, developer_mode },
            mine.advanced,
            base.advanced,
            cur.advanced
        ),
    }
}

fn problems(errs: &[FieldError]) -> CoreError {
    CoreError::Invalid { problems: errs.iter().map(ToString::to_string).collect() }
}

fn doc_err(e: &DocError) -> CoreError {
    match e {
        DocError::Invalid { errors, .. } => problems(errors),
        other => CoreError::Failed { message: other.to_string() },
    }
}

/// The three documents of one state directory.
pub struct SettingsStore {
    cfg: CachedDoc<Config>,
    rules: CachedDoc<RuleSet>,
    profiles: CachedDoc<TrackerProfiles>,
}

/// What tells a file's versions apart without reading it: its size, modification time and (on Unix) inode and
/// change time, which a save (a new file renamed into place) and any write change. Windows has neither inode nor
/// change time: a file copied over the settings with its size and modification time kept (`robocopy /COPY:DAT`,
/// `cp -p` from another copy of the same size) is not seen until the next save or other edit. On Unix the change time
/// still moves.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(Stamp {
        len: m.len(),
        modified: m.modified().ok(),
        #[cfg(unix)]
        ino: m.ino(),
        #[cfg(unix)]
        ctime: (m.ctime(), m.ctime_nsec()),
    })
}

/// How old a settings file must be before its contents are kept ([`CachedDoc`]).
const SETTLED: std::time::Duration = std::time::Duration::from_secs(2);

/// A document as last read, kept while its file stays the same ([`Stamp`]). The hosts read the settings on their UI
/// thread (each Settings tab drawn, the update center's refresh, a settings event): without this, every one of those
/// reads and parsed the file. A file that could not be used as it is (missing, salvaged, broken) is never kept: it is
/// read again each time, as before, so its notes and fallbacks stay current.
struct CachedDoc<T: seedwell_state::Document> {
    store: DocStore<T>,
    last: std::sync::Mutex<Option<(Stamp, seedwell_state::Loaded<T>)>>,
    /// How often the file was read and parsed (tests).
    reads: std::sync::atomic::AtomicUsize,
    /// Tests: while set, a save waits before it writes (as on a slow disk), with [`CachedDoc::writing`] set.
    #[cfg(test)]
    hold: std::sync::atomic::AtomicBool,
    /// Tests: a save is waiting at [`CachedDoc::hold`].
    #[cfg(test)]
    writing: std::sync::atomic::AtomicBool,
}

impl<T: seedwell_state::Document> CachedDoc<T> {
    fn new(dir: &Path) -> Self {
        CachedDoc {
            store: DocStore::<T>::new(dir),
            last: std::sync::Mutex::new(None),
            reads: Default::default(),
            #[cfg(test)]
            hold: Default::default(),
            #[cfg(test)]
            writing: Default::default(),
        }
    }

    fn load(&self) -> seedwell_state::Loaded<T> {
        let before = stamp(self.store.path());
        if let (Some(now), Some((was, loaded))) = (&before, self.last.lock().unwrap_or_else(|p| p.into_inner()).as_ref())
            && now == was
        {
            return loaded.clone();
        }
        // Read without holding the lock (another reader never waits for this one's disk).
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let loaded = self.store.load();
        // Kept only when the file is the one read (unchanged across the read: a write meanwhile is read next time), and
        // written at least `SETTLED` ago: a file system whose clock ticks coarsely (or has no inode, Windows) could give an
        // edit of the same length right after the last write the same stamp.
        if let Some(was) = before
            && was.modified.and_then(|m| m.elapsed().ok()).is_some_and(|age| age >= SETTLED)
            && loaded.source == seedwell_state::LoadSource::File
            && stamp(self.store.path()).as_ref() == Some(&was)
        {
            *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some((was, loaded.clone()));
        }
        loaded
    }

    /// Reads the document, lets `change` change it (`false`: nothing changed, nothing saved) and saves it, with no
    /// other save or update between the read and the save: two at once (the Limit Speed toggle and the proxy's key
    /// test) each keep the other's change. A plain read never waits for this. The document as it is after.
    ///
    /// The file's lock is [`DocStore::update`]'s, the same for every store of the file in this process (the control
    /// server's, the engine's poller): a change made there waits for this one, and this one for it. It is never held by
    /// what a read takes: a save writes three synced files (the backup, a dated copy, the file itself), which took
    /// 347 ms on a loaded Mac, and the hosts read on their UI thread. A read meanwhile gets the file as it was; the copy
    /// it may keep carries the old file's stamp, so the next read after the save reads anew.
    fn update<E>(&self, change: impl FnOnce(&mut T) -> Result<bool, E>, failed: impl FnOnce(&DocError) -> E) -> Result<T, E> {
        self.store.update(
            |value| {
                if !change(value)? {
                    return Ok(false);
                }
                *self.last.lock().unwrap_or_else(|p| p.into_inner()) = None;
                #[cfg(test)]
                {
                    use std::sync::atomic::Ordering::SeqCst;
                    self.writing.store(true, SeqCst);
                    while self.hold.load(SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    self.writing.store(false, SeqCst);
                }
                Ok(true)
            },
            |e| failed(&e),
        )
    }
}

impl SettingsStore {
    pub fn new(dir: &Path) -> Self {
        Self { cfg: CachedDoc::new(dir), rules: CachedDoc::new(dir), profiles: CachedDoc::new(dir) }
    }

    pub fn config(&self) -> Config {
        self.cfg.load().value
    }

    /// What loading `config.toml`, `rules.toml` and `trackers.toml` finds, one sentence each and
    /// naming the file (the same lines the engine host logs at start).
    pub fn load_notes(&self) -> Vec<String> {
        let mut v = self.cfg.load().notes();
        v.extend(self.rules.load().notes());
        v.extend(self.profiles.load().notes());
        v
    }

    pub fn load_settings(&self) -> AppSettings {
        from_config(&self.config())
    }

    /// Saves the fields of `s` that differ from `base` (the settings the host read, or last saved, and edited into
    /// `s`): a field the host did not change keeps the file's value, so a change made meanwhile elsewhere (the menu's
    /// speed limit, an agent's `settings set`, the engine's watch-folder stamps) is kept ([`merge_settings`]). Written
    /// as [`Self::save_settings`] writes (the file's unknown keys and what the view model does not carry kept). Nothing
    /// changed: nothing is written.
    pub fn save_settings_since(&self, base: &AppSettings, s: &AppSettings) -> Result<(), CoreError> {
        self.cfg.update(
            |c| {
                let cur = from_config(c);
                let merged = merge_settings(s, base, &cur);
                if merged == cur {
                    return Ok(false);
                }
                apply_to_config(&merged, c);
                let errs = c.validate();
                if !errs.is_empty() {
                    return Err(problems(&errs));
                }
                Ok(true)
            },
            doc_err,
        )?;
        Ok(())
    }

    /// The update preferences (`[updates]`), changed by `change` on the file as it is now: every other setting keeps
    /// the file's value (a speed limit an agent set meanwhile included). Nothing changed: nothing is written.
    pub fn save_updates(&self, change: impl FnOnce(&mut seedwell_state::config::Updates)) -> Result<(), CoreError> {
        self.cfg.update(
            |c| {
                let was = c.updates.clone();
                change(&mut c.updates);
                if c.updates == was {
                    return Ok(false);
                }
                let errs = c.validate();
                if !errs.is_empty() {
                    return Err(problems(&errs));
                }
                Ok(true)
            },
            doc_err,
        )?;
        Ok(())
    }

    /// **Tests:** a save of `config.toml` from here waits before it writes (as on a slow disk) while `on`.
    #[cfg(test)]
    pub(crate) fn test_hold_saves(&self, on: bool) {
        self.cfg.hold.store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// **Tests:** a save of `config.toml` from here waits at [`Self::test_hold_saves`].
    #[cfg(test)]
    pub(crate) fn test_save_held(&self) -> bool {
        self.cfg.writing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The Limit Speed toggle (`transfers.alt.enabled`), kept in `config.toml` as the CLI keeps it: the
    /// engine applies the file again after every change of it, and the next start reads it.
    pub fn save_alt_speed(&self, on: bool) -> Result<(), CoreError> {
        self.cfg.update(|c| Ok(std::mem::replace(&mut c.transfers.alt.enabled, on) != on), doc_err)?;
        Ok(())
    }

    /// The speed limits (`transfers.download_limit` and `upload_limit`, bytes a second, 0 = none), as the menu's limit
    /// sets them.
    pub fn save_limits(&self, down: u64, up: u64) -> Result<(), CoreError> {
        self.cfg.update(
            |c| {
                let was = (c.transfers.download_limit, c.transfers.upload_limit);
                (c.transfers.download_limit, c.transfers.upload_limit) = (down, up);
                Ok(was != (down, up))
            },
            doc_err,
        )?;
        Ok(())
    }

    /// The torrent proxy's settings (`network.proxy`, SPEC §7H): on or off, the kind, a custom proxy's host and port.
    /// Never the key, which is in the secret store.
    pub fn save_proxy(&self, p: &seedwell_state::config::TorrentProxy) -> Result<(), CoreError> {
        self.cfg.update(|c| Ok(std::mem::replace(&mut c.network.proxy, p.clone()) != *p), doc_err)?;
        Ok(())
    }

    pub fn load_rules_set(&self) -> RuleSet {
        self.rules.load().value
    }

    pub fn load_rules(&self) -> RulesDoc {
        rules_to_doc(&self.load_rules_set())
    }

    /// Builds the rule set that saving `doc` would produce (ids made, validation not run).
    pub fn build_rules(&self, doc: &RulesDoc) -> RuleSet {
        self.build_rules_on(self.load_rules_set(), doc)
    }

    /// [`build_rules`](Self::build_rules) on a rule set the caller already read (a call that also needs the saved set
    /// reads the file once, not twice).
    pub fn build_rules_on(&self, mut set: RuleSet, doc: &RulesDoc) -> RuleSet {
        // Every id already given, rules' and groups' alike (one space), and the Default rule's: a new id is made apart
        // from all of them.
        let mut taken: Vec<String> = doc.rules.iter().map(|r| r.id.clone()).chain(doc.content.iter().map(|g| g.rule.id.clone())).filter(|id| !id.is_empty()).collect();
        taken.push("default".into());
        let mut out = Vec::new();
        for r in &doc.rules {
            let mut rule = rule_from(r);
            if rule.id.is_empty() {
                let base = slug(&rule.name, "rule");
                rule.id = unique_id(base, &|c| taken.iter().any(|t| t == c));
                taken.push(rule.id.clone());
            }
            out.push(rule);
        }
        let mut groups = Vec::new();
        for g in &doc.content {
            let mut c = content_from(g);
            if c.id.is_empty() {
                c.id = unique_id(slug(&c.name, "group"), &|x| taken.iter().any(|t| t == x));
                taken.push(c.id.clone());
            }
            groups.push(c);
        }
        set.rules = out;
        set.content = groups;
        apply_default(&doc.default_rule, &mut set.default);
        set
    }

    pub fn save_rules(&self, doc: &RulesDoc) -> Result<RulesDoc, CoreError> {
        let set = self.rules.update(
            |set| {
                *set = self.build_rules_on(std::mem::take(set), doc);
                let errs = set.validate();
                if !errs.is_empty() {
                    return Err(problems(&errs));
                }
                Ok(true)
            },
            doc_err,
        )?;
        Ok(rules_to_doc(&set))
    }

    /// How often `rules.toml` and `trackers.toml` were read and parsed so far (tests).
    #[cfg(test)]
    pub fn rules_reads(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.rules.reads.load(Relaxed), self.profiles.reads.load(Relaxed))
    }

    pub fn load_profiles_set(&self) -> TrackerProfiles {
        self.profiles.load().value
    }

    pub fn load_profiles(&self) -> Vec<ProfileRecord> {
        self.load_profiles_set().profiles.iter().map(profile_to).collect()
    }

    pub fn save_profiles(&self, list: &[ProfileRecord]) -> Result<Vec<ProfileRecord>, CoreError> {
        let set = self.profiles.update(|set| Self::profiles_from(set, list).map(|()| true), doc_err)?;
        Ok(set.profiles.iter().map(profile_to).collect())
    }

    /// `list` made the profiles of `set` (ids given to new ones), validated.
    fn profiles_from(set: &mut TrackerProfiles, list: &[ProfileRecord]) -> Result<(), CoreError> {
        let mut taken: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for p in list {
            let mut urls = Vec::new();
            for u in &p.urls {
                let u = u.trim();
                if u.is_empty() {
                    continue;
                }
                let pat = UrlPattern::parse(u).map_err(|e| CoreError::Invalid {
                    problems: vec![format!("{}: {e}", p.name)],
                })?;
                // The same address twice is one address.
                if !urls.contains(&pat) {
                    urls.push(pat);
                }
            }
            let id = if p.id.is_empty() {
                unique_id(slug(&p.name, "tracker"), &|c| taken.iter().any(|t| t == c))
            } else {
                p.id.clone()
            };
            taken.push(id.clone());
            let (location, categories) = record_locations(p);
            out.push(Profile {
                id,
                name: p.name.trim().to_string(),
                urls,
                rule: p.rule.clone().filter(|r| !r.is_empty()),
                color: p.color.clone(),
                icon: p.icon.clone(),
                down_limit: p.down_limit.filter(|v| *v != 0),
                up_limit: p.up_limit.filter(|v| *v != 0),
                location,
                categories,
                hidden: p.hidden,
                hide_only_seeding: p.hidden && p.hide_only_seeding,
                allow_pex: p.allow_pex,
            });
        }
        set.profiles = out;
        // A favorite owns the setting of the domains it covers.
        set.prune_pex();
        let errs = set.validate();
        if !errs.is_empty() {
            return Err(problems(&errs));
        }
        Ok(())
    }

    /// Whether peer exchange is allowed for the private torrents of a tracker, by the id the app
    /// knows it by: a favorite's id, an automatic tracker's domain, or `other-private`.
    pub fn tracker_pex(&self, tracker_id: &str) -> bool {
        let set = self.load_profiles_set();
        if set.get(tracker_id).is_some() {
            return set.allows_pex(Some(tracker_id), None);
        }
        match tracker_id {
            "other-private" => set.allows_pex(None, None),
            id => set.allows_pex(None, Some(id)),
        }
    }

    /// Allow or forbid peer exchange for a tracker's private torrents.
    pub fn set_tracker_pex(&self, tracker_id: &str, allow: bool) -> Result<(), CoreError> {
        self.profiles.update(|set| set.set_pex(tracker_id, allow).map(|()| true).map_err(|e| problems(&e)), doc_err)?;
        Ok(())
    }

    /// A ready-to-save profile named after an announce URL's host ("Create tracker profile…").
    pub fn suggest_profile(&self, announce_url: &str) -> Result<ProfileRecord, CoreError> {
        let p = Profile::suggest_from_announce(announce_url)
            .map_err(|e| CoreError::InvalidSource { message: e.to_string() })?;
        let set = self.load_profiles_set();
        let id = unique_id(p.id.clone(), &|c| set.get(c).is_some());
        Ok(ProfileRecord { id: String::new(), ..profile_to(&Profile { id, ..p }) })
    }
}

/// Expands `~` against `$HOME` (which `--home-root` redirects).
pub fn expand_home(p: &str) -> PathBuf {
    if (p == "~" || p.starts_with("~/"))
        && let Some(home) = seedwell_platform::dirs::home() {
            let mut b = home;
            if let Some(rest) = p.strip_prefix("~/") {
                b.push(rest);
            }
            return b;
        }
    PathBuf::from(p)
}

/// How long a folder picker's start is looked for: a disk that does not answer (a network share gone away) never holds
/// the picker up.
const PICKER_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// The folder `path` names (`~` expanded), else its nearest parent that exists, short of the root; `None` for none.
fn nearest_folder(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    let p = expand_home(path.trim());
    let mut at = Some(p.as_path());
    while let Some(d) = at {
        // The root says nothing about where the user meant: the picker's own default is better.
        d.parent()?;
        if d.is_dir() {
            return Some(d.display().to_string());
        }
        at = d.parent();
    }
    None
}

/// Where a folder picker opens for `path` (a field's folder): the folder, else its nearest parent that exists. It
/// looks at the disk on a thread of its own and gives up after a moment (`None`: the picker's own default).
#[uniffi::export]
pub async fn folder_picker_start(path: String) -> Option<String> {
    crate::calls::apart(move || crate::calls::within(PICKER_WAIT, move || nearest_folder(&path)).flatten()).await
}

/// An incomplete and a finished location on different disks (SPEC §7A.4 warning).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct VolumeWarning {
    /// `None` = the app defaults, else the category whose pair crosses.
    pub category: Option<Category>,
    pub incomplete: String,
    pub finished: String,
}

pub(crate) fn volume_warnings(c: &Config) -> Vec<VolumeWarning> {
    seedwell_state::volume::cross_volume_pairs(c)
        .into_iter()
        .map(|p| VolumeWarning {
            category: match p.scope {
                seedwell_state::volume::LocationScope::AppDefault => None,
                seedwell_state::volume::LocationScope::Category(c) => Some(category_to(c)),
            },
            incomplete: p.incomplete,
            finished: p.finished,
        })
        .collect()
}

/// The different-disk pairs among a tracker's own folders (the editor's draft, SPEC §7A.4); the
/// warning's `category` is `None` for the tracker-wide pair.
pub(crate) fn tracker_volume_warnings(c: &Config, rec: &ProfileRecord) -> Vec<VolumeWarning> {
    let (own, cats) = record_locations(rec);
    seedwell_state::volume::tracker_cross_volume_pairs(c, &own, &cats)
        .into_iter()
        .map(|p| VolumeWarning {
            category: match p.scope {
                seedwell_state::volume::LocationScope::AppDefault => None,
                seedwell_state::volume::LocationScope::Category(c) => Some(category_to(c)),
            },
            incomplete: p.incomplete,
            finished: p.finished,
        })
        .collect()
}

/// The folders a [`ProfileRecord`] sets, blanks read as "same as Settings".
fn record_locations(p: &ProfileRecord) -> (seedwell_state::config::LocationOverride, seedwell_state::config::CategoryLocations) {
    let blank = |d: &Option<String>| d.clone().filter(|d| !d.trim().is_empty());
    let mut categories = seedwell_state::config::CategoryLocations::default();
    for o in &p.categories {
        let slot = categories.get_mut(category_from(o.category));
        slot.incomplete_dir = blank(&o.incomplete_dir);
        slot.finished_dir = blank(&o.finished_dir);
    }
    (seedwell_state::config::LocationOverride { incomplete_dir: blank(&p.incomplete_dir), finished_dir: blank(&p.finished_dir) }, categories)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The failure: **a settings change is lost** when changes are made at once. Each reads the settings, changes its
    /// own fields and saves; a read during another's save (three synced files, never waited for by a read) gets the file
    /// before that save, and the later save writes the earlier one's fields back as they were. The writers of
    /// config.toml in the app's process: its settings (the Limit Speed toggle, the proxy, the speed limits the menu
    /// sets, which saved through a store of their own) and the control server's (`seedwell settings set`, an agent's
    /// limits), each with a store of its own. Here the toggle's save is held before it writes and the others start
    /// meanwhile: every change stays. No timing: the toggle's save is let go only once the others have had 2 s to read.
    #[test]
    fn settings_changes_at_once_each_keep_the_others() {
        use std::sync::atomic::Ordering::SeqCst;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SettingsStore::new(dir.path()));
        let mut proxy = store.config().network.proxy;
        assert!(!proxy.enabled);
        proxy.enabled = true;
        store.cfg.hold.store(true, SeqCst);
        let s = store.clone();
        let alt = std::thread::spawn(move || s.save_alt_speed(true));
        while !store.cfg.writing.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let s = store.clone();
        let other = std::thread::spawn(move || s.save_proxy(&proxy));
        let s = store.clone();
        let limits = std::thread::spawn(move || s.save_limits(500_000, 200_000));
        let d = dir.path().to_path_buf();
        let control = std::thread::spawn(move || {
            seedwell_state::DocStore::<Config>::new(&d).update(
                |c| {
                    c.transfers.alt.download_limit = 77_000;
                    Ok::<_, DocError>(true)
                },
                |e| e,
            )
        });
        std::thread::sleep(Duration::from_secs(2));
        store.cfg.hold.store(false, SeqCst);
        alt.join().unwrap().unwrap();
        other.join().unwrap().unwrap();
        limits.join().unwrap().unwrap();
        control.join().unwrap().unwrap();
        let c = SettingsStore::new(dir.path()).config();
        assert!(c.transfers.alt.enabled, "the Limit Speed toggle was lost");
        assert!(c.network.proxy.enabled, "the proxy setting was lost");
        assert_eq!((c.transfers.download_limit, c.transfers.upload_limit), (500_000, 200_000), "the speed limits were lost");
        assert_eq!(c.transfers.alt.download_limit, 77_000, "the control server's change was lost");
    }

    /// The failure: **a Settings window's save puts back a change made elsewhere**. A host holds the settings it read
    /// (until the engine's poller says the file changed: seconds) and saved all of them, so a speed limit set meanwhile
    /// from the menu or by an agent (`seedwell settings set`) went back to what the window read. Here an agent sets the
    /// limit while a snapshot is open, the window saves an unrelated field: the agent's limit stays, the window's field
    /// is saved. And the window's edit not saved yet, rebased on the file read anew, keeps both.
    #[test]
    fn a_settings_save_keeps_a_change_made_elsewhere_since_the_window_read_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let base = store.load_settings();
        let mut mine = base.clone();
        mine.general.notify_finished = !base.general.notify_finished;
        // An agent's `settings set` (the control server's store of the file).
        DocStore::<Config>::new(dir.path())
            .update(
                |c| {
                    c.transfers.download_limit = 123_000;
                    Ok::<_, DocError>(true)
                },
                |e| e,
            )
            .unwrap();
        let onto = store.load_settings();
        let shown = merge_settings(&mine, &base, &onto);
        assert_eq!((shown.transfers.download_limit, shown.general.notify_finished), (123_000, mine.general.notify_finished), "rebased");
        store.save_settings_since(&base, &mine).unwrap();
        let c = SettingsStore::new(dir.path()).config();
        assert_eq!(c.transfers.download_limit, 123_000, "the agent's limit was put back");
        assert_eq!(c.general.notify_finished, mine.general.notify_finished, "the window's change was not saved");
    }

    /// Sets fields of config.toml in `dir` the way another writer does (an agent's `settings set`, the menu).
    fn set_elsewhere(dir: &std::path::Path, change: impl FnOnce(&mut Config)) {
        DocStore::<Config>::new(dir)
            .update(
                |c| {
                    change(c);
                    Ok::<_, DocError>(true)
                },
                |e| e,
            )
            .unwrap();
    }

    /// An absolute folder on this system, as the settings check it: a drive letter in front on Windows.
    fn abs(p: &str) -> String {
        if cfg!(windows) { format!("C:{p}") } else { p.to_string() }
    }

    fn movie(s: &AppSettings) -> &CategoryLocationSetting {
        s.folders.categories.iter().find(|c| c.category == Category::Movie).unwrap()
    }

    fn movie_mut(s: &mut AppSettings) -> &mut CategoryLocationSetting {
        s.folders.categories.iter_mut().find(|c| c.category == Category::Movie).unwrap()
    }

    /// The failure: **a value the window cleared comes back**. A merge over config.toml's serialized form saw no
    /// change where a cleared value is left out of it (the archive folder, a category's finished folder), so the save
    /// said Ok and the file kept the old folder. Here both are set, the window clears them (and changes the download
    /// folder): all three are saved, and a window that clears nothing leaves another's folder as it is.
    #[test]
    fn a_settings_save_clears_the_values_the_window_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        set_elsewhere(dir.path(), |c| {
            c.folders.archive_dir = Some(abs("/Volumes/Archive/torrents"));
            c.folders.categories.get_mut(seedwell_classify::Category::Movie).finished_dir = Some(abs("/Volumes/Films"));
        });
        let base = store.load_settings();
        assert_eq!(movie(&base).finished_dir, Some(abs("/Volumes/Films")));
        let mut mine = base.clone();
        mine.folders.archive_dir = None;
        movie_mut(&mut mine).finished_dir = None;
        mine.folders.download_dir = abs("/Volumes/Downloads");
        store.save_settings_since(&base, &mine).unwrap();
        let c = SettingsStore::new(dir.path()).config();
        assert_eq!(c.folders.archive_dir, None, "the cleared archive folder came back");
        assert_eq!(c.folders.categories.get(seedwell_classify::Category::Movie).finished_dir, None, "the cleared Movies folder came back");
        assert_eq!(c.folders.download_dir, abs("/Volumes/Downloads"));
    }

    /// The failure: **a window's save erases the keys this version does not know** (a newer Seedwell's settings, kept
    /// by every other save): the merge went through the typed config, which does not carry them. Here the file has
    /// keys of a newer version; the window saves a speed limit: they are still in the file.
    #[test]
    fn a_settings_save_keeps_the_keys_a_newer_version_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        store.save_limits(1, 1).unwrap();
        let path = dir.path().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}\n[future_table]\nnew_key = \"kept\"\n")).unwrap();
        let base = store.load_settings();
        let mut mine = base.clone();
        mine.transfers.download_limit = 2_500_000;
        store.save_settings_since(&base, &mine).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("new_key = \"kept\""), "a newer version's key was erased:\n{after}");
        assert_eq!(SettingsStore::new(dir.path()).config().transfers.download_limit, 2_500_000);
    }

    /// The failure: **a folder removed elsewhere fails the window's save, and comes back**. While a Settings window
    /// held the settings, a category's folder was cleared elsewhere (an agent, the other window); the window's save of
    /// an unrelated field could not merge ("could not be merged"), and its reload then showed its own old copy, so the
    /// next save wrote the folder back. Here the save succeeds, the clearing stays, and what the window shows next has
    /// the folder cleared and its own edit kept.
    #[test]
    fn a_folder_cleared_elsewhere_while_a_window_holds_it_stays_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        set_elsewhere(dir.path(), |c| {
            c.folders.categories.get_mut(seedwell_classify::Category::Movie).finished_dir = Some(abs("/Volumes/Films"));
            c.folders.categories.get_mut(seedwell_classify::Category::Movie).incomplete_dir = Some(abs("/Volumes/Partial"));
        });
        let base = store.load_settings();
        let mut mine = base.clone();
        mine.transfers.upload_limit = 750_000;
        set_elsewhere(dir.path(), |c| {
            *c.folders.categories.get_mut(seedwell_classify::Category::Movie) = Default::default();
        });
        let onto = store.load_settings();
        let shown = merge_settings(&mine, &base, &onto);
        assert_eq!((movie(&shown).finished_dir.as_deref(), movie(&shown).incomplete_dir.as_deref()), (None, None), "the window shows the old folders");
        assert_eq!(shown.transfers.upload_limit, 750_000, "the window's edit was dropped");
        store.save_settings_since(&base, &mine).expect("the window's save failed");
        let c = SettingsStore::new(dir.path()).config();
        let m = c.folders.categories.get(seedwell_classify::Category::Movie);
        assert_eq!((m.finished_dir.as_deref(), m.incomplete_dir.as_deref()), (None, None), "the folder cleared elsewhere came back");
        assert_eq!(c.transfers.upload_limit, 750_000);
    }

    /// The failure: **a settings read waits for a save** in progress. The hosts read config.toml on their UI thread
    /// (the proxy icon's model at every refresh, each Settings tab drawn), and a save writes three synced files; on a
    /// loaded Mac the proxy icon's look waited 347 ms for the save its key test made. A read made while a save is held
    /// before it writes answers (with the settings as they were) while the save is still held, and the read after the
    /// save sees what was saved. No timing: a read that waits for the save never answers while it is held (given 10 s).
    #[test]
    fn a_settings_read_never_waits_for_a_save() {
        use std::sync::atomic::Ordering::SeqCst;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(SettingsStore::new(dir.path()));
        assert!(!store.config().transfers.alt.enabled);
        store.cfg.hold.store(true, SeqCst);
        let s = store.clone();
        let save = std::thread::spawn(move || s.save_alt_speed(true));
        while !store.cfg.writing.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let s = store.clone();
        std::thread::spawn(move || {
            let _ = tx.send(s.config().transfers.alt.enabled);
        });
        let read = rx.recv_timeout(Duration::from_secs(10));
        store.cfg.hold.store(false, SeqCst);
        assert_eq!(read, Ok(false), "a read made while a save was held answered only after it (or not as the file was)");
        save.join().unwrap().unwrap();
        assert!(store.config().transfers.alt.enabled, "the read after the save sees it");
    }

    /// Failure: a new rule's id collided with a content group's (ids are one space: the save was refused, or one
    /// shadowed the other), or a group named "Default" took the Default rule's reserved id. New ids are made apart from
    /// every rule's and group's id and from `default`, whichever list is saved first.
    #[test]
    fn new_ids_never_collide_with_groups_rules_or_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut doc = store.load_rules();
        let blank = crate::settings_view::settings_blank_rule;
        doc.content.push(ContentGroupRecord { rule: RuleRecord { id: "reality".into(), name: "Reality".into(), ..blank() }, icon: "tag".into(), terms: vec!["x".into()], incomplete_location: None });
        doc.rules.push(RuleRecord { name: "Reality".into(), ..blank() });
        doc.content.push(ContentGroupRecord { rule: RuleRecord { name: "Default".into(), ..blank() }, icon: "tag".into(), terms: vec!["y".into()], incomplete_location: None });
        doc.rules.push(RuleRecord { name: "Default".into(), ..blank() });
        let set = store.build_rules(&doc);
        assert!(set.validate().is_empty(), "{:?}", set.validate());
        let ids: Vec<&str> = set.rules.iter().map(|r| r.id.as_str()).chain(set.content.iter().map(|c| c.id.as_str())).collect();
        assert!(!ids.contains(&"default"), "{ids:?}");
        assert_eq!(set.content[0].id, "reality", "an id already given stays");
        assert_ne!(set.rules[0].id, "reality");
        let saved = store.save_rules(&doc).unwrap();
        assert_eq!(saved.rules.len() + saved.content.len(), 4);
    }

    /// The failures: the hosts' settings reads (each Settings tab drawn, the update center's refresh, every settings
    /// event) read and parsed config.toml on the UI thread every time; or, the other way, a kept copy hiding an edit
    /// made outside (`seedwell settings set`, a hand edit), even one of the same length right after the last read.
    #[test]
    fn settings_are_read_once_while_the_file_is_unchanged_and_again_after_any_edit() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        assert_eq!(store.config().transfers.max_active_downloads, 3, "the defaults, written");
        // Written a while ago (a file written just now is read each time: see `SETTLED`).
        let path = dir.path().join("config.toml");
        let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(aged).unwrap();
        let _ = store.config();
        let reads = store.cfg.reads.load(Relaxed);
        for _ in 0..20 {
            let _ = (store.config(), store.load_settings(), store.load_notes());
        }
        assert_eq!(store.cfg.reads.load(Relaxed), reads, "the file did not change: it was not read again");

        // A hand edit of the same length, at once.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("max_active_downloads = 3"), "{text}");
        std::fs::write(&path, text.replace("max_active_downloads = 3", "max_active_downloads = 7")).unwrap();
        assert_eq!(store.config().transfers.max_active_downloads, 7, "an edit outside is read");

        // A save through the store, then a broken file: never a kept copy of either.
        let mut s = store.load_settings();
        s.transfers.max_active_downloads = 5;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        assert_eq!(store.config().transfers.max_active_downloads, 5);
        std::fs::write(&path, "this is [not toml").unwrap();
        let notes = store.load_notes();
        assert!(!notes.is_empty(), "a broken file is noted, not hidden by the last good copy");
    }

    #[test]
    fn a_folder_picker_starts_at_the_folder_or_its_nearest_parent_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let movies = dir.path().join("Movies");
        std::fs::create_dir(&movies).unwrap();
        let start = |p: &std::path::Path| crate::calls::testing::wait(folder_picker_start(p.display().to_string()));
        assert_eq!(start(&movies), Some(movies.display().to_string()));
        assert_eq!(start(&movies.join("gone/deeper")), Some(movies.display().to_string()), "the nearest parent that exists");
        assert_eq!(start(std::path::Path::new("/")), None, "not the root");
        assert_eq!(crate::calls::testing::wait(folder_picker_start("  ".into())), None);
    }

    #[test]
    fn settings_round_trip_keeps_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        s.transfers.upload_limit = 5_000_000;
        s.general.notify_goal = true;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        let again = store.load_settings();
        assert_eq!(again.transfers.upload_limit, 5_000_000);
        assert!(again.general.notify_goal);
        assert!(again.updates.check && !again.updates.auto_install);
        assert_eq!(s, again);
    }

    #[test]
    fn allow_lan_trackers_is_the_real_config_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        assert!(!s.network.allow_lan_trackers, "off by default");
        s.network.allow_lan_trackers = true;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        assert!(store.config().network.allow_lan_trackers);
        assert!(store.load_settings().network.allow_lan_trackers);
        // A config.toml that older builds wrote (the key was an unknown key) reads the same.
        std::fs::write(dir.path().join("config.toml"), "[network]\nallow_lan_trackers = true\n").unwrap();
        assert!(SettingsStore::new(dir.path()).config().network.allow_lan_trackers);
        // Turning it off writes it off.
        let mut s = store.load_settings();
        s.network.allow_lan_trackers = false;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        assert!(!store.config().network.allow_lan_trackers);
    }

    #[test]
    fn encryption_and_utp_round_trip_through_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        assert_eq!(s.network.encryption, EncryptionSetting::Prefer);
        assert!(s.network.utp);
        for (e, want) in [
            (EncryptionSetting::Off, Encryption::Off),
            (EncryptionSetting::Require, Encryption::Require),
            (EncryptionSetting::Prefer, Encryption::Prefer),
        ] {
            s.network.encryption = e;
            s.network.utp = e != EncryptionSetting::Require;
            store.save_settings_since(&store.load_settings(), &s).unwrap();
            assert_eq!(store.config().network.encryption, want);
            assert_eq!(store.config().network.utp, e != EncryptionSetting::Require);
            assert_eq!(store.load_settings().network.encryption, e);
        }
        // The keys the app does not show are left alone.
        std::fs::write(dir.path().join("config.toml"), "[network]\nlsd = false\nipv6 = false\nencryption = \"require\"\n").unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        assert_eq!(s.network.encryption, EncryptionSetting::Require);
        s.network.dht = !s.network.dht;
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        let c = store.config();
        assert!(!c.network.lsd && !c.network.ipv6);
        assert_eq!(c.network.encryption, Encryption::Require);
    }

    #[test]
    fn play_with_is_saved_in_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        assert_eq!(s.general.play_with, "auto");
        s.general.play_with = "org.videolan.vlc".into();
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("play_with = \"org.videolan.vlc\""), "{text}");
        assert_eq!(store.load_settings().general.play_with, "org.videolan.vlc");
        s.general.play_with = "two words".into();
        assert!(matches!(store.save_settings_since(&store.load_settings(), &s), Err(CoreError::Invalid { .. })));
    }

    #[test]
    fn invalid_settings_report_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        s.folders.download_dir = "relative/path".into();
        let Err(CoreError::Invalid { problems }) = store.save_settings_since(&store.load_settings(), &s) else { panic!("expected invalid") };
        assert!(problems[0].contains("download_dir"), "{problems:?}");
    }

    #[test]
    fn rules_get_ids_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut doc = store.load_rules();
        doc.rules.push(RuleRecord {
            id: String::new(),
            name: "Z: priority, H&R safe".into(),
            enabled: true,
            tracker_ids: vec![],
            private_match: PrivateMatch::PrivateOnly,
            categories: vec![Category::Tv],
            goal: Some(GoalKind::RatioOnly { ratio: 2.0 }),
            min_seed_secs: Some(72 * 3600),
            priority: Some(Priority::High),
            on_goal: None,
            finished_location: None,
            up_limit: None,
            idle_below_bytes: Some(2_000_000_000),
            idle_hours: 100,
        });
        let saved = store.save_rules(&doc).unwrap();
        assert_eq!(saved.rules[0].id, "z-priority-h-r-safe");
        assert_eq!(store.load_rules(), saved);
        doc.rules[0].goal = Some(GoalKind::RatioOnly { ratio: -1.0 });
        assert!(matches!(store.save_rules(&doc), Err(CoreError::Invalid { .. })));
    }

    #[test]
    fn profiles_strip_passkeys_and_get_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let saved = store
            .save_profiles(&[ProfileRecord {
                id: String::new(),
                name: "Tracker Z".into(),
                urls: vec!["https://tracker-z.test/a/0123456789abcdef0123456789abcdef/announce".into()],
                rule: None,
                color: None,
                icon: None,
                down_limit: None,
                up_limit: None,
                incomplete_dir: None,
                finished_dir: None,
                categories: vec![],
                hidden: false,
                hide_only_seeding: false,
                allow_pex: false,
            }])
            .unwrap();
        assert_eq!(saved[0].id, "tracker-z");
        assert!(!saved[0].urls[0].contains("0123456789abcdef"));
    }

    #[test]
    fn peer_exchange_per_tracker_is_stored_for_favorites_and_automatic_trackers() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        assert!(!store.tracker_pex("example.org") && !store.tracker_pex("other-private"), "off by default");
        store.set_tracker_pex("example.org", true).unwrap();
        store.set_tracker_pex("other-private", true).unwrap();
        assert!(store.set_tracker_pex("public", true).is_err());
        let again = SettingsStore::new(dir.path());
        assert!(again.tracker_pex("example.org") && again.tracker_pex("other-private") && !again.tracker_pex("debian.org"));
        // Saving the automatic tracker as a favorite takes the setting along; saving records keeps it.
        let mut set = again.load_profiles_set();
        let id = set.add_favorite("", &["tracker.example.org".to_string()]).unwrap();
        let recs: Vec<ProfileRecord> = set.profiles.iter().map(profile_to).collect();
        assert!(recs.iter().find(|r| r.id == id).unwrap().allow_pex);
        let saved = again.save_profiles(&recs).unwrap();
        assert!(saved[0].allow_pex);
        assert!(again.tracker_pex(&id) && again.tracker_pex("other-private"));
        let text = std::fs::read_to_string(dir.path().join("trackers.toml")).unwrap();
        assert!(text.contains("pex_trackers = [\"@other-private\"]"), "the domain entry gave way to the favorite: {text}");
        // Off again, through the same call.
        again.set_tracker_pex(&id, false).unwrap();
        assert!(!again.tracker_pex(&id));
    }

    #[test]
    fn a_favorites_folders_and_hidden_mode_survive_a_save_and_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        // absolute on this system: a drive letter in front on Windows
        let media = if cfg!(windows) { "C:/Volumes/Media/TZ" } else { "/Volumes/Media/TZ" }.to_string();
        let rec = ProfileRecord {
            id: "tz".into(),
            name: "TZ".into(),
            urls: vec!["tracker-z.test".into()],
            rule: None,
            color: None,
            icon: None,
            down_limit: None,
            up_limit: None,
            incomplete_dir: Some(" ".into()),
            finished_dir: Some(media.clone()),
            categories: vec![
                CategoryLocationSetting { category: Category::Movie, incomplete_dir: None, finished_dir: Some(format!("{media}/Movies")) },
                CategoryLocationSetting { category: Category::Tv, incomplete_dir: None, finished_dir: None },
            ],
            hidden: true,
            hide_only_seeding: true,
            allow_pex: false,
        };
        let saved = store.save_profiles(&[rec]).unwrap();
        assert_eq!(saved[0].incomplete_dir, None, "a blank folder is \"same as Settings\"");
        assert_eq!(saved[0].finished_dir.as_deref(), Some(media.as_str()));
        assert_eq!(saved[0].categories.len(), 1, "an empty category entry is dropped");
        assert!(saved[0].hidden && saved[0].hide_only_seeding);
        assert_eq!(store.load_profiles(), saved);
        let relative = ProfileRecord { finished_dir: Some("relative".into()), ..saved[0].clone() };
        assert!(matches!(store.save_profiles(&[relative]), Err(CoreError::Invalid { .. })));
        // "Only seeding" means nothing without hidden mode.
        let off = ProfileRecord { hidden: false, ..saved[0].clone() };
        assert!(!store.save_profiles(&[off]).unwrap()[0].hide_only_seeding);
    }

    #[test]
    fn a_favorites_speed_caps_survive_a_save_and_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let rec = |down, up| ProfileRecord {
            id: "tz".into(),
            name: "TZ".into(),
            urls: vec!["tracker-z.test".into()],
            rule: None,
            color: None,
            icon: None,
            down_limit: down,
            up_limit: up,
            incomplete_dir: None,
            finished_dir: None,
            categories: vec![],
            hidden: false,
            hide_only_seeding: false,
            allow_pex: false,
        };
        let saved = store.save_profiles(&[rec(Some(5_000_000), Some(0))]).unwrap();
        // 0 is "unlimited", stored as no key at all.
        assert_eq!((saved[0].down_limit, saved[0].up_limit), (Some(5_000_000), None));
        let text = std::fs::read_to_string(dir.path().join("trackers.toml")).unwrap();
        assert!(text.contains("down_limit = 5000000") && !text.contains("up_limit"), "{text}");
        let again = SettingsStore::new(dir.path()).load_profiles();
        assert_eq!((again[0].down_limit, again[0].up_limit), (Some(5_000_000), None));
        assert!(store.save_profiles(&[rec(Some(u64::MAX), None)]).is_err());
    }

    #[test]
    fn one_disk_gives_no_warning() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        let mut s = store.load_settings();
        s.folders.download_dir = dir.path().join("done").display().to_string();
        s.folders.incomplete_dir = dir.path().join("inc").display().to_string();
        store.save_settings_since(&store.load_settings(), &s).unwrap();
        assert_eq!(volume_warnings(&store.config()), vec![]);
    }
}
