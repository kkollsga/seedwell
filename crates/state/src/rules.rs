//! `rules.toml`: seeding rules (SPEC §7).
//!
//! # Evaluation (deterministic)
//!
//! [`RuleSet::resolve`] is a pure function of the rule set and the torrent's attributes:
//!
//! 1. If the torrent's tracker profile links a rule (`Profile::rule`) and that rule exists, is
//!    enabled and its own `private` / `category` conditions hold, it is the matching rule. (Its
//!    `tracker` condition is waived: the link is the tracker condition.)
//! 2. Otherwise the enabled rules are tried **in file order; the first match wins**.
//! 3. If nothing matches, the **Default rule** applies. It is a separate `[default]` table, so it
//!    is always last and cannot be deleted.
//!
//! A rule only needs to state what it changes: every action it leaves out is taken from the
//! Default rule, field by field. `ResolvedPolicy` is therefore always complete.
//!
//! # Content groups (`[[content]]`, "Folders by content")
//!
//! A content group is the user's own kind of content ("Reality"): a name, an icon, a list of name terms
//! ([`crate::name_match`]), optionally the same tracker / private / category conditions, its own Incomplete and
//! Finished folders and, optionally, seeding actions. The enabled groups are tried in file order and **the first
//! whose terms and conditions match is the torrent's group** ([`RuleSet::content_for`]); a group without a term that
//! has letters or digits matches nothing. Its fields are laid over the seeding resolution above, field by field:
//!
//! - folders: the group's own, before everything but a path chosen at add (SPEC §7A.4);
//! - goal, priority, at-goal action, upload limit, inactive condition: the group's where it sets them, else the
//!   Seeding rules' (the matched or linked rule, else the Default rule);
//! - minimum seed time: the **longer** of the group's and the Seeding rules' (with the private floor). A group says
//!   what the content is, not where it came from, so it can lengthen a tracker's hit-and-run protection but never
//!   shorten it.
//!
//! A rule forced on a torrent by hand keeps its seeding: the group then gives only its folders.

use serde::{Deserialize, Serialize};
use seedwell_classify::Category;

use crate::config::{check_path, fixed_prefix};
use crate::doc::{Document, Parsed, parse_toml, render_table};
use crate::duration::{MAX_SECS, Secs};
use crate::error::{DocError, FieldError, Warning};
use crate::ids::valid_id;
use crate::serde_util::{category_vec, string_or_vec};

/// Highest `version` this build reads. v2: the Default rule seeds forever (it stopped at ratio 1.0 or 7 days).
pub const RULES_VERSION: u32 = 2;
/// Tracker id in a rule's `tracker` list that matches torrents without a profile.
pub const PUBLIC_TRACKER: &str = "public";
const MAX_RULES: usize = 1000;
const HEADER: &str = "# Seeding rules. The first matching rule wins; [default] applies when none matches.\n\
# A rule only needs the actions it changes; the rest come from [default].\n\
# [[content]] groups (Folders by content) match names; the first that matches gives its folders and seeding.\n\n";

/// Default window of the "inactive" stop condition, hours of seeding.
pub const DEFAULT_IDLE_HOURS: u32 = 150;
/// Longest window accepted (one year).
pub const MAX_IDLE_HOURS: u32 = 8760;
/// Largest threshold accepted (1 PB).
pub const MAX_IDLE_BYTES: u64 = 1_000_000_000_000_000;

/// "Stop seeding when less than `below` bytes were uploaded in the last `hours` hours of seeding"
/// (SPEC §7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleStop {
    /// Threshold, bytes (decimal: 1 GB = 10^9).
    pub below: u64,
    /// Window, hours of seeding.
    pub hours: u32,
}

/// A rule's say on the inactive condition: absent = inherit, `false` = off, a table = on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleSetting {
    /// Switched off for this rule.
    Off,
    /// On, with its own numbers.
    On(IdleStop),
}

impl IdleSetting {
    /// The stop condition, if on.
    pub fn stop(self) -> Option<IdleStop> {
        match self {
            IdleSetting::Off => None,
            IdleSetting::On(s) => Some(s),
        }
    }
}

/// Parse `"1 GB"`, `"500MB"`, `"1.5 TB"` (decimal) or `"2 GiB"` (binary) or plain digits (bytes).
pub fn parse_bytes(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = (t[..split].trim(), t[split..].trim().to_ascii_lowercase());
    let v: f64 = num.parse().map_err(|_| format!("expected a size like \"1 GB\", got `{s}`"))?;
    let mult: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1048576.0,
        "gib" => 1073741824.0,
        "tib" => 1099511627776.0,
        _ => return Err(format!("unknown size unit in `{s}`")),
    };
    let b = v * mult;
    if !b.is_finite() || b < 0.0 || b > MAX_IDLE_BYTES as f64 * 1000.0 {
        return Err(format!("size out of range: `{s}`"));
    }
    Ok(b.round() as u64)
}

/// `1000000000` -> `"1 GB"`; a size that is not a whole number of a unit stays in bytes.
pub fn format_bytes(b: u64) -> String {
    for (f, u) in [(1_000_000_000_000u64, "TB"), (1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "KB")] {
        if b >= f && b.is_multiple_of(f) {
            return format!("{} {u}", b / f);
        }
    }
    format!("{b} B")
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum IdleRaw {
    Flag(bool),
    Table {
        below: toml::Value,
        #[serde(default)]
        hours: Option<u32>,
    },
}

impl Serialize for IdleSetting {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match *self {
            IdleSetting::Off => IdleRaw::Flag(false).serialize(s),
            IdleSetting::On(o) => {
                IdleRaw::Table { below: toml::Value::String(format_bytes(o.below)), hours: Some(o.hours) }.serialize(s)
            }
        }
    }
}

impl<'de> Deserialize<'de> for IdleSetting {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match IdleRaw::deserialize(d)? {
            IdleRaw::Flag(false) => Ok(IdleSetting::Off),
            IdleRaw::Flag(true) => Err(D::Error::custom("use `false`, or a table { below = \"1 GB\", hours = 150 }")),
            IdleRaw::Table { below, hours } => {
                let below = match below {
                    toml::Value::Integer(i) => u64::try_from(i).map_err(D::Error::custom)?,
                    toml::Value::String(t) => parse_bytes(&t).map_err(D::Error::custom)?,
                    _ => return Err(D::Error::custom("`below` must be a size like \"1 GB\"")),
                };
                Ok(IdleSetting::On(IdleStop { below, hours: hours.unwrap_or(DEFAULT_IDLE_HOURS) }))
            }
        }
    }
}

fn validate_idle(i: Option<IdleSetting>, path: &str, e: &mut Vec<FieldError>) {
    if let Some(IdleSetting::On(s)) = i {
        if s.below == 0 || s.below > MAX_IDLE_BYTES {
            e.push(FieldError::new(format!("{path}.stop_when_idle.below"), "must be more than 0 and at most 1 PB"));
        }
        if s.hours == 0 || s.hours > MAX_IDLE_HOURS {
            e.push(FieldError::new(format!("{path}.stop_when_idle.hours"), format!("must be 1..={MAX_IDLE_HOURS}")));
        }
    }
}

/// Bandwidth and queue priority (SPEC §7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// Weight 1.
    Low,
    /// Weight 2.
    #[default]
    Normal,
    /// Weight 4; jumps the queue, never paused by "max active".
    High,
}

impl Priority {
    /// Bandwidth share weight, 4:2:1.
    pub const fn weight(self) -> u32 {
        match self {
            Priority::High => 4,
            Priority::Normal => 2,
            Priority::Low => 1,
        }
    }
}

/// What happens when the seeding goal is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnGoal {
    /// Stop sharing, keep the torrent in the list.
    #[default]
    StopKeep,
    /// Remove the torrent, keep the files.
    RemoveKeepFiles,
    /// Remove the torrent and delete its files (needs the `full` agent level when an agent sets it).
    RemoveDeleteFiles,
}

/// When to stop seeding.
///
/// Ratio is `uploaded / torrent size` (SPEC §7.2), so cross-seeded torrents work.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeedingGoal {
    /// Do not seed at all once complete.
    StopWhenFinished,
    /// Until the ratio is reached.
    Ratio {
        /// Target ratio.
        ratio: f64,
    },
    /// Until seeded this long.
    Time {
        /// Target seeding time.
        time: Secs,
    },
    /// Until either is reached.
    RatioOrTime {
        /// Target ratio.
        ratio: f64,
        /// Target seeding time.
        time: Secs,
    },
    /// Until both are reached.
    RatioAndTime {
        /// Target ratio.
        ratio: f64,
        /// Target seeding time.
        time: Secs,
    },
    /// Never stop.
    Forever,
}

impl SeedingGoal {
    /// Has the goal been reached? `min_seed_time` (hit-and-run floor) is *not* applied here, see
    /// [`ResolvedPolicy::goal_reached`].
    pub fn reached(&self, ratio: f64, seeded: Secs) -> bool {
        match *self {
            SeedingGoal::StopWhenFinished => true,
            SeedingGoal::Ratio { ratio: r } => ratio >= r,
            SeedingGoal::Time { time } => seeded >= time,
            SeedingGoal::RatioOrTime { ratio: r, time } => ratio >= r || seeded >= time,
            SeedingGoal::RatioAndTime { ratio: r, time } => ratio >= r && seeded >= time,
            SeedingGoal::Forever => false,
        }
    }

    fn validate(&self, path: &str, e: &mut Vec<FieldError>) {
        let check_ratio = |r: f64, e: &mut Vec<FieldError>| {
            if !(r.is_finite() && r > 0.0 && r <= 1000.0) {
                e.push(FieldError::new(format!("{path}.ratio"), "must be greater than 0 and at most 1000"));
            }
        };
        let check_time = |t: Secs, e: &mut Vec<FieldError>| {
            if t.0 == 0 || t.0 > MAX_SECS {
                e.push(FieldError::new(format!("{path}.time"), "must be at least 1s and at most 100 years"));
            }
        };
        match *self {
            SeedingGoal::StopWhenFinished | SeedingGoal::Forever => {}
            SeedingGoal::Ratio { ratio } => check_ratio(ratio, e),
            SeedingGoal::Time { time } => check_time(time, e),
            SeedingGoal::RatioOrTime { ratio, time } | SeedingGoal::RatioAndTime { ratio, time } => {
                check_ratio(ratio, e);
                check_time(time, e);
            }
        }
    }
}

/// What a rule matches on. Empty / absent conditions match everything.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Match {
    /// Tracker profile ids; `"public"` matches torrents with no profile. A single string is accepted.
    #[serde(deserialize_with = "string_or_vec::deserialize", skip_serializing_if = "Vec::is_empty")]
    pub tracker: Vec<String>,
    /// BEP 27 private flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private: Option<bool>,
    /// Detected (or user-set) category; a single string is accepted.
    #[serde(with = "category_vec", skip_serializing_if = "Vec::is_empty")]
    pub category: Vec<Category>,
}

/// The facts about a torrent that rules look at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TorrentAttrs<'a> {
    /// Matched tracker profile id (`None` = no profile).
    pub tracker: Option<&'a str>,
    /// Rule id linked from that profile, if any.
    pub linked_rule: Option<&'a str>,
    /// BEP 27 private flag.
    pub private: bool,
    /// Detected or user-chosen category.
    pub category: Category,
    /// The torrent's name (content groups match their terms against it; seeding rules do not look at it).
    pub name: &'a str,
}

