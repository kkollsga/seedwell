//! `sync.toml`: device-wide settings and the lists of folders and channels. Keys are never in it (see
//! [`crate::secrets`]).
//!
//! The file is written by the service (atomically: a temp file renamed over it) and read at start.
//! Keys this version does not know are dropped when it rewrites the file. `format` says which layout it has
//! ([`CONFIG_FORMAT`]; a file without it is format 1): a later version raises it only when an older one would
//! misread the file, and an older one then refuses it instead of dropping what it does not know.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Device-wide settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The name other devices see (empty = the computer's name, given by the app).
    pub device_name: String,
    /// The name this device's user goes by in chats, shown with the device name (empty = none).
    pub user_name: String,
    /// TCP port for sync (0 = pick one at first start and keep it).
    pub port: u16,
    /// Find devices on the local network.
    pub lan_discovery: bool,
    /// Find devices over the Internet (Mainline DHT, daily rotating topics).
    pub dht_discovery: bool,
    /// Relay between this user's own devices when they cannot reach each other.
    pub relay_own_devices: bool,
    /// Also relay between other members of shared folders.
    pub relay_everyone: bool,
    /// Internet upload limit, KiB/s (0 = none). The LAN is never limited.
    pub up_kib: u32,
    /// Internet download limit, KiB/s (0 = none).
    pub down_kib: u32,
    /// Where joined folders go by default (empty = `~/Seedwell`, given by the app).
    pub default_location: String,
    /// The user's rendezvous (SPEC §7G.3): this device publishes its sealed address record there and looks devices up
    /// in it (`https://…`; empty: off). Set up in the app (Settings › Folder Sync), not through the agent interface.
    pub rendezvous: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: String::new(),
            user_name: String::new(),
            port: 0,
            lan_discovery: true,
            dht_discovery: true,
            relay_own_devices: true,
            relay_everyone: false,
            up_kib: 0,
            down_kib: 0,
            default_location: String::new(),
            rendezvous: String::new(),
        }
    }
}

/// One folder on this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderEntry {
    /// The folder id, as text.
    pub id: String,
    /// The folder's public key, hex (empty in folders made by the test builds before roles: refused).
    #[serde(default)]
    pub folder_pk: String,
    /// Where it is.
    pub path: PathBuf,
    /// Paused by the user.
    #[serde(default)]
    pub paused: bool,
    /// Keep replaced and deleted versions in `.seedwell/Archive`.
    #[serde(default = "yes")]
    pub archive: bool,
    /// Archive retention in days (0 = keep none).
    #[serde(default = "thirty")]
    pub archive_days: u32,
    /// Only sync over the local network.
    #[serde(default)]
    pub lan_only: bool,
    /// Local-only ignore patterns (in addition to the synced `.seedwellignore`).
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Addresses typed in by the user for devices of this folder (`host:port`).
    #[serde(default)]
    pub addresses: Vec<String>,
    /// The channel that goes with it (its id; empty: none): a setting of this device, which a link for both
    /// sets on the devices that join with it.
    #[serde(default)]
    pub channel: String,
    /// The devices met in it.
    #[serde(default, rename = "device")]
    pub devices: Vec<SpaceDevice>,
    /// On demand (SPEC §7G.11): every file is known, but only the ones asked for, kept here or changed here have
    /// their content, in this device's cache (`<sync state>/<id>.cache`); `path` is then where the host (File
    /// Provider, Cloud Files) shows the folder, not where its files are.
    #[serde(default)]
    pub on_demand: bool,
    /// Files on demand for the devices that do not hold the files (SPEC §7G.11, *Modes*): this device keeps every file
    /// where it is (a full folder at `path`, nothing moved or changed), and the user's other devices that join it get
    /// placeholders (the *On all my devices* statement says so). Only on a full folder: `on_demand` is this device's
    /// own choice to free its local copies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_demand_others: bool,
    /// On demand: the paths kept on this device (`""` = all of it).
    #[serde(default)]
    pub pins: Vec<String>,
    /// Switched between full and on demand: when the folder next opens, the core takes the new mode (to full: the
    /// files still online only are asked for; to on demand: what is here is announced as an on-demand device's), then
    /// this is cleared (so a crash in between loses nothing: it happens at the next start).
    #[serde(default)]
    pub mode_switched: bool,
    /// Joined in full although it is on demand on the device that put it on all the user's devices, because this device
    /// keeps no folders on demand ([`crate::Options::on_demand`]): its page says so.
    #[serde(default)]
    pub full_here: bool,
    /// On demand, its content kept *in place* (SPEC §7G.11): the host's placeholders at `path` hold what is here (Cloud
    /// Files hydrates into them), and the cache only stages it ([`crate::placed`]). Set by the host for the folders it
    /// keeps that way; the Mac's File Provider keeps none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_place: bool,
    /// What 0.1.19's *Read only* (a devices-group flag that lowered roles) left in this entry, on an owner that carried
    /// it out: read once, by the migration that gives those roles back ([`crate::devices`]), then gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices_read_only: Option<LegacyReadOnly>,
    /// That migration ran for this folder (it never runs again: a Read only the user chooses later stays).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_migrated: bool,
    /// Until that migration ran: the highest owner serial this folder's membership held when this version first opened
    /// it, before it met another device of this version (a device of 0.1.19 meets none: protocol 4). A sibling whose
    /// latest owner decision is above it was decided since (another owner's migration, or the user's choice after it):
    /// the migration leaves it as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_migrate_upto: Option<u64>,
}

