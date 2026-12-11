//! The songs the listener liked on every streaming provider, kept on this computer. The desktop
//! is signed in to one provider at a time and a liked song carries no word of its provider, so
//! the likes of each provider are written down here whenever its library is read, and the phone
//! app adds the likes of the providers this computer is not signed in to now.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use cli::wire;
use gpui::{Context, Entity, Subscription, Task};
use music::link::Linked;
use music::{Track, TrackId};
use serde::{Deserialize, Serialize};

use crate::{Io, Library, Outcome, Playback, Session, SessionState, Sonora, Toasts, join, phone};

/// How long the liked songs have to hold still before the phones are told they changed, so a
/// load that lands page by page or a run of likes reaches them as one word.
const TELL_DELAY: Duration = Duration::from_secs(1);
/// How long writes wait for more changes, so a burst of them is written once.
const SAVE_DELAY: Duration = Duration::from_millis(500);
/// How long a switch of provider is given to bring its player up before a song is played on it.
const SETTLE_DELAY: Duration = Duration::from_millis(300);
/// The version of `favorites.json`, raised on any change an older Sonora would misread.
const VERSION: u32 = 1;

/// One liked song and where it is liked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The slug of the provider the song is liked on.
    pub provider: String,
    /// The provider's name as it was when the song was written down, for a provider this build
    /// does not know any more.
    pub provider_name: String,
    pub song: Song,
    /// The link the phone gave for the song, which plays it once its provider is signed in.
    #[serde(default)]
    pub link: Option<String>,
    /// When the song was liked, or first seen liked, in seconds since the epoch.
    pub liked_at: i64,
}

/// What is known of a liked song: the whole track when the library of its provider listed it,
/// or what the phone said of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Song {
    Desktop(Track),
    Phone(wire::Track),
}

impl Entry {
    /// What tells the song apart among the likes of its provider: its id, or the link for a
    /// song the phone gave without one.
    pub fn key(&self) -> Option<String> {
        match &self.song {
            Song::Desktop(track) => track.id.as_ref().map(TrackId::to_string),
            Song::Phone(track) => track.id.clone().or_else(|| self.link.clone()),
        }
    }

    pub fn title(&self) -> &str {
        match &self.song {
            Song::Desktop(track) => &track.name,
            Song::Phone(track) => &track.title,
        }
    }

    pub fn duration(&self) -> Duration {
        match &self.song {
            Song::Desktop(track) => track.duration,
            Song::Phone(track) => Duration::from_secs(track.duration),
        }
    }

    /// The song as a row of a track list. Its album names the provider beside it, and it is
    /// dated by when it was liked. It is for showing only: a song of the library plays from
    /// `song`, and one of the phone from `link`.
    pub fn listed(&self) -> Track {
        let mut track = match &self.song {
            Song::Desktop(track) => track.clone(),
            Song::Phone(track) => Track {
                id: self.key().map(TrackId::Provider),
                name: track.title.clone(),
                playable: true,
                artists: track.artists.join(", ").into(),
                album: track.album.as_str().into(),
                cover: track.cover.as_deref().map(Into::into),
                duration: Duration::from_secs(track.duration),
                ..Track::default()
            },
        };
        track.album = match track.album.is_empty() {
            true => self.provider_name.as_str().into(),
            false => format!("{} · {}", track.album, self.provider_name).into(),
        };
        track.album_id = None;
        track.added_at = Some(self.liked_at);
        track
    }
}

/// `favorites.json` as written.
#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    entries: Vec<Entry>,
}

/// A song to play once the session has switched to its provider.
struct Waiting {
    entry: Entry,
    /// Whether the switch was asked for, so landing anywhere else gives up rather than asking
    /// again.
    switched: bool,
}

