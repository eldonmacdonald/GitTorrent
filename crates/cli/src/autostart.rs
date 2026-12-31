//! Starts the daemon when the user logs in, through a service of systemd's user manager.
//! It is off until the user turns it on.

use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use gittorrent_core::files::{create_private_dir, describe};

use crate::default_data_dir;
use crate::local::{Files, program};

/// This exists only if systemd runs this computer.
const SYSTEMD: &str = "/run/systemd/system";

/// Makes the daemon of this data folder start at each login from the next one on.
pub fn turn_on(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let program = program()?;
    if !Path::new(SYSTEMD).is_dir() {
        return Err(format!(
            "this works only on computers that use systemd. On this one, add the following command to those that run when you log in: {} daemon run",
            program.display()
        )
        .into());
    }
    let files = Files::new(data_dir);
    // Otherwise, systemd couldn't write the log there.
    create_private_dir(&files.dir).map_err(|e| describe(e, "can't create", &files.dir))?;
    Service::new(data_dir)?.install(&describe_service(data_dir, &program, &files.log)?)?;
    Ok(())
}

/// Undoes `turn_on`. A daemon that is running isn't stopped.
pub fn turn_off(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    Ok(Service::new(data_dir)?.remove()?)
}

pub fn is_on(data_dir: &Path) -> Result<bool, Box<dyn Error>> {
    Ok(Service::new(data_dir)?.is_installed())
}

/// The files that tell systemd about the daemon of one data folder.
struct Service {
    name: String,
    /// Where systemd may look for them.
    dirs: Vec<PathBuf>,
}

impl Service {
    fn new(data_dir: &Path) -> Result<Self, String> {
        let home = env::var_os("HOME").map(PathBuf::from);
        let home = home
            .filter(|home| home.is_absolute())
            .ok_or("HOME must be set to the full path of your home folder")?;
        let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        Ok(Self::of(data_dir, &home, config))
    }

    fn of(data_dir: &Path, home: &Path, config: Option<PathBuf>) -> Self {
        let mut dirs = vec![home.join(".config")];
        // Systemd uses this one instead, but only if it was already set when the user logged
        // in. A shell can't tell, so the files are in both.
        dirs.extend(config.filter(|dir| dir.is_absolute() && *dir != dirs[0]));
        for dir in &mut dirs {
            dir.push("systemd/user");
        }
        let name = if data_dir == default_data_dir(home) {
            "gittorrent.service".to_owned()
        } else {
            // Every data folder has a daemon of its own.
            format!("gittorrent{}.service", escape_name(data_dir))
        };
        Self { name, dirs }
    }

    /// Each service itself, and the link that makes systemd start it at login.
    fn files(&self) -> impl Iterator<Item = (PathBuf, PathBuf)> {
        self.dirs.iter().map(|dir| {
            let link = dir.join("default.target.wants").join(&self.name);
            (dir.join(&self.name), link)
        })
    }

    fn install(&self, content: &str) -> io::Result<()> {
        for (service, link) in self.files() {
            let dir = link.parent().unwrap();
            fs::create_dir_all(dir).map_err(|e| describe(e, "can't create", dir))?;
            fs::write(&service, content).map_err(|e| describe(e, "can't write", &service))?;
            delete(&link)?;
            symlink(&service, &link).map_err(|e| describe(e, "can't create", &link))?;
        }
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        for (service, link) in self.files() {
            delete(&link)?;
            delete(&service)?;
        }
        Ok(())
    }

    fn is_installed(&self) -> bool {
        self.files().any(|(_, link)| link.is_symlink())
    }
}

fn delete(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(describe(e, "can't delete", path)),
        _ => Ok(()),
    }
}

/// Turns a full path into a part of a service's name, in the way that systemd does.
fn escape_name(path: &Path) -> String {
    let escape = |&byte: &u8| match byte {
        b'/' => "-".to_owned(),
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' => char::from(byte).to_string(),
        _ => format!("\\x{byte:02x}"),
    };
    path.as_os_str().as_bytes().iter().map(escape).collect()
}

