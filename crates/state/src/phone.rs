//! What the Sonora phone app is told to reach this computer: a code only the phone keeps, and
//! the address this computer has on the local network.
//!
//! The code is shown once, when it is made, and is not kept: the data folder holds its
//! verifier, which tells a phone that has the code from one that has not and from which the
//! code cannot be read back short of trying every code. Whoever reads the folder can so not
//! pair a phone of their own with what they find there.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// The port phones are answered on.
pub const PORT: u16 = 47855;
/// Letters and digits that are not mistaken for one another when read off a screen.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const LENGTH: usize = 8;
/// The file an earlier version kept the code itself in.
const CODE_FILE: &str = "link.code";
const VERIFIER_FILE: &str = "link.verifier";
/// How many bytes a verifier is.
const VERIFIER: usize = 256;

/// Makes a code's verifier. The link, which does the proving, gives it at start.
pub type Derive = fn(&str) -> Option<Vec<u8>>;

static DERIVE: OnceLock<Derive> = OnceLock::new();
/// The verifier once it has been read, so a page that asks does not read the file each frame.
static KEPT: Mutex<Option<Vec<u8>>> = Mutex::new(None);
/// The code made in this run of Sonora, for the page that shows it. It is nowhere else.
static FRESH: Mutex<Option<String>> = Mutex::new(None);
/// How many codes have been made in this run: a phone that proved an earlier one is let go.
static MADE: AtomicU64 = AtomicU64::new(0);

fn folder() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sonora")
}