impl Match {
    fn tracker_ok(&self, a: &TorrentAttrs<'_>) -> bool {
        self.tracker.is_empty()
            || self.tracker.iter().any(|t| match a.tracker {
                Some(id) => t == id,
                None => t == PUBLIC_TRACKER,
            })
    }

    fn rest_ok(&self, a: &TorrentAttrs<'_>) -> bool {
        self.private.is_none_or(|p| p == a.private) && (self.category.is_empty() || self.category.contains(&a.category))
    }

    /// Does this condition set match `a`?
    pub fn matches(&self, a: &TorrentAttrs<'_>) -> bool {
        self.tracker_ok(a) && self.rest_ok(a)
    }

    /// Does `self` match every torrent that `other` matches? (Used to flag unreachable rules.)
    fn covers(&self, other: &Match) -> bool {
        let tracker = self.tracker.is_empty()
            || (!other.tracker.is_empty() && other.tracker.iter().all(|t| self.tracker.contains(t)));
        let private = self.private.is_none() || self.private == other.private;
        let category = self.category.is_empty()
            || (!other.category.is_empty() && other.category.iter().all(|c| self.category.contains(c)));
        tracker && private && category
    }
}

/// One rule. Unset actions fall back to the Default rule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// Stable id (`a-z0-9-_`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Disabled rules are skipped.
    pub enabled: bool,
    /// Conditions.
    #[serde(rename = "match")]
    pub when: Match,
    /// Seeding goal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<SeedingGoal>,
    /// Hit-and-run floor: never stop before seeding this long, whatever the goal says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_seed_time: Option<Secs>,
    /// Inactive stop condition (SPEC §7.5): absent = the global setting, `false` = off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_when_idle: Option<IdleSetting>,
    /// Priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Action at goal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_goal: Option<OnGoal>,
    /// Finished-location override: a plain folder (SPEC §7A.4 precedence: rule > category > app
    /// default); the torrent's own layout goes below it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_dir: Option<String>,
    /// Per-torrent upload limit, bytes/s (0 = unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_limit: Option<u64>,
}

impl Default for Rule {
    fn default() -> Self {
        Rule {
            id: String::new(),
            name: String::new(),
            enabled: true,
            when: Match::default(),
            goal: None,
            min_seed_time: None,
            stop_when_idle: None,
            priority: None,
            on_goal: None,
            finished_dir: None,
            up_limit: None,
        }
    }
}

/// The fallback rule: every action is defined.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultRule {
    /// Seeding goal (SPEC default: seed forever, as qBittorrent and Transmission; the user's decision of 2026-11-11).
    pub goal: SeedingGoal,
    /// Hit-and-run floor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_seed_time: Option<Secs>,
    /// Priority.
    pub priority: Priority,
    /// Action at goal.
    pub on_goal: OnGoal,
    /// Finished-location override (a plain folder).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_dir: Option<String>,
    /// Per-torrent upload limit, bytes/s (0 = unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_limit: Option<u64>,
}

impl Default for DefaultRule {
    fn default() -> Self {
        DefaultRule {
            goal: SeedingGoal::Forever,
            min_seed_time: None,
            priority: Priority::Normal,
            on_goal: OnGoal::StopKeep,
            finished_dir: None,
            up_limit: None,
        }
    }
}

/// The icons a content group can have: `(id, label)`. The id is stored in `rules.toml`; each app draws it with a
/// symbol of its own (SPEC §7.1). An id not in this list is warned about and drawn as [`DEFAULT_CONTENT_ICON`].
pub const CONTENT_ICONS: &[(&str, &str)] = &[
    ("tv", "TV"),
    ("movie", "Movie"),
    ("reality", "Reality"),
    ("documentary", "Documentary"),
    ("comedy", "Comedy"),
    ("crime", "Crime"),
    ("kids", "Kids"),
    ("anime", "Anime"),
    ("cooking", "Cooking"),
    ("home", "Home & garden"),
    ("sport", "Sport"),
    ("fitness", "Fitness"),
    ("cars", "Cars"),
    ("nature", "Nature"),
    ("animals", "Animals"),
    ("travel", "Travel"),
    ("news", "News"),
    ("science", "Science"),
    ("space", "Space"),
    ("history", "History"),
    ("education", "Education"),
    ("music", "Music"),
    ("concert", "Concert"),
    ("podcast", "Podcast"),
    ("audiobook", "Audiobook"),
    ("book", "Book"),
    ("comics", "Comics"),
    ("art", "Art"),
    ("photo", "Photos"),
    ("home-video", "Home video"),
    ("games", "Games"),
    ("apps", "Apps"),
    ("world", "World"),
    ("star", "Favourite"),
    ("heart", "Loved"),
    ("tag", "Tag"),
];

/// The icon of a new group, and of one whose icon id is unknown.
pub const DEFAULT_CONTENT_ICON: &str = "tag";

/// The icon id to draw for `id`: itself when known, else [`DEFAULT_CONTENT_ICON`].
pub fn content_icon(id: &str) -> &'static str {
    CONTENT_ICONS.iter().find(|(i, _)| *i == id).map_or(DEFAULT_CONTENT_ICON, |(i, _)| i)
}

/// Most terms in one group, and the longest term.
const MAX_TERMS: usize = 1000;
const MAX_TERM_CHARS: usize = 200;

/// A content group (`[[content]]`): the user's own kind of content, matched by name. See the module docs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentRule {
    /// Stable id (`a-z0-9-_`), unique among rules and groups.
    pub id: String,
    /// Display name ("Reality"); shown where the torrent's category shows.
    pub name: String,
    /// Disabled groups are skipped.
    pub enabled: bool,
    /// One of [`CONTENT_ICONS`].
    pub icon: String,
    /// Name terms; a torrent matches when any of them is in its name ([`crate::name_match`]).
    #[serde(deserialize_with = "string_or_vec::deserialize", skip_serializing_if = "Vec::is_empty")]
    pub terms: Vec<String>,
    /// Further conditions, ANDed with the terms.
    #[serde(rename = "match")]
    pub when: Match,
    /// This group's incomplete folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete_dir: Option<String>,
    /// This group's finished folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_dir: Option<String>,
    /// Seeding goal (unset: the Seeding rules').
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<SeedingGoal>,
    /// A floor that can only lengthen the Seeding rules' (and the private floor).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_seed_time: Option<Secs>,
    /// Inactive stop condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_when_idle: Option<IdleSetting>,
    /// Priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Action at goal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_goal: Option<OnGoal>,
    /// Per-torrent upload limit, bytes/s (0 = unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub up_limit: Option<u64>,
}

impl Default for ContentRule {
    fn default() -> Self {
        ContentRule {
            id: String::new(),
            name: String::new(),
            enabled: true,
            icon: DEFAULT_CONTENT_ICON.into(),
            terms: Vec::new(),
            when: Match::default(),
            incomplete_dir: None,
            finished_dir: None,
            goal: None,
            min_seed_time: None,
            stop_when_idle: None,
            priority: None,
            on_goal: None,
            up_limit: None,
        }
    }
}

impl ContentRule {
    /// Does this group match a torrent whose name has the key `name_key`? (Its conditions and any of its terms.)
    pub fn matches_key(&self, a: &TorrentAttrs<'_>, name_key: &str) -> bool {
        self.enabled && self.when.matches(a) && crate::name_match::any_term_matches(name_key, self.terms.iter().map(String::as_str))
    }

    /// The group sets one of the seeding actions.
    pub fn sets_seeding(&self) -> bool {
        self.goal.is_some() || self.min_seed_time.is_some() || self.stop_when_idle.is_some() || self.priority.is_some() || self.on_goal.is_some() || self.up_limit.is_some()
    }
}

/// How a content group's seeding fields are laid over the Seeding rules' ([`RuleSet::overlay_group`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSeeding {
    /// Not at all: a rule forced on the torrent by hand keeps its seeding (the group gives its folders).
    Off,
    /// Field by field, the group's where it sets them: a public torrent whose Seeding rule is not a tracker's.
    Fields,
    /// Only adding obligations ([`RuleSet::protects`]): the goal must also be met, the rule's action at goal stays,
    /// the inactive stop never comes sooner, the upload limit and the priority never go lower, the minimum seed time
    /// never shorter.
    OnlyMore,
}

/// A goal reached only when both `a` and `b` are. Where the two cannot be written as one goal, the larger ratio and the
/// longer time together: never reached before both are (it may ask a little more, never less).
pub fn goal_both(a: SeedingGoal, b: SeedingGoal) -> SeedingGoal {
    use SeedingGoal as G;
    if a == b {
        return a;
    }
    let parts = |g: SeedingGoal| -> (Option<f64>, Option<Secs>, bool) {
        match g {
            G::StopWhenFinished => (None, None, false),
            G::Ratio { ratio } => (Some(ratio), None, false),
            G::Time { time } => (None, Some(time), false),
            G::RatioOrTime { ratio, time } => (Some(ratio), Some(time), true),
            G::RatioAndTime { ratio, time } => (Some(ratio), Some(time), false),
            G::Forever => (None, None, false),
        }
    };
    match (a, b) {
        (G::Forever, _) | (_, G::Forever) => G::Forever,
        (G::StopWhenFinished, g) | (g, G::StopWhenFinished) => g,
        // "ratio r or time t" and "ratio x" with x >= r: x alone already reaches the first.
        (G::RatioOrTime { ratio: r, .. }, G::Ratio { ratio: x }) | (G::Ratio { ratio: x }, G::RatioOrTime { ratio: r, .. }) if x >= r => G::Ratio { ratio: x },
        (G::RatioOrTime { time: t, .. }, G::Time { time: x }) | (G::Time { time: x }, G::RatioOrTime { time: t, .. }) if x >= t => G::Time { time: x },
        (G::RatioOrTime { ratio: r1, time: t1 }, G::RatioOrTime { ratio: r2, time: t2 }) if (r1 >= r2 && t1 >= t2) || (r2 >= r1 && t2 >= t1) => {
            G::RatioOrTime { ratio: r1.max(r2), time: t1.max(t2) }
        }
        _ => {
            let ((ra, ta, _), (rb, tb, _)) = (parts(a), parts(b));
            let ratio = match (ra, rb) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (x, y) => x.or(y),
            };
            let time = match (ta, tb) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (x, y) => x.or(y),
            };
            match (ratio, time) {
                (Some(ratio), Some(time)) => G::RatioAndTime { ratio, time },
                (Some(ratio), None) => G::Ratio { ratio },
                (None, Some(time)) => G::Time { time },
                (None, None) => G::StopWhenFinished,
            }
        }
    }
}

/// The content groups of a rule set with their terms keyed once ([`RuleSet::content_index`]): the group of many
/// torrents is asked here, each name keyed once and each term never again.
#[derive(Clone, Debug)]
pub struct ContentIndex<'a> {
    rules: &'a RuleSet,
    /// Per group, its terms' keys.
    keys: Vec<Vec<String>>,
}

impl<'a> ContentIndex<'a> {
    /// The content group of `a`: the first enabled group whose terms and conditions match.
    pub fn group_for(&self, a: &TorrentAttrs<'_>) -> Option<&'a ContentRule> {
        if self.rules.content.is_empty() {
            return None;
        }
        let key = crate::name_match::name_key(a.name);
        self.rules
            .content
            .iter()
            .zip(&self.keys)
            .find(|(c, keys)| c.enabled && c.when.matches(a) && crate::name_match::any_key_matches(&key, keys))
            .map(|(c, _)| c)
    }
}

/// An entry of Settings › Rules that applies to torrents ([`RuleSet::target`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleTarget {
    /// A seeding rule.
    Rule(String),
    /// The Default rule.
    Default,
    /// A content group.
    Content(String),
    /// A built-in content type's folders.
    Category(Category),
}

