//! Lets the listener's phone reach this Sonora over the local network. It speaks the same
//! one-line commands the command line sends, behind a code only the phone holds, and stays
//! shut until `sonora link` or the settings have made that code. The code is never sent and
//! not kept here: this Sonora keeps its verifier, a connection opens with the two proving to
//! one another that the one holds the code and the other the verifier, and every line after
//! that is sealed, see [`sealed`].

mod sealed;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::process::ExitCode;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use cli::commands::{Request, Watch};
use cli::wire::{self, Failure, Reply};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;

use crate::single::Asked;
use sealed::Sealed;

use state::phone::{self, PORT};
/// What a phone says first, followed by its half of the proof that it holds the code.
const HELLO: &str = "sonora-link 2 ";
/// What a phone says in place of a command to be told when this computer pushes to it. Words
/// after it ask to be told of more, see [`Wants`].
const WAIT: &str = "wait";
/// How long what plays has to hold still before a phone is told it changed, so a skip that
/// loads a track and starts it reaches the phone as one word.
const PLAYING_QUIET: Duration = Duration::from_millis(250);
/// How often a phone that follows what plays is looked after, between other news.
const PLAYING_POLL: Duration = Duration::from_millis(100);
/// How far, in seconds, the position may stray from where the clock alone would have put it
/// before it counts as a jump, such as a seek. Positions are whole seconds, so a step of the
/// clock alone can stray by one.
const JUMP: f64 = 2.0;
/// How long a waiting phone may go without a word before it is sent `ping`.
const QUIET: Duration = Duration::from_secs(10);
/// What a phone broadcasts to find a Sonora, and what one answers with ahead of its name.
const ASK: &[u8] = b"sonora-link?";
const ANSWER: &str = "sonora-link ";
/// How long a connection has to say who it is and what it wants.
const PATIENCE: Duration = Duration::from_secs(5);
/// This many wrong codes in a row shut the door for a while, so the code cannot be guessed.
const TRIES: u32 = 5;
const SHUT: Duration = Duration::from_secs(60);

struct Door {
    wrong: u32,
    shut_until: Option<Instant>,
}

static DOOR: Mutex<Door> = Mutex::new(Door {
    wrong: 0,
    shut_until: None,
});

/// `sonora link`: prints what the phone is to be told, making the code on the first call.
/// The code is printed only then: it is not kept, so a later call cannot say it again.
pub fn show() -> ExitCode {
    state::phone::derive_with(sealed::verifier);
    match state::phone::code_or_new() {
        Some(code) => println!("code: {code}"),
        None if state::phone::paired() => {
            println!("code: not kept on this computer; Settings, Phone makes a new one");
        }
        None => {
            eprintln!("sonora: cannot keep the link code");
            return ExitCode::FAILURE;
        }
    }
    if let Some(address) = state::phone::address() {
        println!("address: {address}");
    }
    println!("port: {PORT}");
    ExitCode::SUCCESS
}

/// Waits for a code to exist, then answers phones for as long as Sonora runs.
pub fn start(commands: UnboundedSender<Asked>) {
    // Before anything asks for a code: the settings page makes one with this too.
    state::phone::derive_with(sealed::verifier);
    thread::spawn(move || {
        // A code file an earlier version left is turned into its verifier here, as Sonora starts.
        while state::phone::verifier().is_none() {
            if commands.is_closed() {
                return;
            }
            thread::sleep(Duration::from_secs(5));
        }
        let listener = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)) {
            Ok(listener) => listener,
            Err(error) => {
                log::warn!("link: cannot listen on port {PORT}: {error}");
                return;
            }
        };
        log::info!("link: phones are answered on port {PORT}");
        thread::spawn(found);
        for connection in listener.incoming() {
            if commands.is_closed() {
                break;
            }
            let Ok(connection) = connection else {
                continue;
            };
            // Read for each phone, so a code made anew in the settings counts from the next one.
            let made = state::phone::made();
            let Some(verifier) = state::phone::verifier() else {
                continue;
            };
            let commands = commands.clone();
            thread::spawn(move || serve(&connection, &verifier, made, &commands));
        }
    });
}