fn locked<T>(kept: &'static Mutex<T>) -> MutexGuard<'static, T> {
    kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Says how a code's verifier is made. Called once, before a code is asked for.
pub fn derive_with(derive: Derive) {
    let _ = DERIVE.set(derive);
}

/// The verifier in `folder`, or `None` when there is none or the file holds something else.
fn read(folder: &Path) -> Option<Vec<u8>> {
    let text = std::fs::read_to_string(folder.join(VERIFIER_FILE)).ok()?;
    let verifier = STANDARD.decode(text.trim()).ok()?;
    (verifier.len() == VERIFIER).then_some(verifier)
}

/// Keeps `verifier` in `folder`. The file is whole or not there: it is written beside its
/// place and moved into it.
fn write(folder: &Path, verifier: &[u8]) -> Option<()> {
    std::fs::create_dir_all(folder).ok()?;
    let part = folder.join(format!("{VERIFIER_FILE}.part"));
    std::fs::write(&part, STANDARD.encode(verifier)).ok()?;
    if std::fs::rename(&part, folder.join(VERIFIER_FILE)).is_err() {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    Some(())
}

/// The verifier kept in `folder`. A code an earlier version left there in clear is turned into
/// its verifier and the code file removed, so the phones paired with it stay paired. The code
/// file goes only after the verifier is kept; one that could not be removed then is removed
/// the next time.
fn load(folder: &Path, derive: Option<Derive>) -> Option<Vec<u8>> {
    let code = folder.join(CODE_FILE);
    if let Some(verifier) = read(folder) {
        let _ = std::fs::remove_file(code);
        return Some(verifier);
    }
    let left = std::fs::read_to_string(&code).ok()?;
    let left = left.trim();
    if left.len() != LENGTH || !left.bytes().all(|letter| ALPHABET.contains(&letter)) {
        return None;
    }
    let verifier = derive?(left).filter(|verifier| verifier.len() == VERIFIER)?;
    write(folder, &verifier)?;
    if let Err(error) = std::fs::remove_file(&code) {
        log::warn!("link: the old code file could not be removed: {error}");
    }
    Some(verifier)
}

/// Makes a code and keeps its verifier in `folder`, in place of any there was.
fn make(folder: &Path, derive: Option<Derive>) -> Option<(String, Vec<u8>)> {
    let mut random = [0u8; LENGTH];
    getrandom::fill(&mut random).ok()?;
    let code: String = random
        .iter()
        .map(|byte| ALPHABET[usize::from(byte & 31)] as char)
        .collect();
    let verifier = derive?(&code).filter(|verifier| verifier.len() == VERIFIER)?;
    write(folder, &verifier)?;
    let _ = std::fs::remove_file(folder.join(CODE_FILE));
    Some((code, verifier))
}

/// What is kept of the code phones pair with, or `None` while none has been made.
pub fn verifier() -> Option<Vec<u8>> {
    let mut kept = locked(&KEPT);
    if kept.is_none() {
        *kept = load(&folder(), DERIVE.get().copied());
    }
    kept.clone()
}

/// Whether a code has been made, so phones are answered.
pub fn paired() -> bool {
    verifier().is_some()
}

/// The code, while this run of Sonora is the one that made it: it is shown until Sonora closes
/// and cannot be shown again after.
pub fn code() -> Option<String> {
    locked(&FRESH).clone()
}

/// Which code phones are held to, counted from the start of this run.
pub fn made() -> u64 {
    MADE.load(Ordering::SeqCst)
}

/// The code made in this run, or one made now when none has ever been made. `None` when a code
/// was made in an earlier run, as it is not kept, and when one cannot be kept.
pub fn code_or_new() -> Option<String> {
    if paired() {
        return code();
    }
    renew()
}

/// Makes a new code in place of the one there was. Phones paired with the old one are no
/// longer answered until they are given the new one.
pub fn renew() -> Option<String> {
    let (code, verifier) = make(&folder(), DERIVE.get().copied())?;
    *locked(&KEPT) = Some(verifier);
    *locked(&FRESH) = Some(code.clone());
    MADE.fetch_add(1, Ordering::SeqCst);
    Some(code)
}

/// The address this computer has on the network it reaches others through. Nothing is sent.
pub fn address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    socket.local_addr().ok().map(|address| address.ip())
}

/// What waiting phones have been told of so far, as counts that only grow, so a phone that
/// waits notes where they stood and sees each change after that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct News {
    /// How many times this computer has asked the phone to go on with what plays here.
    pub pushes: u64,
    /// How many times the liked songs of the provider signed in here have changed.
    pub favorites: u64,
    /// How many times one phone alone was given something, see [`Listed`]: every waiting
    /// phone looks whether it was the one.
    pub nudges: u64,
}

static NEWS: Mutex<News> = Mutex::new(News {
    pushes: 0,
    favorites: 0,
    nudges: 0,
});
static ARRIVED: Condvar = Condvar::new();
/// The phones that wait for such a push right now: the app is open in front on them.
static WAITING: AtomicUsize = AtomicUsize::new(0);

/// A phone that waits for pushes, counted for as long as this lives.
pub struct Waiting(());

impl Waiting {
    pub fn begin() -> Self {
        WAITING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::SeqCst);
    }
}

fn news() -> MutexGuard<'static, News> {
    locked(&NEWS)
}

/// Asks every waiting phone to go on with what plays here. `false` when no phone waits.
pub fn push() -> bool {
    if WAITING.load(Ordering::SeqCst) == 0 {
        return false;
    }
    news().pushes += 1;
    ARRIVED.notify_all();
    true
}

/// Tells the waiting phones that asked for it that the liked songs here changed, so they read
/// them again.
pub fn favorites_changed() {
    news().favorites += 1;
    ARRIVED.notify_all();
}

/// A phone that says who it is as it waits: the id it made for itself and its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub id: String,
    pub name: String,
}

/// How many hands wait for one phone at most.
const HANDS: usize = 4;

struct Entry {
    /// The name as the phone sent it, in base64, which is how the other phones are told it.
    letters: String,
    /// How many connections wait under this id: the app reconnects before the old one is gone.
    waits: usize,
    /// What other phones handed it and it has not been sent yet.
    handed: Vec<String>,
    /// Whether this computer asked this phone alone to go on with what plays here.
    pushed: bool,
}

