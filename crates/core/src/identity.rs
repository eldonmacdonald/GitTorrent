//! The key and nickname that a person signs with in every repo.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::Path;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use data_encoding::{BASE32_NOPAD, HEXLOWER};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use crate::files::{create_private_dir, describe};

const FILE_NAME: &str = "identity";
/// The first line of the file. Another version could encrypt the key differently.
const FILE_VERSION: &str = "gittorrent identity 1";
/// In characters.
pub const MAX_NICKNAME_LENGTH: usize = 32;
const SALT_LENGTH: usize = 16;
const NONCE_LENGTH: usize = 12;
/// The secret key and the tag that proves that the passphrase is right.
const ENCRYPTED_LENGTH: usize = 32 + 16;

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

/// Tells whether an identity signed something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicKey([u8; 32]);

impl PublicKey {
    /// Reads a fingerprint.
    fn parse(fingerprint: &str) -> Option<Self> {
        let key = BASE32_NOPAD.decode(fingerprint.to_ascii_uppercase().as_bytes());
        let key = Self(key.ok()?.try_into().ok()?);
        // Each key has only one, in lowercase.
        (key.to_string() == fingerprint).then_some(key)
    }

    /// The email address in the commits of whoever has this key. Nobody can receive mail
    /// there, because names that end in `.invalid` never exist.
    pub fn email(&self) -> String {
        format!("{self}@gittorrent.invalid")
    }

    pub(crate) fn has_signed(&self, message: &[u8], signature: &[u8; 64]) -> bool {
        let signature = Signature::from_bytes(signature);
        VerifyingKey::from_bytes(&self.0)
            .is_ok_and(|key| key.verify_strict(message, &signature).is_ok())
    }
}

/// Writes the fingerprint, which is the whole key in lowercase base32. It has 52
/// characters.
impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE32_NOPAD.encode(&self.0).to_ascii_lowercase())
    }
}

/// What an identity shows to others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub nickname: Nickname,
    pub key: PublicKey,
}

impl Profile {
    /// The email address in this identity's commits.
    pub fn email(&self) -> String {
        self.key.email()
    }
}

/// What the secret key is encrypted with. It is wiped from memory after use.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct Passphrase(Zeroizing<Vec<u8>>);

#[derive(Debug, PartialEq, Eq)]
pub struct EmptyPassphrase;

impl Passphrase {
    pub fn new(text: Zeroizing<Vec<u8>>) -> Result<Self, EmptyPassphrase> {
        if text.is_empty() {
            return Err(EmptyPassphrase);
        }
        Ok(Self(text))
    }

    /// Makes the key that encrypts the secret key. This is slow and takes a lot of
    /// memory on purpose, so that whoever has the file can't try many passphrases.
    fn cipher(&self, salt: &[u8]) -> ChaCha20Poly1305 {
        // The second choice that RFC 9106 recommends, except that it has one lane
        // instead of 4, because this library computes them one after another.
        let params = Params::new(64 * 1024, 3, 1, None).expect("these are allowed");
        let mut key = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(&self.0, salt, &mut *key)
            .expect("only a passphrase of several GB is too long");
        ChaCha20Poly1305::new((&*key).into())
    }
}

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase")
    }
}

impl fmt::Display for EmptyPassphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the passphrase can't be empty")
    }
}

impl std::error::Error for EmptyPassphrase {}

/// An identity whose secret key is known, so that it can sign.
#[derive(Debug)]
pub struct Identity {
    nickname: Nickname,
    /// It is wiped from memory when this is dropped.
    key: SigningKey,
}

impl Identity {
    /// Makes an identity with a new random key. It isn't saved yet.
    pub fn generate(nickname: Nickname) -> io::Result<Self> {
        let mut secret = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *secret)?;
        let key = SigningKey::from_bytes(&secret);
        Ok(Self { nickname, key })
    }

    pub fn profile(&self) -> Profile {
        Profile {
            nickname: self.nickname.clone(),
            key: self.public_key(),
        }
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.key.verifying_key().to_bytes())
    }

    pub(crate) fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }

    /// Saves a new identity in `data_dir`, creating the folder if needed. It
    /// never replaces an existing one, because a lost key can't be recovered.
    pub fn save(&self, data_dir: &Path, passphrase: &Passphrase) -> io::Result<()> {
        let locked = self.lock(passphrase);
        locked
            .map_err(|e| describe(e, "can't save the identity in", data_dir))?
            .save(data_dir)
    }

    fn lock(&self, passphrase: &Passphrase) -> io::Result<LockedIdentity> {
        let (mut salt, mut nonce) = ([0; SALT_LENGTH], [0; NONCE_LENGTH]);
        getrandom::fill(&mut salt)?;
        getrandom::fill(&mut nonce)?;
        let profile = self.profile();
        let header = header(&profile);
        let payload = Payload {
            msg: self.key.as_bytes(),
            aad: header.as_bytes(),
        };
        let cipher = passphrase.cipher(&salt);
        let encrypted = cipher.encrypt(&nonce.into(), payload);
        let encrypted = encrypted.expect("a key is short enough to encrypt");
        Ok(LockedIdentity {
            profile,
            salt,
            nonce,
            encrypted: encrypted.try_into().expect("this adds a 16-byte tag"),
        })
    }
}