/// Where a policy came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicySource {
    /// Matched in the ordered list.
    Rule(String),
    /// Reached through the tracker profile's rule link.
    LinkedRule(String),
    /// No rule matched.
    Default,
}

/// The complete, effective policy of a torrent.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedPolicy {
    /// Which rule produced it.
    pub source: PolicySource,
    /// Seeding goal.
    pub goal: SeedingGoal,
    /// Hit-and-run floor.
    pub min_seed_time: Option<Secs>,
    /// Priority.
    pub priority: Priority,
    /// Action at goal.
    pub on_goal: OnGoal,
    /// Finished-location override.
    pub finished_dir: Option<String>,
    /// Upload limit in bytes/s (`None` = unlimited).
    pub up_limit: Option<u64>,
    /// Inactive stop condition (SPEC §7.5), `None` = off.
    pub idle: Option<IdleStop>,
    /// The content group the torrent belongs to (`[[content]]` id), if any.
    pub content: Option<String>,
    /// That group's own folders: stronger than every other folder but a path chosen at add (SPEC §7A.4).
    pub content_incomplete_dir: Option<String>,
    /// That group's own Finished folder.
    pub content_finished_dir: Option<String>,
}

impl ResolvedPolicy {
    /// Goal reached *and* the minimum seed time served.
    pub fn goal_reached(&self, ratio: f64, seeded: Secs) -> bool {
        self.min_seed_time.is_none_or(|m| seeded >= m) && self.goal.reached(ratio, seeded)
    }
}

/// The hit-and-run floor of a torrent. A rule's own `min_seed_time` always wins. Without one, a
/// private torrent gets the global floor (`transfers.private_min_seed_secs`; `None`/0 = off), or the
/// Default rule's floor if that is longer; a public torrent gets the Default rule's floor only.
pub fn effective_min_seed(
    rule_floor: Option<Secs>,
    default_floor: Option<Secs>,
    private: bool,
    private_floor: Option<Secs>,
) -> Option<Secs> {
    if rule_floor.is_some() {
        return rule_floor;
    }
    match private_floor.filter(|f| private && f.0 > 0) {
        Some(g) => Some(default_floor.map_or(g, |d| d.max(g))),
        None => default_floor,
    }
}

/// The whole of `rules.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleSet {
    /// File format version.
    pub version: u32,
    /// The Default rule (always last; cannot be removed).
    pub default: DefaultRule,
    /// Ordered rules.
    #[serde(rename = "rule", skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
    /// Ordered content groups ("Folders by content"); the first that matches is the torrent's.
    #[serde(rename = "content", skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentRule>,
    /// Keys this build does not know, preserved when saving.
    #[serde(skip)]
    pub unknown: toml::Table,
}

impl Default for RuleSet {
    fn default() -> Self {
        RuleSet { version: RULES_VERSION, default: DefaultRule::default(), rules: Vec::new(), content: Vec::new(), unknown: toml::Table::new() }
    }
}

fn validate_rule(r: &Rule, path: &str, e: &mut Vec<FieldError>) {
    if let Some(u) = r.up_limit {
        crate::config::check_range(e, &format!("{path}.up_limit"), u, 0, crate::config::MAX_RATE);
    }
    if !valid_id(&r.id) {
        e.push(FieldError::new(format!("{path}.id"), "must be 1-64 characters of a-z, 0-9, `-`, `_`"));
    } else if r.id == "default" {
        e.push(FieldError::new(format!("{path}.id"), "`default` is reserved for the Default rule"));
    }
    let n = r.name.chars().count();
    if n == 0 || n > 64 || r.name.chars().any(char::is_control) || r.name.trim().is_empty() {
        e.push(FieldError::new(format!("{path}.name"), "must be 1-64 printable characters"));
    }
    if r.when.tracker.len() > 64 {
        e.push(FieldError::new(format!("{path}.match.tracker"), "more than 64 trackers"));
    }
    for (i, t) in r.when.tracker.iter().enumerate() {
        if !valid_id(t) {
            e.push(FieldError::new(format!("{path}.match.tracker[{i}]"), "not a valid tracker profile id"));
        }
    }
    if let Some(g) = &r.goal {
        g.validate(&format!("{path}.goal"), e);
    }
    validate_idle(r.stop_when_idle, path, e);
    validate_common(r.min_seed_time, r.finished_dir.as_deref(), path, e);
}

fn validate_content(r: &ContentRule, path: &str, e: &mut Vec<FieldError>) {
    if let Some(u) = r.up_limit {
        crate::config::check_range(e, &format!("{path}.up_limit"), u, 0, crate::config::MAX_RATE);
    }
    if !valid_id(&r.id) {
        e.push(FieldError::new(format!("{path}.id"), "must be 1-64 characters of a-z, 0-9, `-`, `_`"));
    } else if r.id == "default" {
        e.push(FieldError::new(format!("{path}.id"), "`default` is reserved for the Default rule"));
    }
    let n = r.name.chars().count();
    if n == 0 || n > 64 || r.name.chars().any(char::is_control) || r.name.trim().is_empty() {
        e.push(FieldError::new(format!("{path}.name"), "must be 1-64 printable characters"));
    }
    if r.terms.len() > MAX_TERMS {
        e.push(FieldError::new(format!("{path}.terms"), format!("more than {MAX_TERMS} names")));
    }
    for (i, t) in r.terms.iter().enumerate() {
        if t.chars().count() > MAX_TERM_CHARS || t.chars().any(char::is_control) {
            e.push(FieldError::new(format!("{path}.terms[{i}]"), format!("must be at most {MAX_TERM_CHARS} printable characters")));
        }
    }
    for (i, t) in r.when.tracker.iter().enumerate() {
        if !valid_id(t) {
            e.push(FieldError::new(format!("{path}.match.tracker[{i}]"), "not a valid tracker profile id"));
        }
    }
    if let Some(g) = &r.goal {
        g.validate(&format!("{path}.goal"), e);
    }
    validate_idle(r.stop_when_idle, path, e);
    validate_common(r.min_seed_time, r.finished_dir.as_deref(), path, e);
    if let Some(d) = &r.incomplete_dir {
        check_path(e, &format!("{path}.incomplete_dir"), d);
    }
}

fn validate_common(min: Option<Secs>, finished_dir: Option<&str>, path: &str, e: &mut Vec<FieldError>) {
    if let Some(m) = min
        && m.0 > MAX_SECS
    {
        e.push(FieldError::new(format!("{path}.min_seed_time"), "longer than 100 years"));
    }
    if let Some(d) = finished_dir {
        check_path(e, &format!("{path}.finished_dir"), d);
    }
}

impl RuleSet {
    /// Every problem in the set.
    pub fn validate(&self) -> Vec<FieldError> {
        let mut e = Vec::new();
        if self.version == 0 || self.version > RULES_VERSION {
            e.push(FieldError::new("version", format!("must be 1..={RULES_VERSION}")));
        }
        if self.rules.len() > MAX_RULES {
            e.push(FieldError::new("rule", format!("more than {MAX_RULES} rules")));
        }
        self.default.goal.validate("default.goal", &mut e);
        if let Some(u) = self.default.up_limit {
            crate::config::check_range(&mut e, "default.up_limit", u, 0, crate::config::MAX_RATE);
        }
        validate_common(self.default.min_seed_time, self.default.finished_dir.as_deref(), "default", &mut e);
        for (i, r) in self.rules.iter().enumerate() {
            validate_rule(r, &format!("rule[{i}]"), &mut e);
            if self.rules[..i].iter().any(|o| o.id == r.id) {
                e.push(FieldError::new(format!("rule[{i}].id"), format!("duplicate id `{}`", r.id)));
            }
        }
        if self.content.len() > MAX_RULES {
            e.push(FieldError::new("content", format!("more than {MAX_RULES} content groups")));
        }
        for (i, c) in self.content.iter().enumerate() {
            validate_content(c, &format!("content[{i}]"), &mut e);
            if self.content[..i].iter().any(|o| o.id == c.id) || self.rules.iter().any(|o| o.id == c.id) {
                e.push(FieldError::new(format!("content[{i}].id"), format!("duplicate id `{}`", c.id)));
            }
        }
        e
    }

    /// What a hand-edited content group has that the app cannot use, said without refusing the file: an icon it does
    /// not know (drawn as the default) and a term with no letter or digit (it matches nothing).
    fn content_warnings(&self) -> Vec<Warning> {
        let mut w = Vec::new();
        for (i, c) in self.content.iter().enumerate() {
            if !CONTENT_ICONS.iter().any(|(id, _)| *id == c.icon) {
                w.push(Warning { path: format!("content[{i}].icon"), message: format!("unknown icon `{}`, shown as `{DEFAULT_CONTENT_ICON}`", c.icon) });
            }
            for (j, t) in c.terms.iter().enumerate() {
                if crate::name_match::name_key(t).is_empty() {
                    w.push(Warning { path: format!("content[{i}].terms[{j}]"), message: format!("`{t}` has no letter or digit, so it matches nothing") });
                }
            }
        }
        w
    }

    /// Rules that can never match because an earlier enabled rule already covers them.
    fn shadow_warnings(&self) -> Vec<Warning> {
        let mut w = Vec::new();
        for (i, r) in self.rules.iter().enumerate().filter(|(_, r)| r.enabled) {
            if let Some(above) = self.rules[..i].iter().find(|a| a.enabled && a.when.covers(&r.when)) {
                w.push(Warning {
                    path: format!("rule[{i}]"),
                    message: format!("`{}` never matches: rule `{}` above already covers it", r.id, above.id),
                });
            }
        }
        w
    }

    /// Rule by id.
    pub fn get(&self, id: &str) -> Option<&Rule> {
        self.rules.iter().find(|r| r.id == id)
    }

    /// Content group by id.
    pub fn content_group(&self, id: &str) -> Option<&ContentRule> {
        self.content.iter().find(|r| r.id == id)
    }

    /// The content group of `a`: the first enabled group whose terms and conditions match. For many torrents, make a
    /// [`ContentIndex`] once and ask it.
    pub fn content_for(&self, a: &TorrentAttrs<'_>) -> Option<&ContentRule> {
        if self.content.is_empty() {
            return None;
        }
        let key = crate::name_match::name_key(a.name);
        self.content.iter().find(|c| c.matches_key(a, &key))
    }

