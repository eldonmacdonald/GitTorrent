//! Copies the identity to a file and back, so that losing a computer doesn't mean
//! losing the key.

use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf, absolute};

use gittorrent::{commits, passphrase};
use gittorrent_core::identity::LockedIdentity;

/// Asks for a file to write the first backup to, until that works or the user
/// skips it.
pub fn offer(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    println!("Make a backup now. If you lose this computer or its files, your key can't be");
    println!("recovered without one. The backup is encrypted with your passphrase.");
    loop {
        print!("File for the backup, or just press Enter to skip this: ");
        io::stdout().flush()?;
        let mut line = Vec::new();
        io::stdin().lock().read_until(b'\n', &mut line)?;
        if line.pop_if(|byte| *byte == b'\n').is_none() {
            // The input ended, so nobody pressed Enter.
            println!();
        }
        if line.is_empty() {
            println!("There is no backup yet. To make one, run: gittorrent identity export <file>");
            return Ok(());
        }
        let file = expand_home(OsString::from_vec(line), env::var_os("HOME").as_deref());
        match export(data_dir, &file) {
            Ok(()) => return Ok(()),
            Err(error) => println!("That didn't work: {error}"),
        }
    }
}

/// Does what a shell does with a path that starts with `~/`.
fn expand_home(path: OsString, home: Option<&OsStr>) -> PathBuf {
    let path = PathBuf::from(path);
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) => Path::new(home).join(rest),
        _ => path,
    }
}

pub fn export(data_dir: &Path, file: &Path) -> Result<(), Box<dyn Error>> {
    let identity = crate::load_identity(data_dir)?;
    let file = absolute(file)?;
    identity.export(&file)?;
    println!("Saved a backup in {}", file.display());
    println!("Keep it somewhere other than on this computer. Whoever finds it can read your");
    println!("nickname and fingerprint, but can't act as you without your passphrase.");
    println!("To restore it, run: gittorrent identity import <file>");
    Ok(())
}

pub fn import(data_dir: &Path, file: &Path) -> Result<(), Box<dyn Error>> {
    let backup = LockedIdentity::read_backup(file)?;
    let existing = LockedIdentity::load(data_dir)?;
    if let Some(existing) = &existing
        && existing.profile().key != backup.profile().key
    {
        crate::print_identity(existing.profile());
        return Err(
            "this node already has the identity above, which is a different one, so nothing was changed"
                .into(),
        );
    }

    // Until this has worked, nothing shows that the backup is genuine.
    let passphrase = passphrase::read("Passphrase of the backup: ")?;
    backup
        .unlock(&passphrase)
        .map_err(|error| format!("{error}, or the backup is damaged, so nothing was changed"))?;
    if existing.is_some() {
        println!("The backup works. This node already has this identity, so nothing was changed.");
    } else {
        backup.save(data_dir)?;
        println!("Imported your identity.");
        // Repos that were cloned before now use it too.
        commits::update(data_dir)?;
    }
    crate::print_identity(backup.profile());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_can_start_in_the_home_folder() {
        let home = Some(OsStr::new("/home/a"));
        for (path, expected) in [
            ("~/usb/backup", "/home/a/usb/backup"),
            ("/usb/~/backup", "/usb/~/backup"),
            ("backup", "backup"),
            ("~backup", "~backup"),
        ] {
            assert_eq!(expand_home(path.into(), home), Path::new(expected));
        }
        assert_eq!(expand_home("~/b".into(), None), Path::new("~/b"));
    }
}
