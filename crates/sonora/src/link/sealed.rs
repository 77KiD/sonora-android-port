//! How a phone and this Sonora talk without the code ever being sent, and without anyone else
//! on the network reading or changing what they say.
//!
//! The phone knows the code. This Sonora keeps only the code's verifier, a number the code
//! cannot be read back from short of trying every code. They prove to one another with SRP-6a
//! (RFC 5054, its 2048-bit group, SHA-256) that the one holds the code and the other its
//! verifier: the phone sends `A`, this Sonora answers `B`, and each works out the same secret
//! only then. Someone who listens learns nothing of the code, and someone who takes the
//! phone's place gets to try one code a connection, which is what the door in `link.rs` counts.
//!
//! From the secret come two AES-256-GCM keys, one a direction. Every line after the greeting
//! is sealed with its direction's key and a counter, and sent as base64: a line that was
//! changed, repeated or left out does not open.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use num_bigint::BigUint;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{self, SHA256};
use ring::hmac;
use ring::rand::{SecureRandom as _, SystemRandom};

/// The 2048-bit group of RFC 5054, appendix A. Its generator is 2.
const GROUP: &[u8] = b"AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050\
A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50\
E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B8\
55F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773B\
CA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748\
544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6\
AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB6\
94B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";
/// How many bytes a number of the group is written in.
const WIDTH: usize = 256;
/// Mixed into the code, the same on the phone and for every Sonora. It keeps nothing secret,
/// so the same code has the same verifier everywhere: what guards a verifier that was read
/// off this computer is only how many codes there are to try.
const SALT: &[u8] = b"sonora-link";
const NAME: &[u8] = b"sonora:";
/// What each direction's key is named by.
const FROM_PHONE: &[u8] = b"sonora-link 2 phone";
const FROM_COMPUTER: &[u8] = b"sonora-link 2 computer";

fn group() -> BigUint {
    BigUint::parse_bytes(GROUP, 16).unwrap_or_default()
}

/// A number of the group as its `WIDTH` bytes, most significant first.
fn padded(number: &BigUint) -> Vec<u8> {
    let bytes = number.to_bytes_be();
    let mut padded = vec![0u8; WIDTH.saturating_sub(bytes.len())];
    padded.extend_from_slice(&bytes);
    padded
}

fn hashed(parts: &[&[u8]]) -> Vec<u8> {
    let mut context = digest::Context::new(&SHA256);
    for part in parts {
        context.update(part);
    }
    context.finish().as_ref().to_vec()
}

/// `k` of SRP-6a: what ties `B` to the verifier, so a code cannot be tried twice in one go.
fn multiplier(modulus: &BigUint) -> BigUint {
    BigUint::from_bytes_be(&hashed(&[&padded(modulus), &padded(&BigUint::from(2u8))]))
}

/// `x` of SRP-6a: the code as a number.
fn private(code: &str) -> BigUint {
    let inner = hashed(&[NAME, code.as_bytes()]);
    BigUint::from_bytes_be(&hashed(&[SALT, &inner]))
}

fn random() -> Option<BigUint> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(BigUint::from_bytes_be(&bytes))
}

/// One direction's key, from the secret both sides reached.
fn key(secret: &[u8], named: &[u8]) -> Option<LessSafeKey> {
    let bytes = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), named);
    Some(LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, bytes.as_ref()).ok()?,
    ))
}

/// A connection after the greeting: lines are sealed on the way out and opened on the way in.
pub struct Sealed {
    seals: LessSafeKey,
    opens: LessSafeKey,
    sealed: u64,
    opened: u64,
}

