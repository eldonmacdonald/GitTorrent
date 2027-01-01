//! What the programs `gittorrent` and `git-remote-gittorrent` have in common.

pub mod autostart;
pub mod commits;
pub mod daemon;
#[cfg(feature = "test-fast")]
mod fast;
pub mod fetch;
pub mod history;
pub mod links;
pub mod local;
pub mod passphrase;
pub mod patches;
pub mod progress;
pub mod push;
pub mod review;
pub mod scrub;
pub mod seed;
pub mod sending;
pub mod stop;
pub mod submit;
pub mod sync;
pub mod terminal;
#[cfg(feature = "test-transport")]
mod test_network;
mod unlocked;
pub mod warnings;

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Where this node keeps its data.
pub fn data_dir() -> Result<PathBuf, String> {
    choose_data_dir(env::var_os("GITTORRENT_HOME"), env::var_os("HOME"))
}

/// Takes the values of `GITTORRENT_HOME` and `HOME`.
fn choose_data_dir(
    gittorrent_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, String> {
    let (name, dir) = match gittorrent_home.filter(|dir| !dir.is_empty()) {
        Some(dir) => ("GITTORRENT_HOME", PathBuf::from(dir)),
        None => {
            let home = home.ok_or("HOME is not set. Set GITTORRENT_HOME to a folder to use")?;
            ("HOME", default_data_dir(Path::new(&home)))
        }
    };
    // A relative path would mean a different node in every folder.
    if !dir.is_absolute() {
        return Err(format!("{name} must be a full path, starting with /"));
    }
    Ok(dir)
}

fn default_data_dir(home: &Path) -> PathBuf {
    home.join(".local/share/gittorrent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_is_in_the_home_folder_by_default() {
        let expected = PathBuf::from("/home/a/.local/share/gittorrent");
        assert_eq!(
            choose_data_dir(None, Some("/home/a".into())),
            Ok(expected.clone())
        );
        assert_eq!(
            choose_data_dir(Some("".into()), Some("/home/a".into())),
            Ok(expected)
        );
    }

    #[test]
    fn gittorrent_home_replaces_the_default() {
        assert_eq!(
            choose_data_dir(Some("/node".into()), Some("/home/a".into())),
            Ok("/node".into())
        );
        assert_eq!(
            choose_data_dir(Some("/node".into()), None),
            Ok("/node".into())
        );
    }

    #[test]
    fn data_dir_must_be_known_and_absolute() {
        assert!(choose_data_dir(None, None).is_err());
        assert!(choose_data_dir(None, Some("home".into())).is_err());
        assert!(choose_data_dir(Some("node".into()), Some("/home/a".into())).is_err());
    }
}