static NAMED: Mutex<BTreeMap<String, Entry>> = Mutex::new(BTreeMap::new());

fn nudge() {
    news().nudges += 1;
    ARRIVED.notify_all();
}

/// A phone listed among those that wait under a name, for as long as this lives.
pub struct Listed(String);

impl Listed {
    pub fn begin(id: &str, letters: &str) -> Self {
        let mut all = locked(&NAMED);
        let phone = all.entry(id.to_owned()).or_insert_with(|| Entry {
            letters: String::new(),
            waits: 0,
            handed: Vec::new(),
            pushed: false,
        });
        letters.clone_into(&mut phone.letters);
        phone.waits += 1;
        Self(id.to_owned())
    }

    /// What was handed to this phone since it was last asked.
    pub fn handed(&self) -> Vec<String> {
        locked(&NAMED)
            .get_mut(&self.0)
            .map(|phone| std::mem::take(&mut phone.handed))
            .unwrap_or_default()
    }

    /// Whether this phone alone was asked to go on with what plays here since it was last
    /// asked.
    pub fn pushed(&self) -> bool {
        locked(&NAMED)
            .get_mut(&self.0)
            .is_some_and(|phone| std::mem::take(&mut phone.pushed))
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        let mut all = locked(&NAMED);
        if let Some(phone) = all.get_mut(&self.0) {
            phone.waits = phone.waits.saturating_sub(1);
            if phone.waits == 0 {
                all.remove(&self.0);
            }
        }
    }
}

/// The phones that wait under a name, each as its id and its name in base64, as the phones
/// are told of one another.
pub fn listed() -> Vec<(String, String)> {
    locked(&NAMED)
        .iter()
        .map(|(id, phone)| (id.clone(), phone.letters.clone()))
        .collect()
}

/// The phones that wait under a name, to show them here. A name that cannot be read is shown
/// as the id.
pub fn named() -> Vec<Named> {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    listed()
        .into_iter()
        .map(|(id, letters)| {
            let name = URL_SAFE_NO_PAD
                .decode(letters.trim_end_matches('='))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
                .unwrap_or_else(|| id.clone());
            Named { id, name }
        })
        .collect()
}

/// Whether a phone waits that did not say who it is: an app from before phones did.
pub fn unnamed() -> bool {
    let named: usize = locked(&NAMED).values().map(|phone| phone.waits).sum();
    WAITING.load(Ordering::SeqCst) > named
}

/// Hands the phone `id` what another phone gave for it. `false` when it does not wait.
pub fn hand(id: &str, hand: &str) -> bool {
    let taken = match locked(&NAMED).get_mut(id) {
        Some(phone) if phone.handed.len() < HANDS => {
            phone.handed.push(hand.to_owned());
            true
        }
        _ => false,
    };
    if taken {
        nudge();
    }
    taken
}

/// Asks the phone `id` alone to go on with what plays here. `false` when it does not wait.
pub fn push_to(id: &str) -> bool {
    let waits = match locked(&NAMED).get_mut(id) {
        Some(phone) => {
            phone.pushed = true;
            true
        }
        None => false,
    };
    if waits {
        nudge();
    }
    waits
}

/// The news so far, for a phone to wait past.
pub fn heard() -> News {
    *news()
}

