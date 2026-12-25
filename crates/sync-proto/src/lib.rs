//! seedwell-sync-proto: Seedwell Sync (protocol 2), everything two devices must agree on (SPEC §7G).
//!
//! * [`model`]: version vectors and the file model (Syncthing's rules).
//! * [`ids`]: device and folder identities and their checked text form.
//! * [`keys`]: the folder secret and public key, and what discovery derives from them.
//! * [`members`]: roles, signed membership statements, invitations and their links.
//! * [`reach`]: where the device that made a link can be reached, sealed inside the link.
//! * [`rendezvous`]: a device's sealed, signed address record in its user's rendezvous.
//! * [`chat`]: channel messages and the summaries devices compare.
//! * [`attach`]: the images a channel message names (the bytes are fetched by hash).
//! * [`direct`]: private messages, end-to-end encrypted to their recipient.
//! * [`device`]: a device's Ed25519 key.
//! * [`sign`]: signed file versions and the writer table.
//! * [`codec`] and [`msg`]: framing and the wire messages.
//! * [`base32`] and [`random`]: helpers.
//!
//! Sans-I/O: no sockets, no files, no clocks. See the README for the derivations and the wire format.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod attach;
pub mod base32;
pub mod blind;
pub mod chat;
pub mod codec;
pub mod device;
pub mod direct;
pub mod ids;
pub mod keys;
pub mod members;
pub mod model;
pub mod msg;
pub mod random;
pub mod reach;
pub mod rendezvous;
pub mod room_crypto;
pub mod sign;

pub use crate::device::DeviceKey;
pub use crate::ids::{DeviceId, FolderId, ShortId};
pub use crate::keys::{Access, FolderKey, FolderSecret, Proof};
pub use crate::members::{InviteLink, Membership, Role};
pub use crate::msg::Message;
pub use crate::random::Random;