    /// The groups' terms keyed once, for asking the group of many torrents ([`ContentIndex::group_for`]).
    pub fn content_index(&self) -> ContentIndex<'_> {
        ContentIndex {
            rules: self,
            keys: self.content.iter().map(|c| c.terms.iter().map(|t| crate::name_match::name_key(t)).collect()).collect(),
        }
    }

    /// Lays the content group of `a` over a policy resolved by the Seeding rules (see the module docs); with
    /// `seeding` false (a rule forced by hand) only the group and its folders.
    pub fn overlay_content(&self, p: &mut ResolvedPolicy, a: &TorrentAttrs<'_>, seeding: bool) {
        let how = if !seeding { GroupSeeding::Off } else if self.protects(a) { GroupSeeding::OnlyMore } else { GroupSeeding::Fields };
        self.overlay_group(p, self.content_for(a), how);
    }

    /// Is `a`'s seeding a tracker's business: a private torrent, or one whose Seeding rule was chosen by its tracker
    /// (matched by tracker, or linked from the tracker's profile)? A content group can then only add obligations
    /// ([`GroupSeeding::OnlyMore`]).
    pub fn protects(&self, a: &TorrentAttrs<'_>) -> bool {
        a.private || self.find(a).is_some_and(|(r, linked)| linked || !r.when.tracker.is_empty())
    }

    /// [`overlay_content`](Self::overlay_content) with the group already known.
    pub fn overlay_group(&self, p: &mut ResolvedPolicy, group: Option<&ContentRule>, how: GroupSeeding) {
        let Some(c) = group else { return };
        p.content = Some(c.id.clone());
        p.content_incomplete_dir = c.incomplete_dir.clone();
        p.content_finished_dir = c.finished_dir.clone();
        if let Some(m) = c.min_seed_time.filter(|_| how != GroupSeeding::Off) {
            p.min_seed_time = Some(p.min_seed_time.map_or(m, |x| x.max(m)));
        }
        match how {
            GroupSeeding::Off => {}
            GroupSeeding::Fields => {
                if let Some(g) = c.goal {
                    p.goal = g;
                }
                if let Some(i) = c.stop_when_idle {
                    p.idle = i.stop();
                }
                if let Some(x) = c.priority {
                    p.priority = x;
                }
                if let Some(x) = c.on_goal {
                    p.on_goal = x;
                }
                if let Some(u) = c.up_limit {
                    p.up_limit = (u != 0).then_some(u);
                }
            }
            GroupSeeding::OnlyMore => {
                // The goal: until both are reached. The action at goal: the Seeding rule's (a group cannot make a
                // tracker's torrent be removed or deleted). The inactive stop: never sooner than the rule's. The
                // upload limit and the priority: never lower than the rule's.
                if let Some(g) = c.goal {
                    p.goal = goal_both(p.goal, g);
                }
                if let Some(i) = c.stop_when_idle {
                    p.idle = match (p.idle, i.stop()) {
                        (Some(r), Some(g)) => Some(IdleStop { below: r.below.min(g.below), hours: r.hours.max(g.hours) }),
                        _ => None,
                    };
                }
                if let Some(x) = c.priority {
                    p.priority = p.priority.max(x);
                }
                if let Some(u) = c.up_limit {
                    p.up_limit = match (p.up_limit, (u != 0).then_some(u)) {
                        (Some(r), Some(g)) => Some(r.max(g)),
                        _ => None,
                    };
                }
            }
        }
    }

    /// The rule that applies to `a`, or `None` for the Default rule. See the module docs.
    pub fn find(&self, a: &TorrentAttrs<'_>) -> Option<(&Rule, bool)> {
        if let Some(id) = a.linked_rule
            && let Some(r) = self.get(id)
            && r.enabled
            && r.when.rest_ok(a)
        {
            return Some((r, true));
        }
        self.rules.iter().find(|r| r.enabled && r.when.matches(a)).map(|r| (r, false))
    }

    /// Compute the effective policy without the global private floor. Pure and total.
    pub fn resolve(&self, a: &TorrentAttrs<'_>) -> ResolvedPolicy {
        self.resolve_with_floor(a, None)
    }

    /// Compute the effective policy. `private_floor` is `transfers.private_min_seed_secs` (SPEC §7):
    /// see [`effective_min_seed`]. Pure and total: never fails.
    pub fn resolve_with_floor(&self, a: &TorrentAttrs<'_>, private_floor: Option<Secs>) -> ResolvedPolicy {
        self.resolve_full(a, private_floor, None)
    }

    /// [`resolve_full`](Self::resolve_full) with the group of `a` already known (from a [`ContentIndex`]).
    pub fn resolve_full_in(&self, a: &TorrentAttrs<'_>, private_floor: Option<Secs>, idle_global: Option<IdleStop>, group: Option<&ContentRule>) -> ResolvedPolicy {
        let mut p = self.resolve_seeding(a, private_floor, idle_global);
        let how = if group.is_some() && self.protects(a) { GroupSeeding::OnlyMore } else { GroupSeeding::Fields };
        self.overlay_group(&mut p, group, how);
        p
    }

    /// [`resolve_with_floor`](Self::resolve_with_floor) plus the global inactive condition
    /// (`transfers.idle_*`), which a rule's `stop_when_idle` overrides or switches off.
    pub fn resolve_full(&self, a: &TorrentAttrs<'_>, private_floor: Option<Secs>, idle_global: Option<IdleStop>) -> ResolvedPolicy {
        self.resolve_full_in(a, private_floor, idle_global, self.content_for(a))
    }

    /// The Seeding rules' policy alone, before a content group is laid over it.
    fn resolve_seeding(&self, a: &TorrentAttrs<'_>, private_floor: Option<Secs>, idle_global: Option<IdleStop>) -> ResolvedPolicy {
        let d = &self.default;
        let (rule, linked) = match self.find(a) {
            Some((r, l)) => (Some(r), l),
            None => (None, false),
        };
        let up = rule.and_then(|r| r.up_limit).or(d.up_limit).filter(|v| *v != 0);
        ResolvedPolicy {
            source: match rule {
                Some(r) if linked => PolicySource::LinkedRule(r.id.clone()),
                Some(r) => PolicySource::Rule(r.id.clone()),
                None => PolicySource::Default,
            },
            goal: rule.and_then(|r| r.goal).unwrap_or(d.goal),
            min_seed_time: effective_min_seed(rule.and_then(|r| r.min_seed_time), d.min_seed_time, a.private, private_floor),
            priority: rule.and_then(|r| r.priority).unwrap_or(d.priority),
            on_goal: rule.and_then(|r| r.on_goal).unwrap_or(d.on_goal),
            finished_dir: rule.and_then(|r| r.finished_dir.clone()).or_else(|| d.finished_dir.clone()),
            up_limit: up,
            idle: match rule.and_then(|r| r.stop_when_idle) {
                Some(i) => i.stop(),
                None => idle_global,
            },
            content: None,
            content_incomplete_dir: None,
            content_finished_dir: None,
        }
    }

    /// The entry of Settings › Rules an id names: a rule or a content group by its id, `*` for the Default rule,
    /// `type.<category>` (`type.tv`) for a built-in content type of Folders by content. `None`: nothing by that id.
    pub fn target(&self, id: &str) -> Option<RuleTarget> {
        if id == "*" {
            return Some(RuleTarget::Default);
        }
        if let Some(c) = id.strip_prefix("type.") {
            return Category::ALL.iter().copied().find(|x| x.as_str() == c).map(RuleTarget::Category);
        }
        if self.get(id).is_some() {
            return Some(RuleTarget::Rule(id.to_owned()));
        }
        self.content_group(id).map(|_| RuleTarget::Content(id.to_owned()))
    }

    /// Does the entry `t` govern `a`? A seeding rule: it is the rule that matched (or was linked). The Default rule:
    /// no rule matched. A content group: it is the torrent's group. A content type: the torrent is of it and in no
    /// group (a group's folders come first).
    pub fn governs(&self, t: &RuleTarget, a: &TorrentAttrs<'_>) -> bool {
        match t {
            RuleTarget::Rule(_) | RuleTarget::Default => self.governs_in(t, a, None),
            RuleTarget::Content(_) | RuleTarget::Category(_) => self.governs_in(t, a, self.content_for(a)),
        }
    }

    /// [`governs`](Self::governs) with the group of `a` already known (from a [`ContentIndex`]).
    pub fn governs_in(&self, t: &RuleTarget, a: &TorrentAttrs<'_>, group: Option<&ContentRule>) -> bool {
        match t {
            RuleTarget::Rule(id) => self.find(a).is_some_and(|(r, _)| &r.id == id),
            RuleTarget::Default => self.find(a).is_none(),
            RuleTarget::Content(id) => group.is_some_and(|c| &c.id == id),
            RuleTarget::Category(c) => a.category == *c && group.is_none(),
        }
    }

    /// How many of `torrents` would be governed by rule `id` ("affects 48 torrents").
    pub fn count_affected<'a>(&self, id: &str, torrents: impl IntoIterator<Item = TorrentAttrs<'a>>) -> usize {
        torrents.into_iter().filter(|a| self.find(a).is_some_and(|(r, _)| r.id == id)).count()
    }

    fn checked(&mut self, f: impl FnOnce(&mut Self)) -> Result<(), Vec<FieldError>> {
        let backup = (self.rules.clone(), self.default.clone(), self.content.clone());
        f(self);
        let errs = self.validate();
        if errs.is_empty() {
            Ok(())
        } else {
            (self.rules, self.default, self.content) = backup;
            Err(errs)
        }
    }

    /// Append a content group (validated; nothing changes when it is refused).
    pub fn add_content(&mut self, group: ContentRule) -> Result<(), Vec<FieldError>> {
        self.checked(|s| s.content.push(group))
    }

    /// Insert a rule at `index` (clamped; `None` = end of the list, still before Default).
    pub fn add_rule(&mut self, rule: Rule, index: Option<usize>) -> Result<(), Vec<FieldError>> {
        self.checked(|s| {
            let at = index.unwrap_or(s.rules.len()).min(s.rules.len());
            s.rules.insert(at, rule);
        })
    }

    /// Replace the rule with the same id.
    pub fn update_rule(&mut self, rule: Rule) -> Result<(), Vec<FieldError>> {
        if self.get(&rule.id).is_none() {
            return Err(vec![FieldError::new("id", format!("no rule `{}`", rule.id))]);
        }
        self.checked(|s| {
            if let Some(slot) = s.rules.iter_mut().find(|r| r.id == rule.id) {
                *slot = rule;
            }
        })
    }

    /// Remove a rule. The Default rule is not in the list and cannot be removed.
    pub fn remove_rule(&mut self, id: &str) -> Option<Rule> {
        let i = self.rules.iter().position(|r| r.id == id)?;
        Some(self.rules.remove(i))
    }

    /// Move a rule to `new_index` (clamped). Returns false if the id is unknown.
    pub fn move_rule(&mut self, id: &str, new_index: usize) -> bool {
        let Some(i) = self.rules.iter().position(|r| r.id == id) else { return false };
        let r = self.rules.remove(i);
        let at = new_index.min(self.rules.len());
        self.rules.insert(at, r);
        true
    }

    /// Enable or disable a rule. Returns false if the id is unknown.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        match self.rules.iter_mut().find(|r| r.id == id) {
            Some(r) => {
                r.enabled = enabled;
                true
            }
            None => false,
        }
    }

    /// Replace the Default rule.
    pub fn set_default(&mut self, d: DefaultRule) -> Result<(), Vec<FieldError>> {
        self.checked(|s| s.default = d)
    }
}

fn has_template_key(t: &toml::Table) -> bool {
    t.get("default").and_then(toml::Value::as_table).is_some_and(|d| d.contains_key("template"))
        || t.get("rule").and_then(toml::Value::as_array).is_some_and(|a| a.iter().any(|r| r.get("template").is_some()))
}

