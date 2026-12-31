//! Keeps the secret key in the daemon's memory for a limited time after the user
//! entered the passphrase. It is never written anywhere without encryption.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use gittorrent_core::config::Config;
use gittorrent_core::identity::{Identity, LockedIdentity, Passphrase};
use rustix::time::{ClockId, clock_gettime};

/// The key of the identity in a data folder. At first, it is locked.
pub struct Key {
    data_dir: PathBuf,
    minute: Duration,
    unlocked: Mutex<Option<Unlocked>>,
}

struct Unlocked {
    identity: Identity,
    /// When the passphrase was entered, by the clock of `now`.
    since: Duration,
}

impl Key {
    pub fn new(data_dir: &Path, minute: Duration) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            minute,
            unlocked: Mutex::default(),
        }
    }

    /// Unlocks the key, or restarts the time after which it locks. If the
    /// passphrase is wrong, nothing changes.
    pub fn unlock(&self, passphrase: &Passphrase) -> Result<(), Box<dyn Error>> {
        self.unlock_at(now(), passphrase)
    }

    fn unlock_at(&self, since: Duration, passphrase: &Passphrase) -> Result<(), Box<dyn Error>> {
        let identity = LockedIdentity::load(&self.data_dir)?.ok_or("there is no identity yet")?;
        let identity = identity.unlock(passphrase)?;
        *self.unlocked.lock().unwrap() = Some(Unlocked { identity, since });
        Ok(())
    }

    /// Uses the key, or returns `None` if it is locked.
    pub fn with<T>(&self, action: impl FnOnce(&Identity) -> T) -> io::Result<Option<T>> {
        self.with_at(now(), action)
    }

    fn with_at<T>(
        &self,
        now: Duration,
        action: impl FnOnce(&Identity) -> T,
    ) -> io::Result<Option<T>> {
        let mut unlocked = self.unlocked.lock().unwrap();
        let Some(Unlocked { identity, since }) = &*unlocked else {
            return Ok(None);
        };
        let can_use = self.can_use(identity, now.saturating_sub(*since));
        if let Ok(true) = can_use {
            return Ok(Some(action(identity)));
        }
        // This wipes it from memory.
        *unlocked = None;
        can_use.map(|_| None)
    }

    fn can_use(&self, identity: &Identity, age: Duration) -> io::Result<bool> {
        // A new setting applies at once.
        let minutes = Config::load(&self.data_dir)?.unlock_minutes;
        // The user can have replaced their identity since.
        let current = LockedIdentity::load(&self.data_dir)?;
        let is_current = current.is_some_and(|saved| saved.profile().key == identity.public_key());
        Ok(is_current && age < self.minute * minutes)
    }

    /// Nothing can use the key once its time is over, but it stays in memory until
    /// something tries to, or this is called.
    pub fn wipe_if_locked(&self) {
        // If this fails, the key was wiped, and the next command says why.
        let _ = self.with(|_| ());
    }
}

/// The time since the computer started. Unlike `Instant`, it also counts the time
/// in which the computer slept.
pub(crate) fn now() -> Duration {
    let time = clock_gettime(ClockId::Boottime);
    time.try_into().expect("it is never negative")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use gittorrent_core::identity::{Nickname, PublicKey};
    use tempfile::TempDir;
    use zeroize::Zeroizing;

    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);
    const START: Duration = Duration::from_secs(1000);

    fn passphrase(text: &str) -> Passphrase {
        Passphrase::new(Zeroizing::new(text.into())).unwrap()
    }

    fn save_identity(dir: &TempDir) -> PublicKey {
        let identity = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
        identity.save(dir.path(), &passphrase("secret")).unwrap();
        identity.public_key()
    }

    fn set_minutes(dir: &TempDir, unlock_minutes: u32) {
        Config { unlock_minutes }.save(dir.path()).unwrap();
    }

    /// The key that can be used at this time.
    fn usable(key: &Key, now: Duration) -> Option<PublicKey> {
        key.with_at(now, Identity::public_key).unwrap()
    }

    #[test]
    fn a_key_locks_15_minutes_after_the_passphrase_was_entered() {
        let dir = tempfile::tempdir().unwrap();
        let alice = save_identity(&dir);
        let key = Key::new(dir.path(), MINUTE);
        assert_eq!(usable(&key, START), None);

        key.unlock_at(START, &passphrase("secret")).unwrap();
        assert_eq!(usable(&key, START), Some(alice));
        let almost = START + MINUTE * 15 - Duration::from_millis(1);
        assert_eq!(usable(&key, almost), Some(alice));
        // Using it didn't give it more time, but entering the passphrase does.
        assert_eq!(usable(&key, START + MINUTE * 15), None);
        assert!(key.unlocked.lock().unwrap().is_none());

        key.unlock_at(START, &passphrase("secret")).unwrap();
        key.unlock_at(almost, &passphrase("secret")).unwrap();
        assert_eq!(usable(&key, START + MINUTE * 29), Some(alice));
        assert_eq!(usable(&key, almost + MINUTE * 15), None);
    }

    #[test]
    fn a_new_setting_applies_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let alice = save_identity(&dir);
        let key = Key::new(dir.path(), MINUTE);
        key.unlock_at(START, &passphrase("secret")).unwrap();
        set_minutes(&dir, 30);
        assert_eq!(usable(&key, START + MINUTE * 29), Some(alice));
        set_minutes(&dir, 2);
        assert_eq!(usable(&key, START + MINUTE), Some(alice));
        assert_eq!(usable(&key, START + MINUTE * 2), None);
        // It is gone, so more time doesn't bring it back.
        set_minutes(&dir, 30);
        assert_eq!(usable(&key, START + MINUTE * 2), None);
    }

    #[test]
    fn a_wrong_passphrase_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::new(dir.path(), MINUTE);
        let error = key.unlock(&passphrase("secret")).unwrap_err();
        assert!(error.to_string().contains("no identity"), "{error}");

        let alice = save_identity(&dir);
        let error = key.unlock_at(START, &passphrase("wrong")).unwrap_err();
        assert_eq!(error.to_string(), "the passphrase is wrong");
        assert_eq!(usable(&key, START), None);

        key.unlock_at(START, &passphrase("secret")).unwrap();
        assert!(key.unlock_at(START, &passphrase("wrong")).is_err());
        assert_eq!(usable(&key, START), Some(alice));
    }

    #[test]
    fn a_key_that_isnt_the_saved_one_any_more_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        save_identity(&dir);
        let key = Key::new(dir.path(), MINUTE);
        for replace in [true, false] {
            key.unlock_at(START, &passphrase("secret")).unwrap();
            fs::remove_file(dir.path().join("identity")).unwrap();
            if replace {
                save_identity(&dir);
            }
            assert_eq!(usable(&key, START), None);
        }
    }

    #[test]
    fn a_key_is_wiped_if_nothing_says_how_long_it_can_be_used() {
        let dir = tempfile::tempdir().unwrap();
        save_identity(&dir);
        let key = Key::new(dir.path(), MINUTE);
        key.unlock(&passphrase("secret")).unwrap();
        key.wipe_if_locked();
        assert!(key.unlocked.lock().unwrap().is_some());

        fs::write(dir.path().join("config"), "damaged").unwrap();
        assert!(key.with(|_| ()).is_err());
        assert!(key.unlocked.lock().unwrap().is_none());
    }
}
