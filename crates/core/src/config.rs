//! This node's settings, which `gittorrent config` lists and changes.

use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use crate::files::{create_private_dir, describe, write_private};

const FILE_NAME: &str = "config";
/// A day. Beyond that, the key would hardly ever be locked.
const MAX_UNLOCK_MINUTES: u32 = 24 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// How long the key stays unlocked after the passphrase was entered.
    pub unlock_minutes: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self { unlock_minutes: 15 }
    }
}

/// Writes each setting on its own line, with its value after a space.
impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "unlock-minutes {}", self.unlock_minutes)
    }
}

impl Config {
    /// Changes one setting, or returns why it can't have this value.
    pub fn set(&mut self, setting: &str, value: &str) -> Result<(), String> {
        match setting {
            "unlock-minutes" => {
                let minutes = value.parse().ok();
                self.unlock_minutes = minutes
                    .filter(|minutes| (1..=MAX_UNLOCK_MINUTES).contains(minutes))
                    .ok_or_else(|| {
                        format!("unlock-minutes must be a whole number from 1 to {MAX_UNLOCK_MINUTES}, not {value:?}")
                    })?;
            }
            _ => {
                return Err(format!(
                    "there is no setting {setting:?}. To list them all, run: gittorrent config"
                ));
            }
        }
        Ok(())
    }

    /// Reads the settings in `data_dir`. Those that were never changed have their
    /// default value.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join(FILE_NAME);
        let contents = match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            result => result.map_err(|e| describe(e, "can't read", &path))?,
        };
        let mut config = Self::default();
        for line in contents.lines() {
            let (setting, value) = line.split_once(' ').unwrap_or((line, ""));
            config.set(setting, value).map_err(|reason| {
                let error = io::Error::new(ErrorKind::InvalidData, reason);
                describe(error, "can't use the settings in", &path)
            })?;
        }
        Ok(config)
    }

    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        let path = data_dir.join(FILE_NAME);
        create_private_dir(data_dir)
            .and_then(|()| write_private(&path, self.to_string().as_bytes()))
            .map_err(|e| describe(e, "can't write", &path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_stays_unlocked_for_15_minutes_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.to_string(), "unlock-minutes 15\n");
    }

    #[test]
    fn loads_what_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("new");
        for value in ["1", "30", "1440"] {
            let mut config = Config::default();
            config.set("unlock-minutes", value).unwrap();
            config.save(&data_dir).unwrap();
            assert_eq!(config.to_string(), format!("unlock-minutes {value}\n"));
            assert_eq!(Config::load(&data_dir).unwrap(), config);
        }
    }

    #[test]
    fn refuses_other_values_and_settings_and_changes_nothing() {
        let mut config = Config::default();
        for value in ["", "0", "-1", "1.5", "1441", "99999999999", "5 ", "ten"] {
            let reason = config.set("unlock-minutes", value).unwrap_err();
            assert!(reason.contains("from 1 to 1440"), "{reason}");
        }
        let reason = config.set("unlock-minute", "5").unwrap_err();
        assert!(reason.contains("gittorrent config"), "{reason}");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn reports_a_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        for contents in ["unlock-minutes", "unlock-minutes 0\n", "other 5\n", "\n"] {
            fs::write(dir.path().join(FILE_NAME), contents).unwrap();
            let error = Config::load(dir.path()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{contents:?}");
        }
    }
}