/// An identity as it is saved: everyone can read who it is, but its secret key is
/// encrypted.
#[derive(Debug, PartialEq, Eq)]
pub struct LockedIdentity {
    profile: Profile,
    salt: [u8; SALT_LENGTH],
    nonce: [u8; NONCE_LENGTH],
    encrypted: [u8; ENCRYPTED_LENGTH],
}

#[derive(Debug, PartialEq, Eq)]
pub struct WrongPassphrase;

impl fmt::Display for WrongPassphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the passphrase is wrong")
    }
}

impl std::error::Error for WrongPassphrase {}

impl LockedIdentity {
    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Decrypts the secret key. This takes a moment on purpose.
    pub fn unlock(&self, passphrase: &Passphrase) -> Result<Identity, WrongPassphrase> {
        let header = header(&self.profile);
        let payload = Payload {
            msg: &self.encrypted,
            aad: header.as_bytes(),
        };
        let cipher = passphrase.cipher(&self.salt);
        let secret = cipher.decrypt(&self.nonce.into(), payload);
        let secret = Zeroizing::new(secret.map_err(|_| WrongPassphrase)?);
        let secret = secret[..].try_into().map_err(|_| WrongPassphrase)?;
        Ok(Identity {
            nickname: self.profile.nickname.clone(),
            key: SigningKey::from_bytes(secret),
        })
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
                    "{} is damaged, or from a version of GitTorrent that didn't encrypt keys. To start over with a backup or a new identity, move that file elsewhere first",
                    path.display()
                ),
            )),
        }
    }

    /// Saves this in `data_dir`, such as after it was read from a backup. Creates
    /// the folder if needed, but never replaces an existing identity.
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        let path = data_dir.join(FILE_NAME);
        create_private_dir(data_dir)
            .and_then(|()| self.write_new(&path))
            .map_err(|e| describe(e, "can't save the identity in", &path))
    }

    /// Writes a backup, which needs the same passphrase. It never replaces a file,
    /// because that could be the only backup of another identity.
    pub fn export(&self, path: &Path) -> io::Result<()> {
        self.write_new(path)
            .map_err(|e| describe(e, "can't write the backup", path))
    }

    /// Reads a backup. Only unlocking it shows whether all of it is genuine.
    pub fn read_backup(path: &Path) -> io::Result<Self> {
        let contents = fs::read(path).map_err(|e| describe(e, "can't read", path))?;
        Self::decode(&contents).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{} is damaged, or isn't a backup of an identity",
                    path.display()
                ),
            )
        })
    }

    fn write_new(&self, path: &Path) -> io::Result<()> {
        let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
        // Only the owner can read a NamedTempFile. Moving it into place once it
        // is complete means a crash can't leave half a key behind.
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(self.encode().as_bytes())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
        File::open(dir)?.sync_all()
    }

    /// The header, then the salt, the nonce and the encrypted key in one line.
    fn encode(&self) -> String {
        let sealed = [&self.salt[..], &self.nonce, &self.encrypted].concat();
        format!("{}{}\n", header(&self.profile), HEXLOWER.encode(&sealed))
    }

    fn decode(contents: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(contents).ok()?;
        let lines: Vec<_> = text.strip_suffix('\n')?.split('\n').collect();
        let [version, nickname, fingerprint, sealed] = lines[..] else {
            return None;
        };
        if version != FILE_VERSION {
            return None;
        }
        let sealed = HEXLOWER.decode(sealed.as_bytes()).ok()?;
        let (salt, rest) = sealed.split_first_chunk()?;
        let (nonce, encrypted) = rest.split_first_chunk()?;
        Some(Self {
            profile: Profile {
                nickname: Nickname::parse(nickname).ok()?,
                key: PublicKey::parse(fingerprint)?,
            },
            salt: *salt,
            nonce: *nonce,
            encrypted: encrypted.try_into().ok()?,
        })
    }
}