/// Files written while locations could be destination templates have `template = "..."` on a rule.
/// Templates are gone (SPEC §7A.3, 2026-10-14): the key becomes `finished_dir`, a plain folder: the
/// fixed part in front of the first `{`; when nothing is left, the override is dropped.
fn migrate_templates(text: &str) -> Option<String> {
    let mut t: toml::Table = text.parse().ok()?;
    if !has_template_key(&t) {
        return None;
    }
    let mut tables: Vec<&mut toml::Table> = Vec::new();
    for (key, v) in t.iter_mut() {
        match (key.as_str(), v) {
            ("default", toml::Value::Table(d)) => tables.push(d),
            ("rule", toml::Value::Array(a)) => tables.extend(a.iter_mut().filter_map(toml::Value::as_table_mut)),
            _ => {}
        }
    }
    for r in tables {
        let Some(old) = r.remove("template") else { continue };
        let plain = old.as_str().map(fixed_prefix).unwrap_or_default();
        if !plain.is_empty() && !r.contains_key("finished_dir") {
            r.insert("finished_dir".into(), toml::Value::String(plain));
        }
    }
    toml::to_string(&t).ok()
}

impl Document for RuleSet {
    const FILE: &'static str = "rules.toml";

    fn defaults() -> Self {
        RuleSet::default()
    }

    fn parse_str(text: &str) -> Result<Parsed<Self>, DocError> {
        let migrated = migrate_templates(text);
        let text = migrated.as_deref().unwrap_or(text);
        let (mut v, unknown, mut warnings) = parse_toml::<RuleSet>(Self::FILE, text, RULES_VERSION)?;
        v.unknown = unknown;
        // v2: the Default rule's goal went from "ratio 1.0 or 7 days, then stop" to "seed forever". A v1 file carries
        // the old default written out; exactly that is the default, not a choice, so it follows the new one. Any other
        // goal or action was set on purpose and stays. The store rewrites the file once (`file_is_outdated`).
        if v.version < 2
            && v.default.goal == (SeedingGoal::RatioOrTime { ratio: 1.0, time: Secs::days(7) })
            && v.default.on_goal == OnGoal::StopKeep
        {
            v.default.goal = SeedingGoal::Forever;
        }
        if v.version < RULES_VERSION {
            v.version = RULES_VERSION;
        }
        let errors = v.validate();
        if !errors.is_empty() {
            return Err(DocError::Invalid { file: Self::FILE, errors });
        }
        warnings.extend(v.shadow_warnings());
        warnings.extend(v.content_warnings());
        Ok(Parsed { value: v, warnings })
    }

    fn file_is_outdated(text: &str) -> bool {
        text.parse::<toml::Table>().is_ok_and(|t| {
            has_template_key(&t) || t.get("version").and_then(toml::Value::as_integer).is_some_and(|v| v < i64::from(RULES_VERSION))
        })
    }

    fn render(&self) -> Result<String, DocError> {
        let errors = self.validate();
        if !errors.is_empty() {
            return Err(DocError::Invalid { file: Self::FILE, errors });
        }
        let table = toml::Table::try_from(self).map_err(|e| DocError::Parse {
            file: Self::FILE,
            line: None,
            column: None,
            message: e.to_string(),
        })?;
        render_table(Self::FILE, table, &self.unknown, HEADER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Unix-style absolute test path made absolute on this system: unchanged on Unix, a drive letter in front on Windows.
    fn abs(p: &str) -> String {
        if cfg!(windows) { format!("C:{p}") } else { p.to_string() }
    }

    /// A TOML test document whose quoted Unix-style absolute paths (`"/x"`) are made absolute on this system.
    fn win(doc: &str) -> String {
        if cfg!(windows) { doc.replace("\"/", "\"C:/") } else { doc.to_string() }
    }

    const EXAMPLE: &str = r##"
version = 1

[default]
goal = { kind = "ratio_or_time", ratio = 1.0, time = "7d" }

[[rule]]
id = "x-download-only"
name = "X: download only"
match = { tracker = "tracker-x" }
goal = { kind = "stop_when_finished" }

[[rule]]
id = "y-ratio"
name = "Y: seed to 1.0"
match = { tracker = ["tracker-y", "tracker-y2"] }
goal = { kind = "ratio", ratio = 1.0 }

[[rule]]
id = "z-high"
name = "Z: priority, H&R safe"
match = { tracker = "tracker-z" }
priority = "high"
goal = { kind = "ratio", ratio = 2.0 }
min_seed_time = "72h"
on_goal = "remove_keep_files"
up_limit = 1000000

[[rule]]
id = "public-software"
name = "Public software: seed longer"
match = { tracker = "public", private = false, category = "software" }
goal = { kind = "ratio", ratio = 3.0 }
finished_dir = "~/Software"
"##;

    fn attrs<'a>(tracker: Option<&'a str>, private: bool, category: Category) -> TorrentAttrs<'a> {
        TorrentAttrs { tracker, linked_rule: None, private, category, name: "" }
    }

    fn example() -> RuleSet {
        RuleSet::parse_str(EXAMPLE).unwrap().value
    }

    #[test]
    fn spec_example_resolves_as_documented() {
        let rs = example();
        let x = rs.resolve(&attrs(Some("tracker-x"), true, Category::Movie));
        assert_eq!(x.source, PolicySource::Rule("x-download-only".into()));
        assert_eq!(x.goal, SeedingGoal::StopWhenFinished);
        assert_eq!(x.priority, Priority::Normal, "inherited from Default");
        let y = rs.resolve(&attrs(Some("tracker-y2"), true, Category::Tv));
        assert_eq!(y.goal, SeedingGoal::Ratio { ratio: 1.0 });
        let z = rs.resolve(&attrs(Some("tracker-z"), true, Category::Music));
        assert_eq!((z.priority, z.min_seed_time, z.on_goal, z.up_limit), (Priority::High, Some(Secs::hours(72)), OnGoal::RemoveKeepFiles, Some(1_000_000)));
        assert!(!z.goal_reached(5.0, Secs::hours(71)), "H&R floor holds even far past the ratio");
        assert!(z.goal_reached(2.0, Secs::hours(72)));
        let p = rs.resolve(&attrs(None, false, Category::Software));
        assert_eq!(p.finished_dir.as_deref(), Some("~/Software"));
        assert_eq!(p.goal, SeedingGoal::Ratio { ratio: 3.0 });
        let d = rs.resolve(&attrs(None, false, Category::Movie));
        assert_eq!(d.source, PolicySource::Default);
        assert_eq!(d.goal, SeedingGoal::Forever);
        // Public rule requires "no profile": a private software torrent from an unknown tracker misses it.
        assert_eq!(rs.resolve(&attrs(None, true, Category::Software)).source, PolicySource::Default);
    }

    /// Straight-line reference implementation to compare `resolve` against, over a full grid.
    fn reference(rs: &RuleSet, a: &TorrentAttrs<'_>) -> (Option<String>, SeedingGoal, Priority, OnGoal) {
        let mut chosen: Option<&Rule> = None;
        if let Some(l) = a.linked_rule {
            for r in &rs.rules {
                if r.id == l && r.enabled {
                    let priv_ok = match r.when.private {
                        Some(p) => p == a.private,
                        None => true,
                    };
                    let cat_ok = r.when.category.is_empty() || r.when.category.contains(&a.category);
                    if priv_ok && cat_ok {
                        chosen = Some(r);
                    }
                }
            }
        }
        if chosen.is_none() {
            for r in &rs.rules {
                if !r.enabled {
                    continue;
                }
                let t_ok = r.when.tracker.is_empty()
                    || r.when.tracker.iter().any(|t| (t == "public" && a.tracker.is_none()) || Some(t.as_str()) == a.tracker);
                let p_ok = r.when.private.is_none_or(|p| p == a.private);
                let c_ok = r.when.category.is_empty() || r.when.category.contains(&a.category);
                if t_ok && p_ok && c_ok {
                    chosen = Some(r);
                    break;
                }
            }
        }
        (
            chosen.map(|r| r.id.clone()),
            chosen.and_then(|r| r.goal).unwrap_or(rs.default.goal),
            chosen.and_then(|r| r.priority).unwrap_or(rs.default.priority),
            chosen.and_then(|r| r.on_goal).unwrap_or(rs.default.on_goal),
        )
    }

    fn grid_ruleset() -> RuleSet {
        let mut rs = RuleSet::default();
        let mk = |id: &str, t: &[&str], p: Option<bool>, c: &[Category], enabled: bool, prio: Priority| Rule {
            id: id.into(),
            name: id.into(),
            enabled,
            when: Match { tracker: t.iter().map(|s| s.to_string()).collect(), private: p, category: c.to_vec() },
            priority: Some(prio),
            goal: Some(SeedingGoal::Forever),
            ..Rule::default()
        };
        for r in [
            mk("ra", &["a"], None, &[], true, Priority::High),
            mk("off", &["b"], None, &[], false, Priority::Low),
            mk("b-tv", &["b"], Some(true), &[Category::Tv], true, Priority::Low),
            mk("pub-sw", &["public"], Some(false), &[Category::Software, Category::Book], true, Priority::High),
            mk("any-music", &[], None, &[Category::Music], true, Priority::Low),
            mk("b-any", &["b", "a"], None, &[], true, Priority::Normal),
            mk("catch-private", &[], Some(true), &[], true, Priority::High),
        ] {
            rs.add_rule(r, None).unwrap();
        }
        rs
    }

    #[test]
    fn resolve_matches_reference_over_the_whole_grid() {
        let rs = grid_ruleset();
        let mut n = 0;
        for tracker in [None, Some("a"), Some("b"), Some("c")] {
            for linked in [None, Some("ra"), Some("b-tv"), Some("off"), Some("missing")] {
                for private in [false, true] {
                    for category in Category::ALL {
                        let a = TorrentAttrs { tracker, linked_rule: linked, private, category, name: "" };
                        let got = rs.resolve(&a);
                        let want = reference(&rs, &a);
                        let src = match &got.source {
                            PolicySource::Rule(i) | PolicySource::LinkedRule(i) => Some(i.clone()),
                            PolicySource::Default => None,
                        };
                        assert_eq!((src, got.goal, got.priority, got.on_goal), want, "{a:?}");
                        n += 1;
                    }
                }
            }
        }
        assert_eq!(n, 4 * 5 * 2 * Category::ALL.len());
    }

    #[test]
    fn linked_rule_waives_the_tracker_condition_only() {
        let rs = grid_ruleset();
        // "b-tv" needs private + tv. Linked from profile "zzz" it applies to a private TV torrent...
        let a = TorrentAttrs { tracker: Some("zzz"), linked_rule: Some("b-tv"), private: true, category: Category::Tv, name: "" };
        assert_eq!(rs.resolve(&a).source, PolicySource::LinkedRule("b-tv".into()));
        // ...but not to a movie: the link does not override the rule's own conditions.
        let a = TorrentAttrs { category: Category::Movie, ..a };
        assert_ne!(rs.resolve(&a).source, PolicySource::LinkedRule("b-tv".into()));
        // A disabled linked rule is ignored.
        let a = TorrentAttrs { tracker: Some("b"), linked_rule: Some("off"), private: false, category: Category::Movie, name: "" };
        assert_eq!(rs.resolve(&a).source, PolicySource::Rule("b-any".into()));
    }

