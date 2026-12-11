//! What the Sonora phone app is told to reach this computer: a code only the two of them
//! know, kept in the data folder, and the address this computer has on the local network.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// The port phones are answered on.
pub const PORT: u16 = 47855;
/// Letters and digits that are not mistaken for one another when read off a screen.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const LENGTH: usize = 8;

/// The code once it has been read, so a page that shows it does not read the file each frame.
static KEPT: Mutex<Option<String>> = Mutex::new(None);

fn file() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sonora")
        .join("link.code")
}

/// The code phones pair with, or `None` while none has been made.
pub fn code() -> Option<String> {
    let mut kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if kept.is_none() {
        let read = std::fs::read_to_string(file()).ok()?;
        let read = read.trim();
        if read.len() != LENGTH || !read.bytes().all(|letter| ALPHABET.contains(&letter)) {
            return None;
        }
        *kept = Some(read.to_owned());
    }
    kept.clone()
}

/// The code phones pair with, made now when there is none yet.
pub fn code_or_new() -> Option<String> {
    code().or_else(|| {
        let mut random = [0u8; LENGTH];
        getrandom::fill(&mut random).ok()?;
        let made: String = random
            .iter()
            .map(|byte| ALPHABET[usize::from(byte & 31)] as char)
            .collect();
        let path = file();
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(path, &made).ok()?;
        code()
    })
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
}

static NEWS: Mutex<News> = Mutex::new(News {
    pushes: 0,
    favorites: 0,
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
    NEWS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// The news so far, for a phone to wait past.
pub fn heard() -> News {
    *news()
}

/// Waits for news after `seen`, for `patience` at most, and gives the news then. A phone that
/// did not ask for favorites is only woken by a push.
pub fn wait_past(seen: News, favorites: bool, patience: Duration) -> News {
    let (now, _) = ARRIVED
        .wait_timeout_while(news(), patience, |now| {
            now.pushes <= seen.pushes && (!favorites || now.favorites <= seen.favorites)
        })
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *now
}