/// The readable part of the file. The encryption covers it too, so nobody can put
/// another nickname or fingerprint on a key without its passphrase.
fn header(profile: &Profile) -> String {
    format!("{FILE_VERSION}\n{}\n{}\n", profile.nickname, profile.key)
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
    fn the_email_address_contains_the_fingerprint() {
        let alice = new_identity("alice");
        assert_eq!(
            alice.profile().email(),
            format!("{}@gittorrent.invalid", alice.public_key())
        );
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
        let secret = b"9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let secret = HEXLOWER.decode(secret).unwrap().try_into().unwrap();
        let key = Identity {
            nickname: Nickname::parse("alice").unwrap(),
            key: SigningKey::from_bytes(&secret),
        }
        .public_key();
        let fingerprint = "25njqamcweflpvkl73j4szahhihoc4xt3ktcgjnpaingr5yhkena";
        assert_eq!(key.to_string(), fingerprint);
        assert_eq!(PublicKey::parse(fingerprint), Some(key));
        for bad in [
            "",
            &fingerprint[1..],
            &fingerprint.to_uppercase(),
            // The last character has 4 bits that aren't part of the key.
            &fingerprint.replace("kena", "kenb"),
        ] {
            assert_eq!(PublicKey::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_same_nickname_gets_a_different_fingerprint_each_time() {
        assert_ne!(
            new_identity("alice").public_key(),
            new_identity("alice").public_key()
        );
    }

    #[test]
    fn debug_output_hides_the_secret_key() {
        let identity = new_identity("alice");
        let secret = format!("{:?}", identity.key.as_bytes());
        assert!(!format!("{identity:?}").contains(&secret));
    }

    fn passphrase(text: &str) -> Passphrase {
        Passphrase::new(Zeroizing::new(text.into())).unwrap()
    }

    fn load(data_dir: &Path) -> LockedIdentity {
        LockedIdentity::load(data_dir).unwrap().unwrap()
    }

    #[test]
    fn a_passphrase_cant_be_empty_and_isnt_in_debug_output() {
        let empty = Passphrase::new(Zeroizing::default());
        assert_eq!(empty.unwrap_err(), EmptyPassphrase);
        assert_eq!(format!("{:?}", passphrase("secret")), "Passphrase");
    }

    #[test]
    fn a_saved_identity_is_readable_but_signs_only_with_its_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let identity = new_identity("a b.c");
        identity.save(dir.path(), &passphrase("secret")).unwrap();

        let locked = load(dir.path());
        assert_eq!(*locked.profile(), identity.profile());
        for wrong in ["Secret", "secret ", "secre"] {
            assert_eq!(
                locked.unlock(&passphrase(wrong)).unwrap_err(),
                WrongPassphrase,
                "{wrong}"
            );
        }
        let unlocked = locked.unlock(&passphrase("secret")).unwrap();
        assert_eq!(unlocked.profile(), identity.profile());
        assert_eq!(unlocked.sign(b"message"), identity.sign(b"message"));
    }

    #[test]
    fn the_file_doesnt_contain_the_secret_key() {
        let identity = new_identity("alice");
        let secret = identity.key.as_bytes();
        let locked = identity.lock(&passphrase("secret")).unwrap();
        let contents = locked.encode();
        assert!(!contents.contains(&HEXLOWER.encode(secret)), "{contents}");
        assert!(!locked.encrypted.windows(8).any(|part| part == &secret[..8]));
        // Two files with the same passphrase have nothing secret in common.
        let again = identity.lock(&passphrase("secret")).unwrap();
        assert_ne!(again.salt, locked.salt);
        assert_ne!(again.nonce, locked.nonce);
        assert_ne!(again.encrypted, locked.encrypted);
    }

    #[test]
    fn a_changed_file_cant_be_unlocked() {
        let locked = || LockedIdentity {
            profile: new_identity("alice").profile(),
            salt: [1; SALT_LENGTH],
            nonce: [2; NONCE_LENGTH],
            encrypted: [3; ENCRYPTED_LENGTH],
        };
        let good = new_identity("alice")
            .lock(&passphrase("secret"))
            .unwrap()
            .encode();
        let good = || LockedIdentity::decode(good.as_bytes()).unwrap();
        assert!(good().unlock(&passphrase("secret")).is_ok());

        let mut other_name = good();
        other_name.profile.nickname = Nickname::parse("bob").unwrap();
        let mut other_key = good();
        other_key.profile.key = locked().profile.key;
        let mut other_secret = good();
        other_secret.encrypted[0] ^= 1;
        for changed in [other_name, other_key, other_secret, locked()] {
            assert!(changed.unlock(&passphrase("secret")).is_err());
        }
    }

    #[test]
    fn loads_nothing_before_an_identity_exists() {
        let dir = tempfile::tempdir().unwrap();
        for dir in [dir.path(), &dir.path().join("missing")] {
            assert_eq!(LockedIdentity::load(dir).unwrap(), None);
        }
    }

    #[test]
    fn never_replaces_an_existing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let first = new_identity("alice");
        first.save(dir.path(), &passphrase("first")).unwrap();

        let second = new_identity("bob").save(dir.path(), &passphrase("second"));
        let error = second.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(*load(dir.path()).profile(), first.profile());
        // Nothing is left over from the failed attempt, such as a second key.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_backup_restores_the_same_identity_with_the_same_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        let backup = dir.path().join("backup");
        let identity = new_identity("a b.c");
        identity.save(&old, &passphrase("secret")).unwrap();
        load(&old).export(&backup).unwrap();

        let contents = fs::read_to_string(&backup).unwrap();
        let secret = HEXLOWER.encode(identity.key.as_bytes());
        assert!(!contents.contains(&secret), "{contents}");
        let read = LockedIdentity::read_backup(&backup).unwrap();
        assert_eq!(
            read.unlock(&passphrase("wrong")).unwrap_err(),
            WrongPassphrase
        );
        read.save(&new).unwrap();
        assert_eq!(load(&new), load(&old));
        let restored = load(&new).unlock(&passphrase("secret")).unwrap();
        assert_eq!(restored.profile(), identity.profile());
        assert_eq!(restored.sign(b"message"), identity.sign(b"message"));
    }

    #[test]
    fn a_backup_never_replaces_a_file_and_importing_never_replaces_an_identity() {
        let dir = tempfile::tempdir().unwrap();
        let lock = |name| new_identity(name).lock(&passphrase("secret")).unwrap();
        let (alice, bob) = (lock("alice"), lock("bob"));
        let backup = dir.path().join("backup");
        alice.export(&backup).unwrap();
        let error = bob.export(&backup).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(LockedIdentity::read_backup(&backup).unwrap(), alice);
        // Nothing is left over from the failed attempt.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let data_dir = dir.path().join("data");
        bob.save(&data_dir).unwrap();
        let error = alice.save(&data_dir).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(load(&data_dir), bob);
    }

    #[test]
    fn a_backup_with_any_changed_byte_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        let missing = LockedIdentity::read_backup(&backup).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);

        let locked = new_identity("alice").lock(&passphrase("secret")).unwrap();
        let good = locked.encode().into_bytes();
        let sealed = good.iter().rposition(|&byte| byte == b'\n').unwrap() - 1;
        for index in 0..good.len() {
            let mut bad = good.clone();
            // It stays a valid digit or letter, where there is one.
            bad[index] = if bad[index] == b'a' { b'b' } else { b'a' };
            fs::write(&backup, &bad).unwrap();
            match LockedIdentity::read_backup(&backup) {
                Err(error) => assert_eq!(error.kind(), ErrorKind::InvalidData, "{index}"),
                // Unlocking is slow, so this tries only some of them.
                Ok(changed) if index % 16 == 0 || index == sealed => {
                    let unlocked = changed.unlock(&passphrase("secret"));
                    assert_eq!(unlocked.unwrap_err(), WrongPassphrase, "{index}");
                }
                Ok(changed) => assert_ne!(changed, locked, "{index}"),
            }
        }
        for length in 0..good.len() {
            fs::write(&backup, &good[..length]).unwrap();
            let error = LockedIdentity::read_backup(&backup).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{length}");
        }
    }

    #[test]
    fn only_the_owner_can_read_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("new/data");
        let identity = new_identity("alice");
        identity.save(&data_dir, &passphrase("secret")).unwrap();
        let backup = dir.path().join("backup");
        load(&data_dir).export(&backup).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data_dir), 0o700);
        assert_eq!(mode(&data_dir.join(FILE_NAME)), 0o600);
        assert_eq!(mode(&backup), 0o600);
    }

    #[test]
    fn reports_a_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let locked = new_identity("alice").lock(&passphrase("secret")).unwrap();
        let good = locked.encode();
        assert_eq!(LockedIdentity::decode(good.as_bytes()), Some(locked));
        let damaged = [
            String::new(),
            "alice\n".to_owned(),
            good[..good.len() - 1].to_owned(),
            good[..good.len() - 3].to_owned() + "\n",
            good.replace("alice", "_alice"),
            good.replace("identity 1", "identity 2"),
            good.clone() + "extra\n",
            // How the first version saved a key.
            format!("alice\n{}\n", "0".repeat(64)),
        ];
        for contents in damaged {
            fs::write(dir.path().join(FILE_NAME), &contents).unwrap();
            let error = LockedIdentity::load(dir.path()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }
}