fn nonce(count: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(&count.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

impl Sealed {
    fn from(secret: &BigUint, seals: &[u8], opens: &[u8]) -> Option<Self> {
        let secret = hashed(&[&padded(secret)]);
        Some(Self {
            seals: key(&secret, seals)?,
            opens: key(&secret, opens)?,
            sealed: 0,
            opened: 0,
        })
    }

    /// A line as it goes over the network, without its line end.
    pub fn seal(&mut self, line: &str) -> Option<String> {
        let mut bytes = line.as_bytes().to_vec();
        self.seals
            .seal_in_place_append_tag(nonce(self.sealed), Aad::empty(), &mut bytes)
            .ok()?;
        self.sealed += 1;
        Some(STANDARD.encode(bytes))
    }

    /// The line the other side sealed, or `None` when it was not sealed with the key that the
    /// right code gives, or is not the next line it sealed.
    pub fn open(&mut self, line: &str) -> Option<String> {
        let mut bytes = STANDARD.decode(line.trim()).ok()?;
        let opened = self
            .opens
            .open_in_place(nonce(self.opened), Aad::empty(), &mut bytes)
            .ok()?;
        self.opened += 1;
        String::from_utf8(opened.to_vec()).ok()
    }
}

/// What this Sonora keeps of a code: `v` of SRP-6a, as its `WIDTH` bytes. A phone that holds
/// the code can be told from one that does not with it, and the code is not in it.
pub fn verifier(code: &str) -> Option<Vec<u8>> {
    let modulus = group();
    if modulus == BigUint::ZERO {
        return None;
    }
    Some(padded(&BigUint::from(2u8).modpow(&private(code), &modulus)))
}

/// Answers a phone's greeting. `verifier` is what [`verifier`] made of the code and `offered`
/// is the phone's `A` in base64. Gives the line to answer with, this Sonora's `B`, and the
/// connection as it is from then on. `None` when what was offered is no number a phone would
/// send, or the verifier is none that was made here.
pub fn greet(verifier: &[u8], offered: &str) -> Option<(String, Sealed)> {
    let modulus = group();
    if verifier.len() != WIDTH {
        return None;
    }
    let verifier = BigUint::from_bytes_be(verifier);
    if verifier == BigUint::ZERO || verifier >= modulus {
        return None;
    }
    let theirs = STANDARD.decode(offered.trim()).ok()?;
    if theirs.len() != WIDTH {
        return None;
    }
    let theirs = BigUint::from_bytes_be(&theirs);
    // A phone that sent a multiple of the group would know the secret whatever the code is.
    if (&theirs % &modulus) == BigUint::ZERO {
        return None;
    }
    let generator = BigUint::from(2u8);
    let own = random()?;
    let ours = (multiplier(&modulus) * &verifier + generator.modpow(&own, &modulus)) % &modulus;
    let scrambler = BigUint::from_bytes_be(&hashed(&[&padded(&theirs), &padded(&ours)]));
    if scrambler == BigUint::ZERO {
        return None;
    }
    let secret = (theirs * verifier.modpow(&scrambler, &modulus) % &modulus).modpow(&own, &modulus);
    let sealed = Sealed::from(&secret, FROM_COMPUTER, FROM_PHONE)?;
    Some((STANDARD.encode(padded(&ours)), sealed))
}

/// The phone's side, as the app does it: here so the two can be tried against one another.
#[cfg(test)]
pub mod phone {
    use super::*;

    /// What a phone holds between its greeting and the answer.
    pub struct Greeting {
        own: BigUint,
        ours: BigUint,
    }

    /// The phone's `A` in base64, and what it keeps to read the answer with.
    pub fn greeting() -> Option<(String, Greeting)> {
        let own = random()?;
        let ours = BigUint::from(2u8).modpow(&own, &group());
        Some((STANDARD.encode(padded(&ours)), Greeting { own, ours }))
    }

    impl Greeting {
        /// The connection once the computer answered with its `B` in base64.
        pub fn answered(self, code: &str, answer: &str) -> Option<Sealed> {
            let modulus = group();
            let theirs = STANDARD.decode(answer.trim()).ok()?;
            if theirs.len() != WIDTH {
                return None;
            }
            let theirs = BigUint::from_bytes_be(&theirs);
            if (&theirs % &modulus) == BigUint::ZERO {
                return None;
            }
            let scrambler =
                BigUint::from_bytes_be(&hashed(&[&padded(&self.ours), &padded(&theirs)]));
            if scrambler == BigUint::ZERO {
                return None;
            }
            let private = private(code);
            let verifier = BigUint::from(2u8).modpow(&private, &modulus);
            // B less k·v, kept above zero by adding the group first
            let base = (theirs + &modulus - multiplier(&modulus) * verifier % &modulus) % &modulus;
            let secret = base.modpow(&(self.own + scrambler * private), &modulus);
            Sealed::from(&secret, FROM_PHONE, FROM_COMPUTER)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn met(computer: &str, phone: &str) -> (Sealed, Sealed) {
        let (offered, greeting) = phone::greeting().unwrap();
        let (answer, there) = greet(&verifier(computer).unwrap(), &offered).unwrap();
        (greeting.answered(phone, &answer).unwrap(), there)
    }

    #[test]
    fn the_group_is_the_one_of_rfc_5054() {
        let modulus = group();
        assert_eq!(modulus.bits(), 2048);
        assert_eq!(padded(&modulus).len(), WIDTH);
        assert_eq!(padded(&BigUint::from(2u8)).len(), WIDTH);
    }

    #[test]
    fn the_same_code_lets_them_read_one_another() {
        let (mut phone, mut computer) = met("ABCD2345", "ABCD2345");
        let asked = phone
            .seal(r#"{"v":2,"body":{"playback":"toggle"}}"#)
            .unwrap();
        assert!(!asked.contains("playback"));
        assert_eq!(
            computer.open(&asked).as_deref(),
            Some(r#"{"v":2,"body":{"playback":"toggle"}}"#)
        );
        for word in ["push", "playing", "ping", ""] {
            let said = computer.seal(word).unwrap();
            assert_eq!(phone.open(&said).as_deref(), Some(word));
        }
    }

    #[test]
    fn another_code_reads_nothing() {
        let (mut phone, mut computer) = met("ABCD2345", "ABCD2346");
        let asked = phone.seal("wait favorites playing").unwrap();
        assert_eq!(computer.open(&asked), None);
        let said = computer.seal("ping").unwrap();
        assert_eq!(phone.open(&said), None);
    }

    #[test]
    fn a_line_opens_once_and_in_its_turn() {
        let (mut phone, mut computer) = met("ABCD2345", "ABCD2345");
        let first = phone.seal("one").unwrap();
        let second = phone.seal("two").unwrap();
        assert_eq!(computer.open(&second), None);
        assert_eq!(computer.open(&first).as_deref(), Some("one"));
        assert_eq!(computer.open(&first), None);
        assert_eq!(computer.open(&second).as_deref(), Some("two"));
    }

    #[test]
    fn a_changed_line_does_not_open() {
        let (mut phone, mut computer) = met("ABCD2345", "ABCD2345");
        let sealed = phone.seal("next").unwrap();
        let mut bytes = STANDARD.decode(&sealed).unwrap();
        bytes[0] ^= 1;
        assert_eq!(computer.open(&STANDARD.encode(bytes)), None);
        // and what one side sealed is not read as its own
        let mine = computer.seal("push").unwrap();
        assert_eq!(computer.open(&mine), None);
    }

    #[test]
    fn a_greeting_that_gives_the_secret_away_is_refused() {
        let kept = verifier("ABCD2345").unwrap();
        let zero = STANDARD.encode(vec![0u8; WIDTH]);
        assert!(greet(&kept, &zero).is_none());
        let whole = STANDARD.encode(padded(&group()));
        assert!(greet(&kept, &whole).is_none());
        assert!(greet(&kept, "").is_none());
        assert!(greet(&kept, "ABCD2345").is_none());
        let (_, greeting) = phone::greeting().unwrap();
        assert!(greeting.answered("ABCD2345", &zero).is_none());
    }

    #[test]
    fn the_verifier_holds_no_code_and_is_the_code_s_own() {
        let kept = verifier("ABCD2345").unwrap();
        assert_eq!(kept.len(), WIDTH);
        assert_eq!(kept, verifier("ABCD2345").unwrap());
        assert_ne!(kept, verifier("ABCD2346").unwrap());
        // As worked out apart from this code, and what the phone app's tests hold its side to.
        let print: String = hashed(&[&kept])
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            print,
            "7ca96ad4933f4e65e144d07dcc8272818755ada0fccc486545a5323e8ae1b39b"
        );
        assert!(!kept.windows(8).any(|window| window == b"ABCD2345"));
        assert!(!STANDARD.encode(&kept).contains("ABCD2345"));
    }

    #[test]
    fn a_verifier_that_was_not_made_here_answers_no_phone() {
        let (offered, _) = phone::greeting().unwrap();
        assert!(greet(&[], &offered).is_none());
        assert!(greet(b"ABCD2345", &offered).is_none());
        assert!(greet(&vec![0u8; WIDTH], &offered).is_none());
        assert!(greet(&padded(&group()), &offered).is_none());
        assert!(greet(&vec![0xffu8; WIDTH], &offered).is_none());
    }

    #[test]
    fn two_connections_share_no_key() {
        let (mut phone, _) = met("ABCD2345", "ABCD2345");
        let (_, mut other) = met("ABCD2345", "ABCD2345");
        let asked = phone.seal("next").unwrap();
        assert_eq!(other.open(&asked), None);
    }
}