/// What 0.1.19 noted of its *Read only* on an owner that carried it out (the fields the migration needs; the others it
/// wrote are left unread).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyReadOnly {
    /// It was on.
    pub on: bool,
    /// When it came on (the clock of the device that turned it on): a sibling Read only by a decision dated after it
    /// was lowered by it.
    pub at_s: u64,
}

fn yes() -> bool {
    true
}

fn thirty() -> u32 {
    30
}

impl FolderEntry {
    /// A new entry with the defaults.
    pub fn new(id: String, path: PathBuf) -> Self {
        FolderEntry {
            id,
            folder_pk: String::new(),
            path,
            paused: false,
            archive: true,
            archive_days: 30,
            lan_only: false,
            ignore: Vec::new(),
            addresses: Vec::new(),
            channel: String::new(),
            devices: Vec::new(),
            on_demand: false,
            on_demand_others: false,
            pins: Vec::new(),
            mode_switched: false,
            full_here: false,
            in_place: false,
            devices_read_only: None,
            read_only_migrated: false,
            read_only_migrate_upto: None,
        }
    }
}

/// Private messages on this device (`[direct]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectEntry {
    /// What agents on this Mac may do with private messages: `off` (the default), `read` or `post`.
    pub agents: String,
    /// The sequence number of this device's last private message.
    pub seq: u64,
    /// 0.1.8 and earlier: the last message read with each device, `<device key hex>:<time>:<seq>:<message id>`
    /// (read once, moved into the conversations).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<String>,
    /// Opt-in offline encrypted DM relay through shared channels' blind storage (`false`: direct sessions only).
    #[serde(default)]
    pub offline_dm: bool,
}

/// One private conversation on this device (`[[conversation]]`): the other device, as this one knows it. Deleting
/// the conversation deletes this entry, its messages file and its key, and with them all this device knows of
/// the other one through it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConversationEntry {
    /// The other device's id, as text.
    pub device: String,
    /// Its public key, hex.
    pub device_pk: String,
    /// Its name, from its last Hello.
    pub name: String,
    /// Its user's name, from its last DirectJoin.
    pub user: String,
    /// Where it was last reached or said it can be reached (`ip:port`), newest first, at most 8.
    pub addresses: Vec<String>,
    /// The last message of it read here: `<time>:<seq>:<message id>`.
    pub read: String,
}