/// Tells a phone that asks on the local network where this Sonora is. The answer holds only
/// the computer's name: the code is never sent.
fn found() {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)) {
        Ok(socket) => socket,
        Err(error) => {
            log::debug!("link: cannot be found by phones: {error}");
            return;
        }
    };
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Sonora".to_owned());
    let answer = format!("{ANSWER}{name}");
    let mut asked = [0u8; 64];
    loop {
        match socket.recv_from(&mut asked) {
            Ok((length, from)) if &asked[..length] == ASK => {
                socket.send_to(answer.as_bytes(), from).ok();
            }
            Ok(_) => {}
            Err(_) => thread::sleep(Duration::from_secs(1)),
        }
    }
}

fn shut() -> bool {
    let mut door = DOOR.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match door.shut_until {
        Some(until) if Instant::now() < until => true,
        Some(_) => {
            door.shut_until = None;
            door.wrong = 0;
            false
        }
        None => false,
    }
}

fn judged(right: bool) {
    let mut door = DOOR.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if right {
        door.wrong = 0;
        return;
    }
    door.wrong += 1;
    if door.wrong >= TRIES {
        door.shut_until = Some(Instant::now() + SHUT);
        log::warn!("link: too many wrong codes, phones are refused for a minute");
    }
}

/// Answers one phone: the greeting first, then one command as the instance socket takes it.
/// `made` is which code the verifier is of, see [`phone::made`]: a phone that stays connected
/// is let go once another code has been made.
fn serve(connection: &TcpStream, verifier: &[u8], made: u64, commands: &UnboundedSender<Asked>) {
    connection.set_read_timeout(Some(PATIENCE)).ok();
    connection.set_nodelay(true).ok();
    let mut reader = BufReader::new(connection);
    let mut hello = String::new();
    if (&mut reader).take(512).read_line(&mut hello).is_err() {
        return;
    }
    if shut() {
        (&*connection).write_all(b"locked\n").ok();
        return;
    }
    // A phone app from before the sealed connection sends the code itself. It is told that
    // this Sonora speaks otherwise, which it shows as a version that does not fit.
    let Some(offered) = hello.trim().strip_prefix(HELLO) else {
        (&*connection).write_all(b"version\n").ok();
        return;
    };
    let Some((answer, mut sealed)) = sealed::greet(verifier, offered) else {
        return;
    };
    if (&*connection)
        .write_all(format!("{answer}\n").as_bytes())
        .is_err()
    {
        return;
    }
    // The command is read as a line first: a phone that only waits to be pushed to says so in
    // a word and keeps the connection. A line that does not open was sealed with another code.
    let mut line = String::new();
    match (&mut reader).take(1 << 17).read_line(&mut line) {
        Ok(read) if read > 0 => {}
        _ => return,
    }
    let opened = sealed.open(&line);
    judged(opened.is_some());
    let Some(line) = opened else {
        thread::sleep(Duration::from_secs(1));
        (&*connection).write_all(b"refused\n").ok();
        return;
    };
    if let Some(wants) = Wants::read(&line) {
        return wait(connection, sealed, wants, made, commands);
    }
    let reply = match wire::receive::<Request>(&mut line.as_bytes()) {
        Ok(Request::Watch(watch)) => return follow(connection, sealed, watch, made, commands),
        Ok(request) => {
            let (reply, answered) = oneshot::channel();
            if commands.send(Asked::Once(request, reply)).is_err() {
                return;
            }
            match answered.blocking_recv() {
                Ok(reply) => reply,
                Err(_) => return,
            }
        }
        Err(wire::Error::Version(_)) => Reply::Failed(Failure::Version(wire::VERSION)),
        Err(error) => {
            log::debug!("link: cannot read a command: {error}");
            Reply::Failed(Failure::Malformed)
        }
    };
    if !answer_with(connection, &mut sealed, &reply) {
        log::debug!("link: cannot answer a phone");
    }
}

/// Sends a phone one line, sealed. `false` when it could not be sent.
fn say(connection: &TcpStream, sealed: &mut Sealed, line: &str) -> bool {
    let Some(line) = sealed.seal(line) else {
        return false;
    };
    (&*connection)
        .write_all(format!("{line}\n").as_bytes())
        .is_ok()
}

/// Sends a phone a reply as the command line would read it, sealed.
fn answer_with(connection: &TcpStream, sealed: &mut Sealed, reply: &Reply) -> bool {
    let mut line = Vec::new();
    if wire::send(&mut line, reply).is_err() {
        return false;
    }
    match std::str::from_utf8(&line) {
        Ok(line) => say(connection, sealed, line.trim_end()),
        Err(_) => false,
    }
}

