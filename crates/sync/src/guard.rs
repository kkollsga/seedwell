//! The mass-delete guard (SPEC §7G.2, *Mass deletes*): when more than [`SHARE_PERCENT`] of a folder's files are found
//! gone at once (at least [`MIN_FILES`]), this device holds those deletes for its user instead of recording them. Held,
//! they are no deletes anywhere: the index keeps the files' records as they were, nothing is announced, and the puller
//! leaves those paths alone (nothing comes back while the user decides). The user then picks one of three: *Delete
//! Everywhere* (the deletes are recorded and go to every device), *Restore Files* (they are fetched back from the other
//! devices), or *Stop Syncing* (the folder leaves this device; the others keep their files).
//!
//! **Which deletes count together.** The deletes not announced yet, and those this device recorded in the last
//! [`WINDOW_S`]: a scan no longer records what it finds gone, it collects it, and the folder decides over everything
//! collected since it last decided ([`crate::folder::FolderCore::settle_deletes`]), which the driver asks for once the
//! scans of one pass are done (and the watcher holds no removes back). A pass is what the watcher hands over at once:
//! it holds removes back until none came for 10 s, at most a minute, so a delete in Finder of many folders comes as one
//! pass however many scans it takes. A slow bulk delete that the watcher hands over a minute at a time is caught by the
//! window: its passes count together, against the folder's files when the window began. While deletes are held,
//! every delete found later joins them. A rename is no delete: a file this device's own scan recorded under a new name
//! in the same pass, with the same content, has its old name recorded at once.
//!
//! **Kept over a restart.** The state ([`GuardState`]: the hold, the window, an answer with the paths it covers) is in
//! the index; the held paths are found again by the next scan (the first one at start is a full scan): a held path is
//! one whose record says it is here and whose file is not. So a crash while waiting keeps waiting, and an answer a
//! restart cut off is carried out at the first decision after it, over the paths it was given for and no others.

/// A share of the folder's files above this, gone at once, is held for the user ("more than 60 %").
pub const SHARE_PERCENT: u64 = 60;
/// Fewer files than this gone never ask, whatever their share (deleting one of two files is no mass delete).
pub const MIN_FILES: u64 = 10;

/// Are `gone` of a folder's `of` files a mass delete?
pub fn is_mass(gone: u64, of: u64) -> bool {
    gone >= MIN_FILES && gone.saturating_mul(100) > of.saturating_mul(SHARE_PERCENT)
}

/// Deletes this device recorded within this long count together with the next ones: a slow bulk delete (an `rm -rf`
/// or a `git clean` that takes minutes, which the watcher hands over a minute at a time) is held once the whole of it
/// passes the share, measured against the folder as it was when the window began.
pub const WINDOW_S: u64 = 600;

/// Deletes held for the user: `files` of the folder's `of` files are gone here (as last counted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    /// Files deleted here and held.
    pub files: u64,
    /// The folder's files when the window began (those deleted included).
    pub of: u64,
}

/// The deletes this device recorded since `start_s` (Unix seconds), and the folder's files then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// When the first of them was recorded.
    pub start_s: u64,
    /// The folder's files then (those deleted included).
    pub of: u64,
    /// Files recorded deleted since.
    pub files: u64,
}

/// The user's answer, kept until it is carried out: what to do, and the paths held when it was given (it covers those
/// and nothing that goes later).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// *Delete Everywhere*; otherwise *Restore Files*.
    pub delete: bool,
    /// The paths it was given for.
    pub paths: Vec<String>,
}

/// The guard's state, kept in the folder's index ([`crate::index::Op::SetDeleteGuard`]); all `None` while it is off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuardState {
    /// Deletes held for the user.
    pub holding: Option<Hold>,
    /// The deletes recorded lately ([`WINDOW_S`]).
    pub window: Option<Window>,
    /// An answer a restart cut off before it was carried out.
    pub answer: Option<Answer>,
}

impl GuardState {
    /// Nothing held, counted or answered.
    pub fn is_off(&self) -> bool {
        self.holding.is_none() && self.window.is_none() && self.answer.is_none()
    }