/// One channel on this device (`[[channel]]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelEntry {
    /// The channel id, as text.
    pub id: String,
    /// The channel's public key, hex.
    pub channel_pk: String,
    /// Its name on this device.
    pub name: String,
    /// No notifications for it (an @mention still notifies: the app's rule).
    pub muted: bool,
    /// The command run for each message from another device while agents may read it (empty: none).
    pub wake: String,
    /// The last message read here: its time and id (hex).
    pub read_at: u64,
    /// See `read_at`: the message's sequence number.
    pub read_seq: u64,
    /// See `read_at`.
    pub read_id: String,
    /// The last message read in each topic: `<topic id>:<time>:<seq>:<message id>`.
    pub topic_read: Vec<String>,
    /// The last message each agent of this Mac was given: `<time>:<seq>:<message id>:<agent>\u{1f}<place>`.
    pub agent_read: Vec<String>,
    /// The sequence number of this device's last message in it.
    pub seq: u64,
    /// Addresses typed in by the user for devices of this channel (`host:port`).
    pub addresses: Vec<String>,
    /// The devices met in it.
    #[serde(rename = "device")]
    pub devices: Vec<SpaceDevice>,
    /// The sidebar group it is listed under on this device (a [`ChatGroupEntry::id`]; empty: none). This device's
    /// own, like `muted`: never signed into the channel or sent to another device.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// When `Some`, this channel is a hidden single-use quick-send file transfer tunnel (never shown in Chats).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_send: Option<QuickSendEntry>,
}

/// Persisted metadata for a hidden single-use quick-send channel (never shown in Chats).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickSendEntry {
    /// `"sending"` or `"receiving"`.
    pub direction: String,
    /// Sanitized file name.
    pub file_name: String,
    /// Exact byte size.
    pub size: u64,
    /// Source file path (sending) or chosen destination folder (receiving).
    pub path: PathBuf,
    /// Temporary copy path staged inside Seedwell's state folder (sending with `--copy` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_copy: Option<PathBuf>,
    /// Creation time (Unix seconds).
    pub created_s: u64,
    /// Expiry time (Unix seconds; `0` = no expiry).
    pub expires_s: u64,
    /// Remote peer name, if known (e.g. from LinkReach).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub peer_name: String,
}

/// A group of channels in this device's sidebar (`[[chat_group]]`, in the user's order): a name and an icon the
/// channels with its id in [`ChannelEntry::group`] are listed under. This device's own; deleting it only returns its
/// channels to the plain list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatGroupEntry {
    /// Its id (hex, made here).
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its icon's name ([`crate::chat_groups::GROUP_ICONS`]; one this version does not know is drawn as the default).
    pub icon: String,
}

/// This device's group of the user's own devices (`[my_devices]`, 0.1.13): the group, the devices met in it, and what
/// this device does not take of what they put on all of them. Its key (the user key) is a secret, kept with the other
/// secrets; leaving the group deletes this table, the group's membership file and those secrets, nothing else. (Not
/// the key `device`: that is 0.1.8's read-only device list, [`SyncConfig::devices`].)
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MyDevicesEntry {
    /// The group id, as text.
    pub id: String,
    /// The group's public key (the user key's), hex.
    pub group_pk: String,
    /// The devices met in it.
    #[serde(rename = "device")]
    pub devices: Vec<SpaceDevice>,
    /// Folders and channels (ids, as text) the user took off this device although they are on all the others: not
    /// joined again by themselves.
    pub skip: Vec<String>,
    /// How a folder that follows is joined here: `full` (written for 0.1.13; since 0.1.14 a folder joins on demand when
    /// it is on demand on the device that put it on all devices, [`seedwell_sync_proto::members::FOLLOW_ON_DEMAND`]).
    pub mode: String,
    /// The groups this one moved on from (its key changed after a removal), oldest first, at most
    /// [`MAX_PREVIOUS_GROUPS`]: their memberships stay (without their keys) to tell a device that was away where the
    /// group went.
    pub previous: Vec<PreviousGroup>,
    /// Devices (keys, hex) removed in an earlier group that this device still takes out of the current one once it
    /// holds its key (two removals at once settled on the other's group).
    pub pending_remove: Vec<String>,
    /// Folders (ids, as text) whose owner removed them on all devices, and that went from here for it (or were not
    /// here): not removed again when the user joins one anew. An id goes from the list when its folder is on all
    /// devices again.
    pub removed: Vec<String>,
}

/// A group the devices group moved on from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviousGroup {
    /// Its id, as text.
    pub id: String,
    /// Its public key, hex.
    pub group_pk: String,
}

/// The earlier groups a devices group keeps.
pub const MAX_PREVIOUS_GROUPS: usize = 8;