pub struct Favorites {
    session: Entity<Session>,
    library: Entity<Library>,
    playback: Entity<Playback>,
    io: Io,
    /// Newest first.
    entries: Vec<Entry>,
    /// Each entry as a row of a track list, in the same order.
    listed: Vec<Track>,
    /// Whether the file has been read, before which the likes of a provider are not written down,
    /// so they cannot overwrite what the file holds.
    loaded: bool,
    path: Option<PathBuf>,
    /// The provider and liked songs last written down, so a library change that left them alone
    /// is passed over without walking them.
    mirrored: Option<(&'static str, Arc<Vec<Track>>)>,
    /// The provider and the ids of its liked songs the phones were last told of.
    told: Option<(&'static str, HashSet<TrackId>)>,
    telling: Option<Task<()>>,
    saving: Option<Task<()>>,
    loading: Option<Task<()>>,
    waiting: Option<Waiting>,
    playing: Option<Task<()>>,
    _observers: [Subscription; 2],
}

impl Favorites {
    pub fn new(
        session: Entity<Session>,
        library: Entity<Library>,
        playback: Entity<Playback>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = dirs::data_local_dir().map(|dir| dir.join("sonora").join("favorites.json"));
        let _observers = [
            cx.observe(&library, |this, _, cx| this.follow(cx)),
            cx.observe(&session, |this, _, cx| this.advance(cx)),
        ];
        let mut favorites = Self {
            session,
            library,
            playback,
            io,
            entries: Vec::new(),
            listed: Vec::new(),
            loaded: false,
            path,
            mirrored: None,
            told: None,
            telling: None,
            saving: None,
            loading: None,
            waiting: None,
            playing: None,
            _observers,
        };
        favorites.load(cx);
        favorites
    }

    /// Every liked song written down, of every provider, newest first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The entries as rows of a track list, in the same order, see [`Entry::listed`].
    pub fn listed(&self) -> &[Track] {
        &self.listed
    }

    /// Whether the file has been read, before which there is nothing to list.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            self.loaded = true;
            return;
        };
        self.loading = Some(self.io.load(
            async move { read(&path) },
            |this: &mut Self, read, cx| {
                this.loading = None;
                this.loaded = true;
                match read {
                    Ok(entries) => this.entries = entries,
                    Err(error) => log::warn!("favorites: {error:#}"),
                }
                sort(&mut this.entries);
                this.relist();
                // what the library read while the file was on its way is written down now
                this.mirrored = None;
                this.follow(cx);
                cx.notify();
            },
            cx,
        ));
    }