/// What a waiting phone asked to be told of besides a push.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Wants {
    /// A change to the liked songs here, as the line `favorites`.
    favorites: bool,
    /// A change to what plays, as the line `playing`.
    playing: bool,
}

impl Wants {
    /// Reads `wait` and the words after it, in any order. A word it does not know makes the
    /// line no wait at all, so it is answered as a malformed command and a newer phone learns
    /// that this Sonora is older. Plain `wait` asks for pushes alone, since an older app hangs
    /// up on any other line.
    fn read(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        if words.next() != Some(WAIT) {
            return None;
        }
        let mut wants = Self::default();
        for word in words {
            match word {
                "favorites" => wants.favorites = true,
                "playing" => wants.playing = true,
                _ => return None,
            }
        }
        Some(wants)
    }
}

/// What plays as last seen, and when, to tell a change from the clock running.
struct Seen {
    current: Option<wire::Current>,
    at: Instant,
}

/// Whether what plays changed in anything but the running of the clock between `before`, seen
/// `elapsed` earlier, and `now`. The position counts once it strays from where the clock would
/// have taken it by more than [`JUMP`]: on while it played, still while it did not.
fn moved(before: Option<&wire::Current>, now: Option<&wire::Current>, elapsed: Duration) -> bool {
    let (before, now) = match (before, now) {
        (None, None) => return false,
        (Some(before), Some(now)) => (before, now),
        _ => return true,
    };
    let unclocked = |current: &wire::Current| wire::Current {
        position: 0,
        ..current.clone()
    };
    if unclocked(before) != unclocked(now) {
        return true;
    }
    let ran = match before.state {
        wire::State::Playing => elapsed.as_secs_f64(),
        _ => 0.,
    };
    let expected = before.position as f64 + ran;
    (now.position as f64 - expected).abs() > JUMP
}

/// Keeps a phone that has the app open told of every push, and of what else it asked for, with
/// a word in between so a phone that went away is noticed. What happened before it began to
/// wait is not told. In one wake-up `push` comes first, then `playing`, then `favorites`.
fn wait(
    connection: &TcpStream,
    mut sealed: Sealed,
    wants: Wants,
    made: u64,
    commands: &UnboundedSender<Asked>,
) {
    let _waiting = phone::Waiting::begin();
    // What plays is followed as `sonora watch --position` follows it, for as long as the phone
    // waits: the receiver goes with this function, and the watch with it.
    let mut playing = match wants.playing {
        true => {
            let (sink, replies) = mpsc::unbounded_channel();
            if commands
                .send(Asked::Watch(Watch { position: true }, sink))
                .is_err()
            {
                return;
            }
            Some(replies)
        }
        false => None,
    };
    let patience = match wants.playing {
        true => PLAYING_POLL,
        false => QUIET,
    };
    let mut seen = phone::heard();
    let mut last: Option<Seen> = None;
    // when what plays last changed, while the phone has not been told yet
    let mut changed: Option<Instant> = None;
    let mut spoke = Instant::now();
    loop {
        let now = phone::wait_past(seen, wants.favorites, patience);
        // Another code was made: this phone proved the old one.
        if phone::made() != made {
            return;
        }
        if let Some(replies) = &mut playing {
            loop {
                match replies.try_recv() {
                    Ok(Reply::Value(wire::Value::Current(current))) => {
                        let at = Instant::now();
                        // the first answer is what plays as the phone began to wait
                        if let Some(before) = &last
                            && moved(before.current.as_ref(), current.as_ref(), at - before.at)
                        {
                            changed = Some(at);
                        }
                        last = Some(Seen { current, at });
                    }
                    Ok(_) => {}
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => return,
                }
            }
        }
        let mut words = Vec::new();
        if now.pushes > seen.pushes {
            words.push("push");
        }
        if changed.is_some_and(|at| at.elapsed() >= PLAYING_QUIET) {
            changed = None;
            words.push("playing");
        }
        if wants.favorites && now.favorites > seen.favorites {
            words.push("favorites");
        }
        // without `playing` every wake-up that brought nothing is the quiet running out
        if words.is_empty() && (!wants.playing || spoke.elapsed() >= QUIET) {
            words.push("ping");
        }
        seen = now;
        if words.is_empty() {
            continue;
        }
        for word in words {
            if !say(connection, &mut sealed, word) {
                return;
            }
        }
        spoke = Instant::now();
    }
}