/// A device met in a folder or channel, so it can be dialed again and named while offline. It is kept in that
/// folder's or channel's entry only: removing the folder or leaving the channel forgets it there, and nothing about
/// a device outlives every folder and channel it was met in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpaceDevice {
    /// Its id, as text.
    pub id: String,
    /// Its name, from its last Hello (its signed profile in the membership comes first).
    pub name: String,
    /// Where it was last reached or said it can be reached (`ip:port`), newest first, at most 8.
    pub addresses: Vec<String>,
    /// When a session with it last began or ended, Unix seconds (0: never; 0.1.13).
    pub last_seen: u64,
    /// The rendezvous it publishes its address record to, from its signed address record (empty: none; 0.1.13).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rendezvous: String,
}

/// A device as 0.1.8 and earlier kept it, in one list for every folder and channel: read once, moved into the
/// entries of its folders and channels ([`SpaceDevice`]), and not written again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceEntry {
    /// Its id, as text.
    pub id: String,
    /// Its name, from its last Hello.
    #[serde(default)]
    pub name: String,
    /// The folders and channels it is a member of (ids, as text).
    #[serde(default)]
    pub folders: Vec<String>,
    /// Where it was last reached or said it can be reached (`ip:port`), newest first, at most 8.
    #[serde(default)]
    pub addresses: Vec<String>,
}

/// The layout of `sync.toml` this version writes and reads.
pub const CONFIG_FORMAT: u32 = 1;

/// The whole file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// The file's layout ([`CONFIG_FORMAT`]).
    pub format: u32,
    /// Device-wide settings.
    pub settings: Settings,
    /// Private messages: this Mac's settings.
    pub direct: DirectEntry,
    /// The folders.
    #[serde(rename = "folder")]
    pub folders: Vec<FolderEntry>,
    /// The channels.
    #[serde(rename = "channel")]
    pub channels: Vec<ChannelEntry>,
    /// The sidebar's groups of channels, in the user's order (none in a file written before them).
    #[serde(rename = "chat_group", skip_serializing_if = "Vec::is_empty")]
    pub chat_groups: Vec<ChatGroupEntry>,
    /// The private conversations.
    #[serde(rename = "conversation")]
    pub conversations: Vec<ConversationEntry>,
    /// The user's own devices (0.1.13), once this device is in such a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_devices: Option<MyDevicesEntry>,
    /// Private sub-chats this device explicitly left (`sub_channel_id -> highest owner grant serial for this device`
    /// when leaving). Old blind-stored invitations with no newer grant are ignored; re-adding the device with a higher
    /// owner grant serial supersedes the leave marker.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub left_subchats: std::collections::BTreeMap<String, u64>,
    /// The device list of 0.1.8 and earlier (read only; see [`DeviceEntry`]).
    #[serde(rename = "device", skip_serializing)]
    pub devices: Vec<DeviceEntry>,
    /// Read from an older layout (the device list was moved into the entries, or the private messages into
    /// conversations): write the file again in this one.
    #[serde(skip)]
    pub upgraded: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        SyncConfig {
            format: CONFIG_FORMAT,
            settings: Settings::default(),
            direct: DirectEntry::default(),
            folders: Vec::new(),
            channels: Vec::new(),
            chat_groups: Vec::new(),
            conversations: Vec::new(),
            my_devices: None,
            left_subchats: std::collections::BTreeMap::new(),
            devices: Vec::new(),
            upgraded: false,
        }
    }
}

impl SyncConfig {
    /// Reads `path`; a missing file is the default configuration. A file of a later format is refused.
    pub fn load(path: &Path) -> io::Result<Self> {
        let bad = |why: String| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {why}", path.display()));
        let mut c: SyncConfig = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| bad(e.to_string()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        if c.format > CONFIG_FORMAT {
            return Err(bad(format!("written by a newer Seedwell (format {}): update Seedwell", c.format)));
        }
        // 0.1.8 and earlier: one device list for everything. Each device goes to the folders and channels it was
        // met in; one met in none of them is forgotten.
        for d in std::mem::take(&mut c.devices) {
            c.upgraded = true;
            for f in &d.folders {
                if let Some(list) = c.devices_of_mut(f)
                    && !list.iter().any(|x| x.id == d.id)
                {
                    list.push(SpaceDevice { id: d.id.clone(), name: d.name.clone(), addresses: d.addresses.clone(), last_seen: 0, rendezvous: String::new() });
                }
            }
        }
        Ok(c)
    }

    /// Writes `path` atomically, in this version's format.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        Self::write_text(path, &self.text()?)
    }

