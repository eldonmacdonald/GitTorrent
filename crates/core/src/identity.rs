//! The key and nickname that a person signs with in every repo.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::Path;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use ed25519_dalek::{Signer, SigningKey};
use tempfile::NamedTempFile;

use crate::files::{create_private_dir, describe};

const FILE_NAME: &str = "identity";
const MAX_NICKNAME_LENGTH: usize = 32;

/// A name that follows the nickname rules. These keep out characters that git
/// silently drops, and ones that look alike or reorder text on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nickname(String);

#[derive(Debug, PartialEq, Eq)]
pub enum NicknameError {
    Empty,
    BadCharacter(char),
    TooLong(usize),
    BadStartOrEnd,
}

impl Nickname {
    pub fn parse(name: &str) -> Result<Self, NicknameError> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || " -_.".contains(c);
        if name.is_empty() {
            return Err(NicknameError::Empty);
        }
        if let Some(bad) = name.chars().find(|&c| !allowed(c)) {
            return Err(NicknameError::BadCharacter(bad));
        }
        // Every allowed character is one byte, so this counts characters.
        if name.len() > MAX_NICKNAME_LENGTH {
            return Err(NicknameError::TooLong(name.len()));
        }
        let ends_well = |c: char| c.is_ascii_alphanumeric();
        if !name.starts_with(ends_well) || !name.ends_with(ends_well) {
            return Err(NicknameError::BadStartOrEnd);
        }
        Ok(Self(name.to_owned()))
    }
}

impl fmt::Display for Nickname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for NicknameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "a nickname needs at least 1 character"),
            // {:?} escapes characters that could change the terminal display.
            Self::BadCharacter(c) => write!(
                f,
                "a nickname can't contain {c:?}. Use only letters from a to z, numbers, spaces, '-', '_' and '.'"
            ),
            Self::TooLong(length) => write!(
                f,
                "a nickname can have at most {MAX_NICKNAME_LENGTH} characters, and this one has {length}"
            ),
            Self::BadStartOrEnd => {
                write!(f, "a nickname must start and end with a letter or number")
            }
        }
    }
}

impl std::error::Error for NicknameError {}

#[derive(Debug)]
pub struct Identity {
    nickname: Nickname,
    key: SigningKey,
}