    /// Writes the liked songs of the provider signed in now down, once the library has read
    /// them, and tells the phones when they changed.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let Some((provider, liked)) = self.library.read(cx).settled_likes() else {
            return;
        };
        if self
            .mirrored
            .as_ref()
            .is_some_and(|(seen, tracks)| *seen == provider && Arc::ptr_eq(tracks, &liked))
        {
            return;
        }
        self.mirrored = Some((provider, liked.clone()));
        self.tell(provider, &liked, cx);
        if !self.loaded {
            return;
        }
        let name = self.name(provider, cx);
        if mirror(&mut self.entries, provider, &name, &liked, now()) {
            self.changed(cx);
        }
    }

    /// Tells the phones that wait for it that the liked songs changed, once they hold still.
    fn tell(&mut self, provider: &'static str, liked: &[Track], cx: &mut Context<Self>) {
        let ids: HashSet<TrackId> = liked.iter().filter_map(|track| track.id.clone()).collect();
        if self
            .told
            .as_ref()
            .is_some_and(|(told, known)| *told == provider && *known == ids)
        {
            return;
        }
        self.told = Some((provider, ids));
        self.telling = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(TELL_DELAY).await;
            phone::favorites_changed();
        }));
    }

    /// Writes down a song the phone liked on `provider`, with the link it gave for it.
    pub fn add_from_phone(
        &mut self,
        provider: &str,
        link: String,
        track: wire::Track,
        cx: &mut Context<Self>,
    ) {
        let name = self.name(provider, cx);
        let id = self.linked_id(provider, &link, cx);
        if admit(&mut self.entries, provider, &name, link, track, id, now()) {
            self.changed(cx);
        }
    }

    /// Takes out the song the phone no longer likes on `provider`, by the link it gave for it.
    /// On the provider signed in now only a song the phone gave goes, since the library's own
    /// songs follow what the library lists.
    pub fn remove_from_phone(&mut self, provider: &str, link: &str, cx: &mut Context<Self>) {
        let id = self.linked_id(provider, link, cx);
        let current = self.session.read(cx).provider_slug() == Some(provider);
        if forget_link(&mut self.entries, provider, link, id.as_deref(), current) {
            self.changed(cx);
        }
    }

    /// Takes the songs out that `keys` name by provider and key. A song of the provider signed
    /// in now is unliked through the library, which takes it out here once it has.
    pub fn remove(&mut self, keys: &[(String, String)], cx: &mut Context<Self>) {
        let current = self.session.read(cx).provider_slug();
        let mut unliked = Vec::new();
        let before = self.entries.len();
        self.entries.retain(|entry| {
            let named = entry.key().is_some_and(|key| {
                keys.iter()
                    .any(|(provider, wanted)| *provider == entry.provider && *wanted == key)
            });
            match (&entry.song, named) {
                (_, false) => true,
                (Song::Desktop(track), true) if Some(entry.provider.as_str()) == current => {
                    unliked.push(track.clone());
                    true
                }
                (_, true) => false,
            }
        });
        if !unliked.is_empty() {
            self.library
                .update(cx, |library, cx| library.save_tracks(unliked, false, cx));
        }
        if self.entries.len() != before {
            self.changed(cx);
        }
    }

    /// Plays the song `entry` names. One of the provider signed in now plays at once, with the
    /// other songs of that provider after it, and one of another provider once the session has
    /// switched there. A provider not signed in on this computer is only named in a toast.
    pub fn play(&mut self, provider: &str, key: &str, cx: &mut Context<Self>) {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.provider == provider && entry.key().as_deref() == Some(key))
            .cloned()
        else {
            return;
        };
        self.waiting = Some(Waiting {
            entry,
            switched: false,
        });
        self.advance(cx);
    }

    /// Plays the waiting song once its provider is signed in, asks the session to switch to that
    /// provider when it is not, and drops the song when there is no account to switch to.
    fn advance(&mut self, cx: &mut Context<Self>) {
        let Some(waiting) = &self.waiting else {
            return;
        };
        let session = self.session.read(cx);
        if session.is_pending() {
            return;
        }
        let provider = waiting.entry.provider.clone();
        let here = session.provider_slug() == Some(provider.as_str());
        let ready = matches!(
            session.state(),
            SessionState::SignedIn(_) | SessionState::Offline(_)
        );
        if here && ready {
            let Some(waiting) = self.waiting.take() else {
                return;
            };
            // a switch brings its player up as it signs in, so the song waits for that
            let delay = match waiting.switched {
                true => SETTLE_DELAY,
                false => Duration::ZERO,
            };
            self.playing = Some(cx.spawn(async move |this, cx| {
                if !delay.is_zero() {
                    cx.background_executor().timer(delay).await;
                }
                this.update(cx, |this, cx| this.deliver(waiting.entry, cx))
                    .ok();
            }));
            return;
        }
        if waiting.switched {
            let name = waiting.entry.provider_name.clone();
            self.waiting = None;
            Toasts::about(Outcome::Info, "toast-favorite-sign-in", name, cx);
            return;
        }
        match session.account(&provider) {
            Some((_, true)) => {
                if let Some(waiting) = &mut self.waiting {
                    waiting.switched = true;
                }
                self.session
                    .update(cx, |session, cx| session.switch(&provider, cx));
            }
            Some((name, false)) => {
                self.waiting = None;
                Toasts::about(Outcome::Info, "toast-favorite-sign-in", name, cx);
            }
            None => {
                let name = waiting.entry.provider_name.clone();
                self.waiting = None;
                Toasts::about(Outcome::Info, "toast-favorite-sign-in", name, cx);
            }
        }
    }

    /// Plays `entry` on the provider signed in now: a song of the library among the other liked
    /// songs of its provider, newest first, and one of the phone by its link.
    fn deliver(&mut self, entry: Entry, cx: &mut Context<Self>) {
        if self.session.read(cx).provider_slug() != Some(entry.provider.as_str()) {
            return;
        }
        match &entry.song {
            Song::Desktop(_) => {
                let (tracks, start) = queue(&self.entries, &entry);
                if let Some(start) = start {
                    self.playback
                        .update(cx, |playback, cx| playback.start(tracks, start, None, cx));
                }
            }
            Song::Phone(_) => {
                let Some(link) = entry.link.clone() else {
                    return;
                };
                let control = Sonora::global(cx).control.clone();
                control.update(cx, |control, cx| control.play_link(link, cx));
            }
        }
    }

    /// The name of `provider` as this build knows it, or as it was written down.
    fn name(&self, provider: &str, cx: &Context<Self>) -> String {
        if let Some((name, _)) = self.session.read(cx).account(provider) {
            return name.to_owned();
        }
        self.entries
            .iter()
            .find(|entry| entry.provider == provider)
            .map_or_else(|| provider.to_owned(), |entry| entry.provider_name.clone())
    }

    /// The id of the song `link` points at, when it is a song link of `provider`. The library
    /// knows the song by that id, so a song the phone gave is matched with the library's own.
    fn linked_id(&self, provider: &str, link: &str, cx: &Context<Self>) -> Option<String> {
        match self.session.read(cx).read_link(link)? {
            (slug, Linked::Track(id)) if slug == provider => Some(id),
            _ => None,
        }
    }

    fn relist(&mut self) {
        self.listed = self.entries.iter().map(Entry::listed).collect();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        sort(&mut self.entries);
        self.relist();
        cx.notify();
        self.save(cx);
    }

    /// Writes the file once the changes hold still, whole into a file beside it that then takes
    /// its place, so a crash midway leaves the last one whole.
    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let io = self.io.clone();
        self.saving = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let Ok(stored) = this.update(cx, |this, _| {
                serde_json::to_vec(&Stored {
                    version: VERSION,
                    entries: this.entries.clone(),
                })
            }) else {
                return;
            };
            let written = join(io.spawn_blocking(move || write(&path, &stored?))).await;
            if let Err(error) = written {
                log::warn!("favorites: {error:#}");
            }
        }));
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn read(path: &std::path::Path) -> Result<Vec<Entry>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let stored: Stored = serde_json::from_slice(&bytes)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(stored.entries)
}