    #[test]
    fn first_match_wins_not_best_match() {
        let rs = grid_ruleset();
        // "ra" (tracker a) is above "b-any" (b or a): a torrent from tracker a gets ra.
        let r = rs.resolve(&attrs(Some("a"), false, Category::Music));
        assert_eq!(r.source, PolicySource::Rule("ra".into()));
        // Moving the music rule to the top changes the winner, nothing else does.
        let mut rs2 = rs.clone();
        assert!(rs2.move_rule("any-music", 0));
        assert_eq!(rs2.resolve(&attrs(Some("a"), false, Category::Music)).source, PolicySource::Rule("any-music".into()));
    }

    #[test]
    fn inherits_missing_actions_and_filters_zero_limit() {
        let mut rs = RuleSet::default();
        rs.set_default(DefaultRule { priority: Priority::Low, up_limit: Some(500), min_seed_time: Some(Secs::hours(1)), ..DefaultRule::default() }).unwrap();
        rs.add_rule(Rule { id: "r".into(), name: "r".into(), up_limit: Some(0), ..Rule::default() }, None).unwrap();
        let p = rs.resolve(&attrs(None, false, Category::Other));
        assert_eq!(p.source, PolicySource::Rule("r".into()));
        assert_eq!((p.priority, p.min_seed_time, p.up_limit), (Priority::Low, Some(Secs::hours(1)), None), "0 = unlimited overrides the default's 500");
    }

    #[test]
    fn private_floor_applies_to_private_torrents_and_rule_floor_wins() {
        let ten = Some(Secs::days(10));
        let mut rs = RuleSet::default();
        rs.set_default(DefaultRule { goal: SeedingGoal::Ratio { ratio: 1.0 }, ..DefaultRule::default() }).unwrap();
        rs.add_rule(Rule { id: "own".into(), name: "own".into(), when: Match { category: vec![Category::Music], ..Match::default() }, min_seed_time: Some(Secs::hours(72)), ..Rule::default() }, None).unwrap();
        // Private, no rule floor: the global floor holds the goal back.
        let p = rs.resolve_with_floor(&attrs(None, true, Category::Movie), ten);
        assert_eq!(p.min_seed_time, ten);
        assert!(!p.goal_reached(5.0, Secs::days(9)));
        assert!(p.goal_reached(5.0, Secs::days(10)));
        // Public torrents are unaffected.
        let p = rs.resolve_with_floor(&attrs(None, false, Category::Movie), ten);
        assert_eq!(p.min_seed_time, None);
        assert!(p.goal_reached(5.0, Secs::from_secs(0)));
        // A rule's own floor wins, even a shorter one.
        let p = rs.resolve_with_floor(&attrs(None, true, Category::Music), ten);
        assert_eq!(p.min_seed_time, Some(Secs::hours(72)));
        // Off (None or 0) changes nothing.
        for off in [None, Some(Secs(0))] {
            assert_eq!(rs.resolve_with_floor(&attrs(None, true, Category::Movie), off).min_seed_time, None);
        }
        // A longer Default-rule floor is kept; `resolve` is the no-global-floor form.
        rs.set_default(DefaultRule { min_seed_time: Some(Secs::days(14)), ..rs.default.clone() }).unwrap();
        assert_eq!(rs.resolve_with_floor(&attrs(None, true, Category::Movie), ten).min_seed_time, Some(Secs::days(14)));
        assert_eq!(rs.resolve(&attrs(None, true, Category::Movie)).min_seed_time, Some(Secs::days(14)));
    }

    #[test]
    fn goals_reach_correctly() {
        let t = Secs::hours(10);
        let cases = [
            (SeedingGoal::StopWhenFinished, 0.0, 0, true),
            (SeedingGoal::Forever, 1e9, u64::MAX / 2, false),
            (SeedingGoal::Ratio { ratio: 2.0 }, 1.99, 99_999_999, false),
            (SeedingGoal::Ratio { ratio: 2.0 }, 2.0, 0, true),
            (SeedingGoal::Time { time: t }, 0.0, 36_000, true),
            (SeedingGoal::Time { time: t }, 100.0, 35_999, false),
            (SeedingGoal::RatioOrTime { ratio: 2.0, time: t }, 2.0, 0, true),
            (SeedingGoal::RatioOrTime { ratio: 2.0, time: t }, 0.0, 36_000, true),
            (SeedingGoal::RatioOrTime { ratio: 2.0, time: t }, 1.0, 100, false),
            (SeedingGoal::RatioAndTime { ratio: 2.0, time: t }, 2.0, 100, false),
            (SeedingGoal::RatioAndTime { ratio: 2.0, time: t }, 1.0, 36_000, false),
            (SeedingGoal::RatioAndTime { ratio: 2.0, time: t }, 2.0, 36_000, true),
        ];
        for (g, ratio, secs, want) in cases {
            assert_eq!(g.reached(ratio, Secs(secs)), want, "{g:?} {ratio} {secs}");
        }
    }

    #[test]
    fn priority_weights_are_4_2_1() {
        assert_eq!([Priority::High, Priority::Normal, Priority::Low].map(Priority::weight), [4, 2, 1]);
    }

    #[test]
    fn crud_keeps_order_and_rolls_back_invalid_changes() {
        let mut rs = example();
        let before = rs.clone();
        assert!(rs.add_rule(Rule { id: "x-download-only".into(), name: "dup".into(), ..Rule::default() }, None).is_err());
        assert!(rs.add_rule(Rule { id: "default".into(), name: "n".into(), ..Rule::default() }, None).is_err(), "reserved");
        assert!(rs.add_rule(Rule { id: "bad".into(), name: "n".into(), goal: Some(SeedingGoal::Ratio { ratio: f64::NAN }), ..Rule::default() }, None).is_err());
        assert!(rs.add_rule(Rule { id: "bad2".into(), name: "n".into(), finished_dir: Some("relative/dir".into()), ..Rule::default() }, None).is_err());
        assert_eq!(rs, before, "failed edits change nothing");
        rs.add_rule(Rule { id: "first".into(), name: "First".into(), ..Rule::default() }, Some(0)).unwrap();
        assert_eq!(rs.rules[0].id, "first");
        assert!(rs.move_rule("first", 99));
        assert_eq!(rs.rules.last().unwrap().id, "first");
        assert!(!rs.move_rule("nope", 0));
        assert!(rs.set_enabled("first", false) && !rs.set_enabled("nope", true));
        assert!(rs.update_rule(Rule { id: "nope".into(), name: "n".into(), ..Rule::default() }).is_err());
        assert!(rs.remove_rule("first").is_some() && rs.remove_rule("first").is_none());
        assert_eq!(rs.rules.len(), 4);
    }

    #[test]
    fn default_rule_cannot_be_deleted_and_is_always_last() {
        let mut rs = RuleSet::default();
        assert!(rs.remove_rule("default").is_none());
        // An empty or default-less file still has a Default rule.
        assert_eq!(RuleSet::parse_str("").unwrap().value.default, DefaultRule::default());
        assert_eq!(RuleSet::parse_str("[[rule]]\nid=\"a\"\nname=\"A\"\n").unwrap().value.default, DefaultRule::default());
        // A rule with no conditions is a catch-all, but still above Default.
        rs.add_rule(Rule { id: "all".into(), name: "all".into(), priority: Some(Priority::High), ..Rule::default() }, None).unwrap();
        assert_eq!(rs.resolve(&attrs(None, false, Category::Other)).priority, Priority::High);
    }

    #[test]
    fn a_rule_template_of_an_older_file_becomes_a_plain_folder() {
        let old = &win("[default]\ntemplate = \"~/Seeding/{name}/\"\n[[rule]]\nid = \"a\"\nname = \"A\"\ntemplate = \"~/Software/{name}\"\n\
                   [[rule]]\nid = \"b\"\nname = \"B\"\ntemplate = \"{name}\"\n[[rule]]\nid = \"c\"\nname = \"C\"\ntemplate = \"/data/plain\"\n");
        assert!(RuleSet::file_is_outdated(old));
        let p = RuleSet::parse_str(old).unwrap();
        assert!(p.warnings.iter().all(|w| !w.path.contains("template")), "{:?}", p.warnings);
        let rs = p.value;
        assert_eq!(rs.default.finished_dir.as_deref(), Some("~/Seeding"));
        assert_eq!(rs.get("a").unwrap().finished_dir.as_deref(), Some("~/Software"));
        assert_eq!(rs.get("b").unwrap().finished_dir, None, "nothing fixed in front: the default");
        assert_eq!(rs.get("c").unwrap().finished_dir.as_deref(), Some(abs("/data/plain").as_str()));
        let out = rs.render().unwrap();
        assert!(!out.contains("template"), "{out}");
        assert!(!RuleSet::file_is_outdated(&out));
        assert_eq!(RuleSet::parse_str(&out).unwrap().value, rs);
    }

    #[test]
    fn count_affected_previews_a_rule() {
        let rs = example();
        let torrents = [
            attrs(Some("tracker-x"), true, Category::Movie),
            attrs(Some("tracker-x"), true, Category::Tv),
            attrs(Some("tracker-z"), true, Category::Tv),
            attrs(None, false, Category::Software),
        ];
        assert_eq!(rs.count_affected("x-download-only", torrents), 2);
        assert_eq!(rs.count_affected("public-software", torrents), 1);
        assert_eq!(rs.count_affected("nope", torrents), 0);
    }

    #[test]
    fn file_roundtrip_and_validation_errors() {
        let p = RuleSet::parse_str(EXAMPLE).unwrap();
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
        let out = p.value.render().unwrap();
        assert_eq!(RuleSet::parse_str(&out).unwrap().value, p.value);

        let bad = "[default]\ngoal = { kind = \"ratio\", ratio = -1 }\n[[rule]]\nid = \"A\"\nname = \"\"\ngoal = { kind = \"time\", time = \"0s\" }\nmatch = { tracker = [\"Bad Id\"] }\n";
        let Err(DocError::Invalid { errors, .. }) = RuleSet::parse_str(bad) else { panic!() };
        let paths: Vec<_> = errors.iter().map(|e| e.path.as_str()).collect();
        for want in ["default.goal.ratio", "rule[0].id", "rule[0].name", "rule[0].goal.time", "rule[0].match.tracker[0]"] {
            assert!(paths.contains(&want), "{want} in {paths:?}");
        }
        // A goal whose required field is missing is a parse error with a location.
        let err = RuleSet::parse_str("[default]\ngoal = { kind = \"ratio\" }\n").unwrap_err();
        assert!(matches!(err, DocError::Parse { .. }), "{err}");
        // Unknown category / goal kind name the problem.
        let err = RuleSet::parse_str("[[rule]]\nid=\"a\"\nname=\"a\"\nmatch = { category = \"games\" }\n").unwrap_err();
        assert!(err.to_string().contains("games"), "{err}");
    }