fn follow(
    connection: &TcpStream,
    mut sealed: Sealed,
    watch: Watch,
    made: u64,
    commands: &UnboundedSender<Asked>,
) {
    let (sink, mut replies) = mpsc::unbounded_channel();
    if commands.send(Asked::Watch(watch, sink)).is_err() {
        return;
    }
    while let Some(reply) = replies.blocking_recv() {
        if phone::made() != made || !answer_with(connection, &mut sealed, &reply) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_line_names_what_the_phone_wants() {
        assert_eq!(Wants::read("wait\n"), Some(Wants::default()));
        assert_eq!(
            Wants::read("wait favorites"),
            Some(Wants {
                favorites: true,
                playing: false
            })
        );
        let both = Some(Wants {
            favorites: true,
            playing: true,
        });
        assert_eq!(Wants::read("wait favorites playing\r\n"), both);
        assert_eq!(Wants::read("wait playing favorites"), both);
        assert_eq!(
            Wants::read("wait playing"),
            Some(Wants {
                favorites: false,
                playing: true
            })
        );
    }

    #[test]
    fn a_line_with_an_unknown_word_is_no_wait() {
        assert_eq!(Wants::read("wait favorites lyrics"), None);
        assert_eq!(Wants::read("waiting"), None);
        assert_eq!(Wants::read("favorites"), None);
        assert_eq!(Wants::read(r#"{"v":2,"body":{"phone":"favorites"}}"#), None);
        assert_eq!(Wants::read(""), None);
    }

    fn current(state: wire::State, position: u64) -> wire::Current {
        wire::Current {
            state,
            track: wire::Track {
                id: Some("1".to_owned()),
                title: "song".to_owned(),
                artists: vec!["artist".to_owned()],
                album: "album".to_owned(),
                cover: None,
                duration: 300,
            },
            position,
            volume: 50,
            shuffle: false,
            repeat: cli::commands::Repeat::Off,
            provider: Some("tidal".to_owned()),
            liked: false,
            origin: None,
        }
    }

    #[test]
    fn the_clock_running_is_no_change() {
        let second = Duration::from_secs(1);
        let playing = |at| current(wire::State::Playing, at);
        assert!(!moved(Some(&playing(10)), Some(&playing(11)), second));
        assert!(!moved(Some(&playing(10)), Some(&playing(10)), second));
        assert!(!moved(
            Some(&playing(10)),
            Some(&playing(15)),
            Duration::from_secs(5)
        ));
        let paused = current(wire::State::Paused, 10);
        assert!(!moved(
            Some(&paused),
            Some(&paused),
            Duration::from_secs(30)
        ));
        assert!(!moved(None, None, second));
    }

    #[test]
    fn a_seek_or_a_restart_is_a_change() {
        let second = Duration::from_secs(1);
        let playing = |at| current(wire::State::Playing, at);
        assert!(moved(Some(&playing(10)), Some(&playing(60)), second));
        assert!(moved(Some(&playing(100)), Some(&playing(0)), second));
        let paused = |at| current(wire::State::Paused, at);
        assert!(moved(Some(&paused(10)), Some(&paused(40)), second));
    }

    #[test]
    fn anything_else_that_differs_is_a_change() {
        let second = Duration::from_secs(1);
        let before = current(wire::State::Playing, 10);
        let after = |change: fn(&mut wire::Current)| {
            let mut now = current(wire::State::Playing, 11);
            change(&mut now);
            moved(Some(&before), Some(&now), second)
        };
        assert!(after(|now| now.state = wire::State::Paused));
        assert!(after(|now| now.track.id = Some("2".to_owned())));
        assert!(after(|now| now.liked = true));
        assert!(after(|now| now.shuffle = true));
        assert!(after(|now| now.repeat = cli::commands::Repeat::All));
        assert!(after(|now| now.volume = 70));
        assert!(after(|now| now.provider = None));
        assert!(after(|now| {
            now.origin = Some(wire::Origin {
                kind: wire::OriginKind::Liked,
                id: String::new(),
                name: None,
            })
        }));
        assert!(moved(Some(&before), None, second));
        assert!(moved(None, Some(&before), second));
    }
}