fn write(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("the favorites file has no folder")?;
    std::fs::create_dir_all(folder).context("cannot create the data folder")?;
    let staged = path.with_extension("json.tmp");
    std::fs::write(&staged, bytes).with_context(|| format!("cannot write {}", staged.display()))?;
    std::fs::rename(&staged, path).with_context(|| format!("cannot replace {}", path.display()))
}

/// Puts the newest likes first. Songs liked in the same second keep their order.
fn sort(entries: &mut [Entry]) {
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.liked_at));
}

/// Makes the songs of `provider` the library listed equal to `liked`. A song that stays keeps
/// the day it was liked, a new one is dated by when the provider says it was liked or else by
/// `now`, and one the library no longer lists goes. A song the phone gave that the library lists
/// too becomes the library's, keeping the link and the day. The songs the phone gave that the
/// library does not list, and every song of another provider, are left alone. Answers whether
/// anything changed.
pub(crate) fn mirror(
    entries: &mut Vec<Entry>,
    provider: &str,
    name: &str,
    liked: &[Track],
    now: i64,
) -> bool {
    let mut kept: HashMap<String, Entry> = HashMap::new();
    let mut changed = false;
    entries.retain(|entry| {
        if entry.provider != provider {
            return true;
        }
        match entry.key() {
            Some(key) => {
                kept.insert(key, entry.clone());
            }
            None => changed = true,
        }
        false
    });
    let mut seen: HashSet<String> = HashSet::new();
    for track in liked {
        let Some(key) = track.id.as_ref().map(TrackId::to_string) else {
            continue;
        };
        if !seen.insert(key.clone()) {
            continue;
        }
        let song = Song::Desktop(track.clone());
        let entry = match kept.remove(&key) {
            Some(old) => {
                if old.song != song || old.provider_name != name {
                    changed = true;
                }
                Entry {
                    provider_name: name.to_owned(),
                    song,
                    ..old
                }
            }
            None => {
                changed = true;
                Entry {
                    provider: provider.to_owned(),
                    provider_name: name.to_owned(),
                    song,
                    link: None,
                    liked_at: track.added_at.filter(|at| *at > 0).unwrap_or(now),
                }
            }
        };
        entries.push(entry);
    }
    for (_, entry) in kept {
        match entry.song {
            Song::Phone(_) => entries.push(entry),
            Song::Desktop(_) => changed = true,
        }
    }
    sort(entries);
    changed
}

/// Writes down a song the phone liked on `provider`. `id` is the provider's own id for it when
/// the link reads as one, which matches it with the song when the library lists it too. A song
/// already written down only takes the link when it had none. Answers whether anything changed.
pub(crate) fn admit(
    entries: &mut Vec<Entry>,
    provider: &str,
    name: &str,
    link: String,
    mut track: wire::Track,
    id: Option<String>,
    now: i64,
) -> bool {
    if id.is_some() {
        track.id = id;
    }
    let key = track.id.clone().unwrap_or_else(|| link.clone());
    let known = entries.iter_mut().find(|entry| {
        entry.provider == provider
            && (entry.key().as_deref() == Some(key.as_str())
                || entry.link.as_deref() == Some(link.as_str()))
    });
    if let Some(entry) = known {
        if entry.link.is_some() {
            return false;
        }
        entry.link = Some(link);
        return true;
    }
    entries.push(Entry {
        provider: provider.to_owned(),
        provider_name: name.to_owned(),
        song: Song::Phone(track),
        link: Some(link),
        liked_at: now,
    });
    sort(entries);
    true
}