    #[test]
    fn unknown_keys_warn_and_unreachable_rules_are_flagged() {
        let text = "[[rule]]\nid=\"all\"\nname=\"all\"\nstop_wen = \"typo\"\n[[rule]]\nid=\"never\"\nname=\"never\"\nmatch = { private = true }\n";
        let p = RuleSet::parse_str(text).unwrap();
        let msgs: Vec<_> = p.warnings.iter().map(|w| format!("{w}")).collect();
        assert!(msgs.iter().any(|m| m.contains("rule[0].stop_wen")), "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("never matches") && m.contains("`all`")), "{msgs:?}");
    }

    #[test]
    fn single_string_and_list_are_equivalent() {
        let a = RuleSet::parse_str("[[rule]]\nid=\"a\"\nname=\"a\"\nmatch = { tracker = \"t\", category = \"tv\" }\n").unwrap().value;
        let b = RuleSet::parse_str("[[rule]]\nid=\"a\"\nname=\"a\"\nmatch = { tracker = [\"t\"], category = [\"tv\"] }\n").unwrap().value;
        assert_eq!(a, b);
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    const DOC: &str = r##"
version = 1

[[rule]]
id = "busy-only"
name = "Busy only"
match = { tracker = "tracker-a" }
stop_when_idle = { below = "500 MB", hours = 72 }

[[rule]]
id = "never-idle"
name = "Never idle"
match = { tracker = "tracker-b" }
stop_when_idle = false

[[rule]]
id = "plain"
name = "Plain"
match = { tracker = "tracker-c" }
stop_when_idle = { below = 2000000000 }
"##;

    fn attrs(t: &str) -> TorrentAttrs<'_> {
        TorrentAttrs { tracker: Some(t), linked_rule: None, private: false, category: Category::Other, name: "" }
    }

    #[test]
    fn sizes_parse_and_print() {
        assert_eq!(parse_bytes("1 GB"), Ok(1_000_000_000));
        assert_eq!(parse_bytes("500MB"), Ok(500_000_000));
        assert_eq!(parse_bytes("1.5 tb"), Ok(1_500_000_000_000));
        assert_eq!(parse_bytes("2 GiB"), Ok(2_147_483_648));
        assert_eq!(parse_bytes("42"), Ok(42));
        assert!(parse_bytes("lots").is_err() && parse_bytes("1 parsec").is_err() && parse_bytes("").is_err());
        assert_eq!(format_bytes(1_000_000_000), "1 GB");
        assert_eq!(format_bytes(1_500_000_000), "1500 MB");
        assert_eq!(format_bytes(1234), "1234 B");
        assert_eq!(parse_bytes(&format_bytes(1_234_567)), Ok(1_234_567));
    }

    #[test]
    fn rule_values_override_the_global_one_and_can_turn_it_off() {
        let rs = RuleSet::parse_str(DOC).unwrap().value;
        let global = Some(IdleStop { below: 1_000_000_000, hours: 150 });
        let r = |t: &str| rs.resolve_full(&attrs(t), None, global).idle;
        assert_eq!(r("tracker-a"), Some(IdleStop { below: 500_000_000, hours: 72 }), "the rule's own numbers");
        assert_eq!(r("tracker-b"), None, "`false` switches it off for this rule");
        assert_eq!(r("tracker-c"), Some(IdleStop { below: 2_000_000_000, hours: 150 }), "hours default to 150");
        assert_eq!(r("elsewhere"), global, "no rule: the global setting");
        assert_eq!(rs.resolve_full(&attrs("elsewhere"), None, None).idle, None, "off by default");
        assert_eq!(rs.resolve(&attrs("tracker-a")).idle.map(|i| i.hours), Some(72));
    }

    #[test]
    fn it_round_trips_through_the_file() {
        let rs = RuleSet::parse_str(DOC).unwrap().value;
        let text = rs.render().unwrap();
        assert!(text.contains("stop_when_idle"), "{text}");
        assert!(text.contains("500 MB"), "{text}");
        let again = RuleSet::parse_str(&text).unwrap().value;
        assert_eq!(again.rules, rs.rules);
    }

    #[test]
    fn bad_values_are_refused_with_a_field_path() {
        for bad in ["{ below = \"1 GB\", hours = 0 }", "{ below = \"1 GB\", hours = 99999 }", "{ below = 0 }", "true"] {
            let doc = format!("version = 1\n[[rule]]\nid = \"x\"\nname = \"X\"\nstop_when_idle = {bad}\n");
            assert!(RuleSet::parse_str(&doc).is_err(), "{bad}");
        }
    }

    /// Failure: a rules file of version 1 kept stopping torrents at ratio 1.0 or 7 days after the default became "seed
    /// forever" (the old default is written out in it), or a goal the user chose was replaced by the migration.
    #[test]
    fn a_version_1_file_with_the_old_default_seeds_forever_and_a_chosen_goal_stays() {
        let old = "version = 1\n[default]\non_goal = \"stop_keep\"\npriority = \"normal\"\n[default.goal]\nkind = \"ratio_or_time\"\nratio = 1.0\ntime = \"7d\"\n";
        assert!(RuleSet::file_is_outdated(old), "the store rewrites it once");
        let v = RuleSet::parse_str(old).unwrap().value;
        assert_eq!((v.version, v.default.goal), (RULES_VERSION, SeedingGoal::Forever));
        assert!(!RuleSet::file_is_outdated(&v.render().unwrap()));
        let chosen = old.replace("ratio = 1.0", "ratio = 2.0");
        assert_eq!(RuleSet::parse_str(&chosen).unwrap().value.default.goal, SeedingGoal::RatioOrTime { ratio: 2.0, time: Secs::days(7) });
        let removes = old.replace("stop_keep", "remove_keep_files");
        assert_eq!(RuleSet::parse_str(&removes).unwrap().value.default.goal, SeedingGoal::RatioOrTime { ratio: 1.0, time: Secs::days(7) });
        // Written by this version: the same goal is a choice now, and stays.
        let v2 = old.replace("version = 1", "version = 2");
        assert_eq!(RuleSet::parse_str(&v2).unwrap().value.default.goal, SeedingGoal::RatioOrTime { ratio: 1.0, time: Secs::days(7) });
    }
}

#[cfg(test)]
mod content_tests {
    use super::*;

    fn abs(p: &str) -> String {
        if cfg!(windows) { format!("C:{p}") } else { p.to_string() }
    }

    fn at<'a>(name: &'a str, tracker: Option<&'a str>, private: bool, category: Category) -> TorrentAttrs<'a> {
        TorrentAttrs { tracker, linked_rule: None, private, category, name }
    }

    fn reality() -> ContentRule {
        ContentRule {
            id: "reality".into(),
            name: "Reality".into(),
            icon: "reality".into(),
            terms: vec!["below deck".into(), "the traitors".into()],
            finished_dir: Some(abs("/media/Reality")),
            incomplete_dir: Some(abs("/media/.inc")),
            ..ContentRule::default()
        }
    }

    /// The rules of a private tracker with its own 72 h floor, and a Default rule that seeds to ratio 1.
    fn with_tracker_rule() -> RuleSet {
        let mut rs = RuleSet::default();
        rs.set_default(DefaultRule { goal: SeedingGoal::Ratio { ratio: 1.0 }, ..DefaultRule::default() }).unwrap();
        rs.add_rule(
            Rule {
                id: "tl".into(),
                name: "TL".into(),
                when: Match { tracker: vec!["tl".into()], ..Match::default() },
                min_seed_time: Some(Secs::hours(72)),
                priority: Some(Priority::High),
                ..Rule::default()
            },
            None,
        )
        .unwrap();
        rs
    }

    /// Failure: a torrent of the group did not get its folders, or one outside it did.
    #[test]
    fn a_matching_group_gives_its_folders_and_others_get_none() {
        let mut rs = with_tracker_rule();
        rs.add_content(reality()).unwrap();
        let p = rs.resolve(&at("Below.Deck.S11E02.1080p", None, false, Category::Tv));
        assert_eq!(p.content.as_deref(), Some("reality"));
        assert_eq!(p.content_finished_dir, Some(abs("/media/Reality")));
        assert_eq!(p.content_incomplete_dir, Some(abs("/media/.inc")));
        let other = rs.resolve(&at("Some.Other.Show.S01E01", None, false, Category::Tv));
        assert_eq!((other.content, other.content_finished_dir), (None, None));
    }

    /// Failure: per field, the wrong layer won on a public torrent whose rule is not a tracker's: a group's unset
    /// field hid the Seeding rule's, or the Seeding rule's beat the group's own.
    #[test]
    fn on_a_public_torrent_each_field_comes_from_the_group_when_it_sets_it() {
        let mut rs = with_tracker_rule();
        rs.set_default(DefaultRule { goal: SeedingGoal::Ratio { ratio: 1.0 }, priority: Priority::High, up_limit: Some(9_000_000), ..DefaultRule::default() }).unwrap();
        rs.add_content(ContentRule { goal: Some(SeedingGoal::StopWhenFinished), up_limit: Some(500_000), on_goal: Some(OnGoal::RemoveKeepFiles), ..reality() }).unwrap();
        let p = rs.resolve(&at("below_deck_s01", None, false, Category::Tv));
        assert_eq!(p.source, PolicySource::Default);
        assert_eq!((p.goal, p.up_limit, p.on_goal), (SeedingGoal::StopWhenFinished, Some(500_000), OnGoal::RemoveKeepFiles), "the group's own");
        assert_eq!(p.priority, Priority::High, "unset in the group: the Default rule's");
        let q = rs.resolve(&at("Unrelated", None, false, Category::Tv));
        assert_eq!((q.goal, q.up_limit), (SeedingGoal::Ratio { ratio: 1.0 }, Some(9_000_000)), "no group: the Seeding rules alone");
    }

    /// Failure: a group made a tracker's torrent stop, be deleted or starve before its rule allowed. The tracker rule
    /// seeds to ratio 2 and 72 h; the group says "stop when finished, then remove and delete the files" with a 1 KB/s
    /// upload limit and low priority. On the tracker's private torrent the goal must be both, the rule's action at
    /// goal stays, and the limit and the priority never go lower than the rule's.
    #[test]
    fn on_a_trackers_torrent_a_group_can_only_add_obligations() {
        let mut rs = RuleSet::default();
        rs.add_rule(
            Rule {
                id: "tl".into(),
                name: "TL".into(),
                when: Match { tracker: vec!["tl".into()], ..Match::default() },
                goal: Some(SeedingGoal::RatioAndTime { ratio: 2.0, time: Secs::hours(72) }),
                on_goal: Some(OnGoal::StopKeep),
                up_limit: Some(2_000_000),
                priority: Some(Priority::Normal),
                stop_when_idle: Some(IdleSetting::On(IdleStop { below: 1_000_000_000, hours: 150 })),
                ..Rule::default()
            },
            None,
        )
        .unwrap();
        rs.add_content(ContentRule {
            goal: Some(SeedingGoal::StopWhenFinished),
            on_goal: Some(OnGoal::RemoveDeleteFiles),
            up_limit: Some(1_000),
            priority: Some(Priority::Low),
            stop_when_idle: Some(IdleSetting::On(IdleStop { below: 5_000_000_000, hours: 24 })),
            ..reality()
        })
        .unwrap();
        for private in [true, false] {
            let p = rs.resolve(&at("Below.Deck.S01", Some("tl"), private, Category::Tv));
            assert_eq!(p.goal, SeedingGoal::RatioAndTime { ratio: 2.0, time: Secs::hours(72) }, "private {private}: the rule's goal must also be met");
            assert!(!p.goal_reached(0.05, Secs::hours(1)), "never stopped at ratio 0.05");
            assert_eq!(p.on_goal, OnGoal::StopKeep, "the rule's action at goal: the files are never deleted by the group");
            assert_eq!(p.up_limit, Some(2_000_000), "never starved below the rule's limit");
            assert_eq!(p.priority, Priority::Normal, "never a lower priority");
            assert_eq!(p.idle, Some(IdleStop { below: 1_000_000_000, hours: 150 }), "the inactive stop never sooner");
        }
        // A group's goal stricter than the rule's does apply, and so does seeding forever or no upload limit.
        rs.content[0].goal = Some(SeedingGoal::Ratio { ratio: 5.0 });
        rs.content[0].up_limit = Some(0);
        rs.content[0].stop_when_idle = Some(IdleSetting::Off);
        let p = rs.resolve(&at("Below.Deck.S01", Some("tl"), true, Category::Tv));
        assert_eq!((p.goal, p.up_limit, p.idle), (SeedingGoal::RatioAndTime { ratio: 5.0, time: Secs::hours(72) }, None, None));
        // A private torrent of no tracker rule is protected too.
        let p = rs.resolve(&at("Below.Deck.S01", None, true, Category::Tv));
        assert_eq!(p.on_goal, OnGoal::StopKeep);
    }