/// Waits for news after `seen`, for `patience` at most, and gives the news then. A phone that
/// did not ask for favorites is only woken by a push.
pub fn wait_past(seen: News, favorites: bool, patience: Duration) -> News {
    let (now, _) = ARRIVED
        .wait_timeout_while(news(), patience, |now| {
            now.pushes <= seen.pushes
                && now.nudges <= seen.nudges
                && (!favorites || now.favorites <= seen.favorites)
        })
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *now
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for the link's verifier: as long as one, and the code's own.
    fn derive(code: &str) -> Option<Vec<u8>> {
        let mut verifier = vec![0x5au8; VERIFIER];
        for (at, letter) in code.bytes().enumerate() {
            verifier[at * 7] ^= letter.rotate_left(3) ^ 0xa5;
        }
        Some(verifier)
    }

    fn holds(folder: &Path, text: &str) -> bool {
        std::fs::read_dir(folder).unwrap().any(|entry| {
            let body = std::fs::read(entry.unwrap().path()).unwrap();
            body.windows(text.len())
                .any(|window| window == text.as_bytes())
        })
    }

    #[test]
    fn a_code_that_is_made_is_not_kept() {
        let folder = tempfile::tempdir().unwrap();
        let (code, verifier) = make(folder.path(), Some(derive)).unwrap();
        assert_eq!(code.len(), LENGTH);
        assert!(code.bytes().all(|letter| ALPHABET.contains(&letter)));
        assert_eq!(verifier, derive(&code).unwrap());
        assert_eq!(load(folder.path(), Some(derive)), Some(verifier.clone()));
        // read again without the link having said how verifiers are made, as the page might
        assert_eq!(load(folder.path(), None), Some(verifier));
        assert!(!holds(folder.path(), &code));
        assert!(!folder.path().join(CODE_FILE).exists());
        assert!(!folder.path().join(format!("{VERIFIER_FILE}.part")).exists());
    }

    #[test]
    fn a_code_an_earlier_version_kept_becomes_its_verifier() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join(CODE_FILE), "ABCD2345\n").unwrap();
        // before the link has said how, nothing is touched
        assert_eq!(load(folder.path(), None), None);
        assert!(folder.path().join(CODE_FILE).exists());
        let verifier = load(folder.path(), Some(derive)).unwrap();
        assert_eq!(verifier, derive("ABCD2345").unwrap());
        assert!(!folder.path().join(CODE_FILE).exists());
        assert!(!holds(folder.path(), "ABCD2345"));
        assert_eq!(load(folder.path(), Some(derive)), Some(verifier));
    }

    #[test]
    fn a_code_file_left_beside_a_verifier_is_removed() {
        let folder = tempfile::tempdir().unwrap();
        let (_, verifier) = make(folder.path(), Some(derive)).unwrap();
        std::fs::write(folder.path().join(CODE_FILE), "ABCD2345").unwrap();
        assert_eq!(load(folder.path(), Some(derive)), Some(verifier));
        assert!(!folder.path().join(CODE_FILE).exists());
    }

    #[test]
    fn a_new_code_takes_the_old_one_s_place() {
        let folder = tempfile::tempdir().unwrap();
        let (first, kept) = make(folder.path(), Some(derive)).unwrap();
        let (second, verifier) = make(folder.path(), Some(derive)).unwrap();
        assert_ne!(first, second);
        assert_ne!(kept, verifier);
        assert_eq!(load(folder.path(), Some(derive)), Some(verifier));
    }

    #[test]
    fn what_is_no_code_or_no_verifier_pairs_nothing() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(load(folder.path(), Some(derive)), None);
        for left in ["", "abcd2345", "ABCD234", "ABCD23450", "ABCD234O"] {
            std::fs::write(folder.path().join(CODE_FILE), left).unwrap();
            assert_eq!(load(folder.path(), Some(derive)), None, "{left}");
            assert!(folder.path().join(CODE_FILE).exists());
        }
        std::fs::remove_file(folder.path().join(CODE_FILE)).unwrap();
        for kept in ["", "ABCD2345", "not base64 !", &STANDARD.encode([1u8; 255])] {
            std::fs::write(folder.path().join(VERIFIER_FILE), kept).unwrap();
            assert_eq!(load(folder.path(), Some(derive)), None, "{kept}");
        }
        // and a code cannot be made before the link has said how its verifier is made
        assert_eq!(make(folder.path(), None), None);
    }
}