/// The content of the service's file. The output goes to the same log as when a command
/// starts the daemon. By default, systemd would add it to the system's own log, which
/// keeps the IDs of repos and the times for long.
fn describe_service(data_dir: &Path, program: &Path, log: &Path) -> Result<String, String> {
    let (data_dir, program, log) = (plain(data_dir)?, plain(program)?, plain(log)?);
    Ok(format!(
        "# `gittorrent daemon autostart on` made this, and `gittorrent daemon autostart off` deletes it.
[Unit]
Description=GitTorrent, which shares your git repos through Tor

[Service]
Environment={}
ExecStart={} daemon run
StandardOutput=truncate:{}
StandardError=inherit

[Install]
WantedBy=default.target
",
        quote(&format!("GITTORRENT_HOME={data_dir}")),
        quote(program),
        log.replace('%', "%%"),
    ))
}

/// Refuses what could end a line in the file early, or can't be in it at all.
fn plain(path: &Path) -> Result<&str, String> {
    let text = path
        .to_str()
        .filter(|text| !text.contains(char::is_control));
    text.ok_or_else(|| {
        format!("systemd can't use the path {path:?}, because it contains unusual characters")
    })
}

/// Keeps systemd from giving any character a special meaning.
fn quote(text: &str) -> String {
    let text = text.replace('\\', r"\\").replace('"', "\\\"");
    format!("\"{}\"", text.replace('%', "%%"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/a";

    fn name(data_dir: &str) -> String {
        Service::of(Path::new(data_dir), Path::new(HOME), None).name
    }

    #[test]
    fn each_data_folder_has_a_service_of_its_own() {
        assert_eq!(
            name("/home/a/.local/share/gittorrent"),
            "gittorrent.service"
        );
        assert_eq!(name("/tmp/node_1"), "gittorrent-tmp-node_1.service");
        // Without the code, this would be the same as `/tmp/a/b`.
        assert_eq!(name("/tmp/a-b"), r"gittorrent-tmp-a\x2db.service");
        assert_eq!(name("/tmp/é %"), r"gittorrent-tmp-\xc3\xa9\x20\x25.service");
    }

    #[test]
    fn it_is_in_every_folder_that_systemd_may_use() {
        let dirs = |config: Option<&str>| {
            let config = config.map(PathBuf::from);
            Service::of(Path::new("/node"), Path::new(HOME), config).dirs
        };
        let usual = PathBuf::from("/home/a/.config/systemd/user");
        for config in [None, Some(""), Some("relative"), Some("/home/a/.config")] {
            assert_eq!(dirs(config), std::slice::from_ref(&usual), "{config:?}");
        }
        assert_eq!(dirs(Some("/other")), [usual, "/other/systemd/user".into()]);
    }

    #[test]
    fn it_can_be_installed_and_removed_again_and_again() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let service = Service::of(Path::new("/node"), dir.path(), Some(config));
        assert!(!service.is_installed());
        service.remove().unwrap();

        for content in ["old", "new"] {
            service.install(content).unwrap();
            assert!(service.is_installed());
            for (file, link) in service.files() {
                assert_eq!(fs::read_link(&link).unwrap(), file);
                assert_eq!(fs::read_to_string(&link).unwrap(), content);
            }
        }
        // Another service there stays.
        let (file, _) = service.files().next().unwrap();
        let other = file.with_file_name("other.service");
        fs::write(&other, "").unwrap();
        for _ in 0..2 {
            service.remove().unwrap();
            assert!(!service.is_installed());
            for (file, link) in service.files() {
                assert!(!file.exists() && !link.is_symlink());
            }
        }
        assert!(other.exists());
    }

    #[test]
    fn unusual_paths_keep_their_meaning_or_are_refused() {
        let describe = |dir: &str| {
            let log = Path::new(dir).join("log");
            describe_service(Path::new(dir), Path::new("/my bin/gittorrent"), &log)
        };
        let service = describe(r#"/100% "a"\b"#).unwrap();
        for line in [
            r#"Environment="GITTORRENT_HOME=/100%% \"a\"\\b""#,
            r#"ExecStart="/my bin/gittorrent" daemon run"#,
            r#"StandardOutput=truncate:/100%% "a"\b/log"#,
        ] {
            assert!(service.lines().any(|l| l == line), "{service}");
        }
        assert!(describe("/a\nExecStart=/bin/other").is_err());
    }
}