    /// The stored form.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = vec![1u8];
        let u = |b: &mut Vec<u8>, v: u64| b.extend_from_slice(&v.to_le_bytes());
        match self.holding {
            Some(h) => {
                b.push(1);
                u(&mut b, h.files);
                u(&mut b, h.of);
            }
            None => b.push(0),
        }
        match self.window {
            Some(w) => {
                b.push(1);
                u(&mut b, w.start_s);
                u(&mut b, w.of);
                u(&mut b, w.files);
            }
            None => b.push(0),
        }
        match &self.answer {
            Some(a) => {
                b.push(if a.delete { 1 } else { 2 });
                u(&mut b, a.paths.len() as u64);
                for p in &a.paths {
                    u(&mut b, p.len() as u64);
                    b.extend_from_slice(p.as_bytes());
                }
            }
            None => b.push(0),
        }
        b
    }

    /// From the stored form (`None`: not one this build knows).
    pub fn from_bytes(b: &[u8]) -> Option<GuardState> {
        struct R<'a>(&'a [u8]);
        impl R<'_> {
            fn byte(&mut self) -> Option<u8> {
                let (x, rest) = self.0.split_first()?;
                self.0 = rest;
                Some(*x)
            }
            fn u64(&mut self) -> Option<u64> {
                let (x, rest) = self.0.split_at_checked(8)?;
                self.0 = rest;
                Some(u64::from_le_bytes(x.try_into().ok()?))
            }
            fn str(&mut self) -> Option<String> {
                let n = usize::try_from(self.u64()?).ok()?;
                let (x, rest) = self.0.split_at_checked(n)?;
                self.0 = rest;
                String::from_utf8(x.to_vec()).ok()
            }
        }
        let mut r = R(b);
        if r.byte()? != 1 {
            return None;
        }
        let holding = match r.byte()? {
            0 => None,
            1 => Some(Hold { files: r.u64()?, of: r.u64()? }),
            _ => return None,
        };
        let window = match r.byte()? {
            0 => None,
            1 => Some(Window { start_s: r.u64()?, of: r.u64()?, files: r.u64()? }),
            _ => return None,
        };
        let answer = match r.byte()? {
            0 => None,
            k @ (1 | 2) => {
                let n = r.u64()?;
                let mut paths = Vec::new();
                for _ in 0..n {
                    paths.push(r.str()?);
                }
                Some(Answer { delete: k == 1, paths })
            }
            _ => return None,
        };
        r.0.is_empty().then_some(GuardState { holding, window, answer })
    }
}

/// What a settle did ([`crate::folder::FolderCore::settle_deletes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Deletes recorded (they go to the other devices).
    pub recorded: u64,
    /// Paths let go of to be fetched again, or recorded deleted when no device has them (*Restore Files*).
    pub restored: u64,
    /// Of the user's choice carried out (deletes recorded, or files to fetch again): the files.
    pub files: u64,
    /// *Restore Files*: files no other device has, recorded deleted (they cannot come back from anywhere).
    pub only_here: u64,
    /// The hold now, if deletes are held: (files deleted here, of the folder's files).
    pub holding: Option<(u64, u64)>,
    /// The hold began with this settle (the user is told once).
    pub began: bool,
}

/// What an answer did ([`crate::folder::FolderCore::confirm_deletes`], [`crate::folder::FolderCore::restore_deleted`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    /// Nothing is held (answered already, or released by other devices' deletes).
    NotHeld,
    /// The folder is still being scanned after its start, and which paths are held is not known yet: nothing was
    /// done, ask again once the scan is over.
    Busy,
    /// Carried out: `files` recorded deleted, or fetched again; for *Restore Files*, `only_here` files no other
    /// device has were recorded deleted instead.
    Done {
        /// Files deleted everywhere, or to fetch again.
        files: u64,
        /// *Restore Files*: files only this device had, which cannot come back.
        only_here: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The failure: the threshold off by one either way ("more than 60 %" asking at exactly 60 %, or not at 61 %), or
    /// a small folder asking when one of its few files goes.
    #[test]
    fn threshold() {
        assert!(!is_mass(59, 100), "59 % is not more than 60 %");
        assert!(!is_mass(60, 100), "60 % is not more than 60 %");
        assert!(is_mass(61, 100), "61 % is");
        assert!(!is_mass(9, 9), "under 10 files never asks");
        assert!(!is_mass(1, 2));
        assert!(is_mass(10, 10));
        assert!(is_mass(u64::MAX / 50, u64::MAX / 60), "no overflow");
    }

    /// The failure: a stored state read back as another (a hold read as an answer would delete everywhere, an answer
    /// read with other paths would act on files it was not given for).
    #[test]
    fn stored_form() {
        let all = GuardState {
            holding: Some(Hold { files: 1234, of: 1800 }),
            window: Some(Window { start_s: 7, of: 9, files: 3 }),
            answer: Some(Answer { delete: false, paths: vec!["a/b".into(), "line\nbreak".into(), String::new()] }),
        };
        for g in [GuardState::default(), all.clone(), GuardState { answer: Some(Answer { delete: true, paths: vec![] }), ..Default::default() }] {
            assert_eq!(GuardState::from_bytes(&g.to_bytes()), Some(g));
        }
        assert_eq!(GuardState::from_bytes(&[]), None);
        assert_eq!(GuardState::from_bytes(&[1, 2]), None);
        let mut cut = all.to_bytes();
        cut.pop();
        assert_eq!(GuardState::from_bytes(&cut), None, "a short answer is no answer");
    }
}