impl Identity {
    /// Makes an identity with a new random key. It isn't saved yet.
    pub fn generate(nickname: Nickname) -> io::Result<Self> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret)?;
        let key = SigningKey::from_bytes(&secret);
        Ok(Self { nickname, key })
    }

    pub fn nickname(&self) -> &Nickname {
        &self.nickname
    }

    /// The whole public key in lowercase base32, which is 52 characters.
    pub fn fingerprint(&self) -> String {
        BASE32_NOPAD
            .encode(self.key.verifying_key().as_bytes())
            .to_ascii_lowercase()
    }

    pub(crate) fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub(crate) fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }

    /// Reads the identity in `data_dir`, or returns `None` if there isn't one.
    pub fn load(data_dir: &Path) -> io::Result<Option<Self>> {
        let path = data_dir.join(FILE_NAME);
        let contents = match fs::read(&path) {
            Ok(contents) => contents,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(describe(e, "can't read", &path)),
        };
        match Self::decode(&contents) {
            Some(identity) => Ok(Some(identity)),
            None => Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{} is damaged. To start over with a new identity, move that file elsewhere first",
                    path.display()
                ),
            )),
        }
    }

    /// Saves a new identity in `data_dir`, creating the folder if needed. It
    /// never replaces an existing one, because a lost key can't be recovered.
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        let path = data_dir.join(FILE_NAME);
        self.write_new(data_dir, &path)
            .map_err(|e| describe(e, "can't save the identity in", &path))
    }

    fn write_new(&self, data_dir: &Path, path: &Path) -> io::Result<()> {
        create_private_dir(data_dir)?;
        // Only the owner can read a NamedTempFile. Moving it into place once it
        // is complete means a crash can't leave half a key behind.
        let mut file = NamedTempFile::new_in(data_dir)?;
        file.write_all(self.encode().as_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
        File::open(data_dir)?.sync_all()
    }

    /// The nickname and the secret key, one per line. US-06 will encrypt this.
    fn encode(&self) -> String {
        format!(
            "{}\n{}\n",
            self.nickname,
            HEXLOWER.encode(self.key.as_bytes())
        )
    }

    fn decode(contents: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(contents).ok()?;
        let (nickname, secret) = text.strip_suffix('\n')?.split_once('\n')?;
        let secret = HEXLOWER.decode(secret.as_bytes()).ok()?;
        Some(Self {
            nickname: Nickname::parse(nickname).ok()?,
            key: SigningKey::from_bytes(&secret.try_into().ok()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn new_identity(nickname: &str) -> Identity {
        Identity::generate(Nickname::parse(nickname).unwrap()).unwrap()
    }

    #[test]
    fn accepts_nicknames_that_follow_the_rules() {
        let longest = "a".repeat(32);
        for name in ["a", "7", "Alice", "a b-c_d.e", "a  b", longest.as_str()] {
            let nickname = Nickname::parse(name).unwrap();
            assert_eq!(nickname.to_string(), name);
        }
    }

    #[test]
    fn refuses_an_empty_nickname() {
        assert_eq!(Nickname::parse(""), Err(NicknameError::Empty));
    }

    #[test]
    fn refuses_a_nickname_over_32_characters() {
        let name = "a".repeat(33);
        assert_eq!(Nickname::parse(&name), Err(NicknameError::TooLong(33)));
    }

    #[test]
    fn refuses_other_characters() {
        // Includes a Cyrillic "а", a right-to-left override and an escape code.
        for bad in [
            'é', '\u{430}', '\u{202e}', '\u{1b}', '\n', '\t', '\0', '<', '>', '@', '/', '٣',
        ] {
            let name = format!("a{bad}b");
            assert_eq!(
                Nickname::parse(&name),
                Err(NicknameError::BadCharacter(bad)),
                "{name:?}"
            );
        }
    }

    #[test]
    fn refuses_a_nickname_that_starts_or_ends_with_punctuation_or_a_space() {
        for name in [
            " a", "a ", "-a", "a-", "_a", "a_", ".a", "a.", " ", "-", "...",
        ] {
            assert_eq!(
                Nickname::parse(name),
                Err(NicknameError::BadStartOrEnd),
                "{name:?}"
            );
        }
    }

    #[test]
    fn refusal_reasons_dont_print_control_characters() {
        for bad in ['\u{1b}', '\u{202e}', '\r'] {
            let reason = NicknameError::BadCharacter(bad).to_string();
            assert!(!reason.contains(bad), "{reason:?}");
        }
    }

    #[test]
    fn fingerprint_is_the_whole_public_key_in_base32() {
        // The first key pair in RFC 8032, section 7.1.
        let secret = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let identity = Identity::decode(format!("alice\n{secret}\n").as_bytes()).unwrap();
        assert_eq!(
            identity.fingerprint(),
            "25njqamcweflpvkl73j4szahhihoc4xt3ktcgjnpaingr5yhkena"
        );
    }

    #[test]
    fn the_same_nickname_gets_a_different_fingerprint_each_time() {
        assert_ne!(
            new_identity("alice").fingerprint(),
            new_identity("alice").fingerprint()
        );
    }

    #[test]
    fn debug_output_hides_the_secret_key() {
        let identity = new_identity("alice");
        let secret = format!("{:?}", identity.key.as_bytes());
        assert!(!format!("{identity:?}").contains(&secret));
    }

    #[test]
    fn loads_what_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let identity = new_identity("a b.c");
        identity.save(dir.path()).unwrap();

        let loaded = Identity::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.nickname(), identity.nickname());
        assert_eq!(loaded.fingerprint(), identity.fingerprint());
    }

    #[test]
    fn loads_nothing_before_an_identity_exists() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Identity::load(dir.path()).unwrap().is_none());
        assert!(
            Identity::load(&dir.path().join("missing"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn never_replaces_an_existing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let first = new_identity("alice");
        first.save(dir.path()).unwrap();

        let error = new_identity("bob").save(dir.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        let kept = Identity::load(dir.path()).unwrap().unwrap();
        assert_eq!(kept.fingerprint(), first.fingerprint());
        // Nothing is left over from the failed attempt, such as a second key.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_the_owner_can_read_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("new/data");
        new_identity("alice").save(&data_dir).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data_dir), 0o700);
        assert_eq!(mode(&data_dir.join(FILE_NAME)), 0o600);
    }

    #[test]
    fn reports_a_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let good = new_identity("alice").encode();
        let damaged = [
            String::new(),
            "alice\n".to_owned(),
            good[..good.len() - 1].to_owned(),
            good[..good.len() - 3].to_owned() + "\n",
            good.replace("alice", "_alice"),
            good.clone() + "extra\n",
        ];
        for contents in damaged {
            fs::write(dir.path().join(FILE_NAME), &contents).unwrap();
            let error = Identity::load(dir.path()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }
}