/// Takes out the song of `provider` that `link` was given for, or that `id` names, only when
/// the phone gave it if `phone_only`. Answers whether there was one.
pub(crate) fn forget_link(
    entries: &mut Vec<Entry>,
    provider: &str,
    link: &str,
    id: Option<&str>,
    phone_only: bool,
) -> bool {
    let before = entries.len();
    entries.retain(|entry| {
        let named =
            entry.link.as_deref() == Some(link) || (id.is_some() && entry.key().as_deref() == id);
        let given = matches!(entry.song, Song::Phone(_)) || !phone_only;
        entry.provider != provider || !(named && given)
    });
    entries.len() != before
}

/// The library's songs of `entry`'s provider, newest first, and where `entry` sits among them.
fn queue(entries: &[Entry], entry: &Entry) -> (Vec<Track>, Option<usize>) {
    let mut start = None;
    let mut tracks = Vec::new();
    for listed in entries
        .iter()
        .filter(|listed| listed.provider == entry.provider)
    {
        let Song::Desktop(track) = &listed.song else {
            continue;
        };
        if start.is_none() && listed.key() == entry.key() {
            start = Some(tracks.len());
        }
        tracks.push(track.clone());
    }
    (tracks, start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, added_at: Option<i64>) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: format!("song {id}"),
            playable: true,
            added_at,
            ..Track::default()
        }
    }

    fn phoned(id: Option<&str>) -> wire::Track {
        wire::Track {
            id: id.map(str::to_owned),
            title: "from the phone".to_owned(),
            artists: vec!["someone".to_owned()],
            album: "an album".to_owned(),
            cover: None,
            duration: 180,
        }
    }

    fn keys(entries: &[Entry], provider: &str) -> Vec<String> {
        let mut keys: Vec<String> = entries
            .iter()
            .filter(|entry| entry.provider == provider)
            .filter_map(Entry::key)
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn a_first_read_writes_every_liked_song_down() {
        let mut entries = Vec::new();
        let changed = mirror(
            &mut entries,
            "tidal",
            "Tidal",
            &[track("1", Some(50)), track("2", None)],
            100,
        );
        assert!(changed);
        assert_eq!(keys(&entries, "tidal"), ["1", "2"]);
        // the newest first, and a song without a date counts as liked now
        assert_eq!(entries[0].key().as_deref(), Some("2"));
        assert_eq!(entries[0].liked_at, 100);
        assert_eq!(entries[1].liked_at, 50);
    }

    #[test]
    fn a_song_that_stays_keeps_its_day_and_an_unliked_one_goes() {
        let mut entries = Vec::new();
        mirror(&mut entries, "tidal", "Tidal", &[track("1", None)], 10);
        mirror(
            &mut entries,
            "tidal",
            "Tidal",
            &[track("1", None), track("2", None)],
            20,
        );
        let first = entries
            .iter()
            .find(|entry| entry.key().as_deref() == Some("1"));
        assert_eq!(first.map(|entry| entry.liked_at), Some(10));

        let changed = mirror(&mut entries, "tidal", "Tidal", &[track("2", None)], 30);
        assert!(changed);
        assert_eq!(keys(&entries, "tidal"), ["2"]);
    }

    #[test]
    fn reading_the_same_songs_again_changes_nothing() {
        let mut entries = Vec::new();
        let liked = [track("1", Some(5)), track("2", Some(6))];
        mirror(&mut entries, "tidal", "Tidal", &liked, 10);
        assert!(!mirror(&mut entries, "tidal", "Tidal", &liked, 20));
    }

    #[test]
    fn other_providers_are_left_alone() {
        let mut entries = Vec::new();
        mirror(&mut entries, "spotify", "Spotify", &[track("a", None)], 10);
        admit(
            &mut entries,
            "youtube",
            "YouTube Music",
            "https://music.example/watch?v=x".to_owned(),
            phoned(Some("x")),
            None,
            11,
        );
        mirror(&mut entries, "tidal", "Tidal", &[], 12);
        assert_eq!(keys(&entries, "spotify"), ["a"]);
        assert_eq!(keys(&entries, "youtube"), ["x"]);
        assert!(keys(&entries, "tidal").is_empty());
    }

    #[test]
    fn a_song_from_the_phone_merges_with_the_library_one() {
        let mut entries = Vec::new();
        let link = "https://tidal.example/track/7".to_owned();
        admit(
            &mut entries,
            "tidal",
            "Tidal",
            link.clone(),
            phoned(None),
            Some("7".to_owned()),
            40,
        );
        mirror(&mut entries, "tidal", "Tidal", &[track("7", Some(90))], 100);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(matches!(entry.song, Song::Desktop(_)));
        assert_eq!(entry.link.as_deref(), Some(link.as_str()));
        assert_eq!(entry.liked_at, 40);
    }

    #[test]
    fn a_song_from_the_phone_the_library_lacks_stays() {
        let mut entries = Vec::new();
        admit(
            &mut entries,
            "tidal",
            "Tidal",
            "https://tidal.example/track/8".to_owned(),
            phoned(Some("8")),
            None,
            40,
        );
        mirror(&mut entries, "tidal", "Tidal", &[track("1", None)], 100);
        assert_eq!(keys(&entries, "tidal"), ["1", "8"]);
    }

    #[test]
    fn the_phone_adding_a_song_twice_keeps_one() {
        let mut entries = Vec::new();
        let link = "https://tidal.example/track/9".to_owned();
        assert!(admit(
            &mut entries,
            "tidal",
            "Tidal",
            link.clone(),
            phoned(Some("9")),
            None,
            1
        ));
        assert!(!admit(
            &mut entries,
            "tidal",
            "Tidal",
            link,
            phoned(Some("9")),
            None,
            2
        ));
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn the_phone_takes_a_song_out_by_its_link_or_id() {
        let mut entries = Vec::new();
        let link = "https://tidal.example/track/3".to_owned();
        admit(
            &mut entries,
            "tidal",
            "Tidal",
            link.clone(),
            phoned(None),
            None,
            1,
        );
        mirror(&mut entries, "spotify", "Spotify", &[track("3", None)], 2);
        assert!(forget_link(&mut entries, "tidal", &link, None, false));
        assert!(keys(&entries, "tidal").is_empty());
        // the same id on another provider is another song
        assert_eq!(keys(&entries, "spotify"), ["3"]);
        assert!(!forget_link(
            &mut entries,
            "tidal",
            "elsewhere",
            Some("3"),
            false
        ));

        mirror(&mut entries, "tidal", "Tidal", &[track("4", None)], 3);
        // the library's own songs of the provider signed in follow the library
        assert!(!forget_link(
            &mut entries,
            "tidal",
            "unknown",
            Some("4"),
            true
        ));
        assert!(forget_link(
            &mut entries,
            "tidal",
            "unknown",
            Some("4"),
            false
        ));
    }

    #[test]
    fn a_listed_row_names_its_provider() {
        let mut entries = Vec::new();
        admit(
            &mut entries,
            "youtube",
            "YouTube Music",
            "https://music.example/watch?v=x".to_owned(),
            phoned(Some("x")),
            None,
            5,
        );
        let listed = entries[0].listed();
        assert_eq!(&*listed.album, "an album · YouTube Music");
        assert_eq!(listed.added_at, Some(5));
        assert_eq!(&*listed.artists, "someone");
    }

    #[test]
    fn the_file_reads_back() {
        let mut entries = Vec::new();
        mirror(&mut entries, "tidal", "Tidal", &[track("1", Some(3))], 4);
        admit(
            &mut entries,
            "youtube",
            "YouTube Music",
            "https://music.example/watch?v=x".to_owned(),
            phoned(Some("x")),
            None,
            5,
        );
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("favorites.json");
        let bytes = serde_json::to_vec(&Stored {
            version: VERSION,
            entries: entries.clone(),
        })
        .unwrap();
        write(&path, &bytes).unwrap();
        write(&path, &bytes).unwrap();
        assert_eq!(read(&path).unwrap(), entries);
        assert!(
            read(&folder.path().join("missing.json"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_play_queues_the_library_songs_of_its_provider() {
        let mut entries = Vec::new();
        mirror(
            &mut entries,
            "tidal",
            "Tidal",
            &[track("1", Some(1)), track("2", Some(2))],
            9,
        );
        mirror(
            &mut entries,
            "spotify",
            "Spotify",
            &[track("s", Some(3))],
            9,
        );
        let picked = entries
            .iter()
            .find(|entry| entry.key().as_deref() == Some("1"))
            .cloned()
            .unwrap();
        let (tracks, start) = queue(&entries, &picked);
        assert_eq!(tracks.len(), 2);
        assert_eq!(start, Some(1));
    }
}