    /// The goal "both": never reached before each of the two is.
    #[test]
    fn both_goals_are_reached_only_when_each_is() {
        use SeedingGoal as G;
        let h = Secs::hours;
        let goals = [
            G::StopWhenFinished,
            G::Forever,
            G::Ratio { ratio: 1.0 },
            G::Ratio { ratio: 3.0 },
            G::Time { time: h(24) },
            G::Time { time: h(96) },
            G::RatioOrTime { ratio: 1.0, time: h(168) },
            G::RatioOrTime { ratio: 2.0, time: h(24) },
            G::RatioAndTime { ratio: 2.0, time: h(72) },
        ];
        for a in goals {
            for b in goals {
                let both = goal_both(a, b);
                for r in [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 9.0] {
                    for t in [0, 1, 24, 48, 72, 96, 168, 500] {
                        if both.reached(r, h(t)) {
                            assert!(a.reached(r, h(t)) && b.reached(r, h(t)), "{a:?} & {b:?} = {both:?} reached at {r}, {t} h");
                        }
                    }
                }
            }
        }
        assert_eq!(goal_both(G::Ratio { ratio: 1.0 }, G::Ratio { ratio: 3.0 }), G::Ratio { ratio: 3.0 }, "exact where it can be");
    }

    /// Failure: a content group shortened hit-and-run protection. Its own minimum seed time is shorter than the
    /// tracker rule's and than the global private floor, and its goal stops at once; the torrent must still seed for
    /// the longer floor. A longer floor of the group does apply.
    #[test]
    fn a_group_never_weakens_the_private_floor_or_a_tracker_rules_minimum() {
        let ten_days = Some(Secs::days(10));
        let mut rs = with_tracker_rule();
        rs.add_content(ContentRule { goal: Some(SeedingGoal::StopWhenFinished), min_seed_time: Some(Secs::hours(1)), ..reality() }).unwrap();
        // The tracker rule's own 72 h.
        let p = rs.resolve_with_floor(&at("Below.Deck.S01E01", Some("tl"), true, Category::Tv), ten_days);
        assert_eq!(p.min_seed_time, Some(Secs::hours(72)));
        assert!(!p.goal_reached(10.0, Secs::hours(71)), "stopping at once must wait for the floor");
        assert!(!p.goal_reached(0.5, Secs::hours(72)), "nor stop before the rule's own goal (ratio 1.0 from Default)");
        assert!(p.goal_reached(1.0, Secs::hours(72)));
        // No tracker rule: the 10-day private floor.
        let p = rs.resolve_with_floor(&at("Below.Deck.S01E01", Some("other"), true, Category::Tv), ten_days);
        assert_eq!(p.min_seed_time, ten_days);
        assert!(!p.goal_reached(10.0, Secs::days(9)));
        // Public: nothing to protect, the group's own hour.
        let p = rs.resolve_with_floor(&at("Below.Deck.S01E01", None, false, Category::Tv), ten_days);
        assert_eq!(p.min_seed_time, Some(Secs::hours(1)));
        // A longer floor in the group lengthens the tracker's.
        rs.content[0].min_seed_time = Some(Secs::days(20));
        let p = rs.resolve_with_floor(&at("Below.Deck.S01E01", Some("tl"), true, Category::Tv), ten_days);
        assert_eq!(p.min_seed_time, Some(Secs::days(20)));
    }

    /// Failure: a lower group won over a higher one that also matched, or a disabled group or one whose
    /// conditions fail still claimed the torrent.
    #[test]
    fn the_first_matching_enabled_group_wins_and_conditions_are_anded() {
        let mut rs = RuleSet::default();
        rs.add_content(ContentRule { id: "off".into(), name: "Off".into(), enabled: false, terms: vec!["deck".into()], ..ContentRule::default() }).unwrap();
        rs.add_content(ContentRule { when: Match { private: Some(true), ..Match::default() }, ..reality() }).unwrap();
        rs.add_content(ContentRule { id: "boats".into(), name: "Boats".into(), terms: vec!["deck".into()], ..ContentRule::default() }).unwrap();
        assert_eq!(rs.content_for(&at("Below.Deck", None, true, Category::Tv)).map(|c| c.id.as_str()), Some("reality"));
        assert_eq!(rs.content_for(&at("Below.Deck", None, false, Category::Tv)).map(|c| c.id.as_str()), Some("boats"), "private only: the next group");
        // A group with no usable term matches nothing, whatever its conditions.
        let mut empty = RuleSet::default();
        empty.add_content(ContentRule { id: "e".into(), name: "E".into(), terms: vec!["...".into()], ..ContentRule::default() }).unwrap();
        assert!(empty.content_for(&at("Anything", None, false, Category::Tv)).is_none());
    }

    /// Failure: content groups were lost or changed by a save, or a file written before groups existed loaded
    /// differently.
    #[test]
    fn groups_round_trip_and_old_files_load_unchanged() {
        let mut rs = with_tracker_rule();
        rs.add_content(ContentRule { goal: Some(SeedingGoal::Ratio { ratio: 2.0 }), stop_when_idle: Some(IdleSetting::Off), ..reality() }).unwrap();
        let text = rs.render().unwrap();
        assert!(text.contains("[[content]]") && text.contains("below deck") && text.contains("icon = \"reality\""), "{text}");
        let back = RuleSet::parse_str(&text).unwrap();
        assert!(back.warnings.is_empty(), "{:?}", back.warnings);
        assert_eq!(back.value, rs);
        // An older file: no [[content]], nothing written for it, the same rules.
        let old = "version = 2\n[[rule]]\nid = \"a\"\nname = \"A\"\nmatch = { tracker = \"t\" }\n";
        let v = RuleSet::parse_str(old).unwrap();
        assert!(v.warnings.is_empty() && v.value.content.is_empty());
        assert!(!v.value.render().unwrap().lines().any(|l| l.starts_with("[[content]]")));
        assert!(!RuleSet::file_is_outdated(old));
        // A single term may be written as a string.
        let one = RuleSet::parse_str("[[content]]\nid = \"r\"\nname = \"R\"\nterms = \"below deck\"\n").unwrap().value;
        assert_eq!(one.content[0].terms, vec!["below deck".to_string()]);
        assert_eq!(one.content[0].icon, DEFAULT_CONTENT_ICON, "no icon: the default");
    }

    /// Failure: a hand-edited bad icon or term crashed the load or refused the whole file. They are warnings; the
    /// group still loads and is drawn with the default icon. A real error (a duplicate id) is still refused.
    #[test]
    fn a_bad_icon_or_term_is_reported_not_refused() {
        let text = "[[content]]\nid = \"r\"\nname = \"R\"\nicon = \"spaceship\"\nterms = [\"below deck\", \"--\"]\n";
        let p = RuleSet::parse_str(text).unwrap();
        let msgs: Vec<String> = p.warnings.iter().map(|w| w.to_string()).collect();
        assert!(msgs.iter().any(|m| m.contains("content[0].icon") && m.contains("spaceship")), "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("content[0].terms[1]")), "{msgs:?}");
        assert_eq!(content_icon(&p.value.content[0].icon), DEFAULT_CONTENT_ICON);
        assert!(p.value.content_for(&at("Below Deck", None, false, Category::Tv)).is_some(), "the good term still works");
        let dup = "[[rule]]\nid = \"r\"\nname = \"R\"\n[[content]]\nid = \"r\"\nname = \"R\"\n";
        assert!(RuleSet::parse_str(dup).is_err(), "ids are one space across rules and groups");
        let long = format!("[[content]]\nid = \"r\"\nname = \"R\"\nterms = [\"{}\"]\n", "x".repeat(201));
        assert!(RuleSet::parse_str(&long).is_err());
    }

    /// Failure: an entry of the Rules tab counted torrents another entry governs (a content type counted a torrent its
    /// group took, a rule counted one an earlier rule matched).
    #[test]
    fn each_entry_governs_its_own_torrents() {
        let mut rs = with_tracker_rule();
        rs.add_content(reality()).unwrap();
        let deck = at("Below.Deck.S01", Some("tl"), true, Category::Tv);
        let plain_tv = at("Other.Show.S01", None, false, Category::Tv);
        let t = |id: &str| rs.target(id).unwrap_or_else(|| panic!("{id}"));
        assert!(rs.governs(&t("reality"), &deck) && !rs.governs(&t("reality"), &plain_tv));
        assert!(!rs.governs(&t("type.tv"), &deck), "the group takes it from TV");
        assert!(rs.governs(&t("type.tv"), &plain_tv));
        assert!(rs.governs(&t("tl"), &deck), "seeding and folders are separate questions");
        assert!(rs.governs(&t("*"), &plain_tv) && !rs.governs(&t("*"), &deck));
        assert_eq!(rs.target("nope"), None);
        assert_eq!(rs.target("type.nope"), None);
    }

    /// Failure: asking the group of many torrents re-keyed every group's terms for each torrent (the Rules tab counts
    /// and previews on the UI thread). The index keys each term once and each name once, and agrees with
    /// `content_for`.
    #[test]
    fn the_index_keys_terms_once_and_agrees_with_content_for() {
        let mut rs = RuleSet::default();
        for g in 0..10 {
            let terms = (0..30).map(|t| format!("show {g} {t}")).collect();
            rs.add_content(ContentRule { id: format!("g{g}"), name: format!("G{g}"), terms, ..ContentRule::default() }).unwrap();
        }
        let names: Vec<String> = (0..500).map(|n| if n % 5 == 0 { format!("Unrelated.{n}") } else { format!("Show.{}.{}.S01E01", n % 12, n % 31) }).collect();
        let before = crate::name_match::keyed_count();
        let idx = rs.content_index();
        let groups: Vec<Option<&str>> = names.iter().map(|n| idx.group_for(&at(n, None, false, Category::Tv)).map(|c| c.id.as_str())).collect();
        let keyed = crate::name_match::keyed_count() - before;
        assert!(keyed <= 300 + 500, "{keyed} strings keyed for 300 terms and 500 names");
        for (n, g) in names.iter().zip(&groups) {
            assert_eq!(*g, rs.content_for(&at(n, None, false, Category::Tv)).map(|c| c.id.as_str()), "{n}");
        }
        assert!(groups.iter().any(Option::is_some) && groups.iter().any(Option::is_none));
    }

    /// Failure: two icons share an id, or the default icon is not in the list (a group could not be drawn).
    #[test]
    fn the_icon_list_has_unique_ids_and_the_default() {
        let ids: std::collections::HashSet<&str> = CONTENT_ICONS.iter().map(|(i, _)| *i).collect();
        assert_eq!(ids.len(), CONTENT_ICONS.len());
        assert!(ids.contains(DEFAULT_CONTENT_ICON));
        assert!((24..=40).contains(&CONTENT_ICONS.len()));
    }
}