    /// The file's text, in this version's format ([`Self::write_text`] writes it).
    pub fn text(&self) -> io::Result<String> {
        let text = toml::to_string(&SyncConfig { format: CONFIG_FORMAT, ..self.clone() }).map_err(io::Error::other)?;
        Ok(format!("# Seedwell folder sync. Secrets are kept elsewhere (the Keychain or a 0600 file), not here.\n{text}"))
    }

    /// Writes a configuration's [`Self::text`] to `path` atomically.
    pub fn write_text(path: &Path, text: &str) -> io::Result<()> {
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        crate::shared::slow_disk();
        std::fs::rename(&tmp, path)
    }

    /// The entry of a folder.
    pub fn folder(&self, id: &str) -> Option<&FolderEntry> {
        self.folders.iter().find(|f| f.id == id)
    }

    /// The entry of a folder, to change.
    pub fn folder_mut(&mut self, id: &str) -> Option<&mut FolderEntry> {
        self.folders.iter_mut().find(|f| f.id == id)
    }

    /// The entry of a channel, to change.
    pub fn channel_mut(&mut self, id: &str) -> Option<&mut ChannelEntry> {
        self.channels.iter_mut().find(|c| c.id == id)
    }

    /// The devices met in a folder or channel (`id`), to change.
    pub fn devices_of_mut(&mut self, id: &str) -> Option<&mut Vec<SpaceDevice>> {
        if let Some(f) = self.folders.iter_mut().find(|f| f.id == id) {
            return Some(&mut f.devices);
        }
        if let Some(c) = self.channels.iter_mut().find(|c| c.id == id) {
            return Some(&mut c.devices);
        }
        self.my_devices.as_mut().filter(|g| g.id == id).map(|g| &mut g.devices)
    }

    /// Every folder's and channel's devices (and the devices group's).
    pub fn all_devices(&self) -> impl Iterator<Item = &SpaceDevice> {
        self.folders.iter().flat_map(|f| &f.devices).chain(self.channels.iter().flat_map(|c| &c.devices)).chain(self.my_devices.iter().flat_map(|g| &g.devices))
    }

    /// Every folder's and channel's devices (and the devices group's), to change.
    pub fn all_devices_mut(&mut self) -> impl Iterator<Item = &mut SpaceDevice> {
        self.folders
            .iter_mut()
            .flat_map(|f| &mut f.devices)
            .chain(self.channels.iter_mut().flat_map(|c| &mut c.devices))
            .chain(self.my_devices.iter_mut().flat_map(|g| &mut g.devices))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sync.toml");
        assert_eq!(SyncConfig::load(&p).unwrap(), SyncConfig::default());
        let mut c = SyncConfig::default();
        c.settings.port = 22100;
        c.folders.push(FolderEntry::new("ABC".into(), "/tmp/x".into()));
        c.save(&p).unwrap();
        assert_eq!(SyncConfig::load(&p).unwrap(), c);
        std::fs::write(&p, "[[folder]]\nid = \"X\"\npath = \"/y\"\n").unwrap();
        let c = SyncConfig::load(&p).unwrap();
        assert!(c.folders[0].archive && c.settings.lan_discovery, "defaults fill in");
        assert_eq!(c.format, CONFIG_FORMAT, "a file without a format is format 1");
        assert!(std::fs::read_to_string(&p).is_ok_and(|t| !t.contains("format")));
        c.save(&p).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("format = 1\n"));
        std::fs::write(&p, "format = 2\n[settings]\nport = 1\n").unwrap();
        let e = SyncConfig::load(&p).unwrap_err().to_string();
        assert!(e.contains("newer Seedwell"), "{e}");
    }

    #[test]
    fn devices_live_in_their_folders_and_channels_and_the_old_list_is_moved_there() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sync.toml");
        // As 0.1.8 wrote it: one list; Bo met in folder F and channel C, Cy in a folder that is gone.
        std::fs::write(
            &p,
            "[[folder]]\nid = \"F\"\npath = \"/f\"\n[[channel]]\nid = \"C\"\nname = \"Team\"\n\
             [[device]]\nid = \"BO\"\nname = \"Bo\"\nfolders = [\"F\", \"C\"]\naddresses = [\"10.0.0.2:22000\"]\n\
             [[device]]\nid = \"CY\"\nname = \"Cy\"\nfolders = [\"GONE\"]\naddresses = [\"10.0.0.3:22000\"]\n",
        )
        .unwrap();
        let mut c = SyncConfig::load(&p).unwrap();
        assert!(c.upgraded && c.devices.is_empty());
        let bo = SpaceDevice { id: "BO".into(), name: "Bo".into(), addresses: vec!["10.0.0.2:22000".into()], last_seen: 0, rendezvous: String::new() };
        assert_eq!((c.folders[0].devices.as_slice(), c.channels[0].devices.as_slice()), (std::slice::from_ref(&bo), std::slice::from_ref(&bo)));
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("CY") && !text.contains("folders ="), "nothing outside a folder or channel:\n{text}");
        let back = SyncConfig::load(&p).unwrap();
        assert!(!back.upgraded);
        assert_eq!(back.folders, c.folders);
        assert_eq!(back.channels, c.channels);
        // Removing the folder forgets Bo there; the channel keeps its own record.
        c.folders.clear();
        assert_eq!(c.all_devices().count(), 1);
    }

    /// Catches the sidebar's groups being lost by a save and load (or written into a file without any), and a file
    /// written before them failing to load or gaining a group.
    #[test]
    fn chat_groups_survive_a_save_and_a_file_without_them_loads_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sync.toml");
        // As 0.1.20 wrote it: channels, no groups.
        std::fs::write(&p, "[[channel]]\nid = \"C\"\nname = \"Team\"\nmuted = true\n").unwrap();
        let old = SyncConfig::load(&p).unwrap();
        assert!(old.chat_groups.is_empty() && old.channels[0].group.is_empty() && old.channels[0].muted);
        old.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("chat_group") && !text.contains("group ="), "nothing written for no groups:\n{text}");
        assert_eq!(SyncConfig::load(&p).unwrap(), old);

        let mut c = old;
        c.chat_groups = vec![
            ChatGroupEntry { id: "a1".into(), name: "Agents".into(), icon: "sparkles".into() },
            ChatGroupEntry { id: "b2".into(), name: "Home".into(), icon: "house".into() },
        ];
        c.channels[0].group = "a1".into();
        c.save(&p).unwrap();
        let back = SyncConfig::load(&p).unwrap();
        assert_eq!(back, c, "the groups, their order and the channel's group");
        assert_eq!(back.chat_groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Agents", "Home"]);
    }

    #[test]
    fn the_devices_group_has_its_own_table_and_an_older_reader_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sync.toml");
        let mut c = SyncConfig::default();
        c.save(&p).unwrap();
        assert!(!std::fs::read_to_string(&p).unwrap().contains("my_devices"), "none: no table");
        let bo = SpaceDevice { id: "BO".into(), name: "Bo's PC".into(), addresses: vec!["10.0.0.2:22000".into()], last_seen: 5, ..SpaceDevice::default() };
        c.my_devices = Some(MyDevicesEntry { id: "G".into(), group_pk: "ab".repeat(32), devices: vec![bo.clone()], skip: vec!["F".into()], mode: "full".into(), ..MyDevicesEntry::default() });
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("[my_devices]") && text.contains("[[my_devices.device]]"), "{text}");
        let back = SyncConfig::load(&p).unwrap();
        assert_eq!(back.my_devices, c.my_devices);
        assert!(back.devices.is_empty(), "never the read-only list of 0.1.8");
        assert_eq!(back.all_devices().count(), 1);
        // A reader without the table (0.1.12) drops it when it writes the file: that device forgets the group.
        #[derive(Serialize, Deserialize)]
        struct Older {
            #[serde(default)]
            format: u32,
        }
        let older: Older = toml::from_str(&text).unwrap();
        assert_eq!(older.format, CONFIG_FORMAT);
    }
}
