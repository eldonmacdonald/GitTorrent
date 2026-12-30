//! What new commits show about the user.

use std::env;
use std::error::Error;
use std::path::Path;

use gittorrent_core::identity::{LockedIdentity, Profile};
use gittorrent_gitio::repo::Repo;
use gittorrent_gitio::settings::{Author, Settings};

/// Updates what all of this node's repos use, after a change of identity or of
/// where GitTorrent is installed.
pub fn update(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let identity = LockedIdentity::load(data_dir)?;
    save(
        data_dir,
        &author(identity.as_ref().map(LockedIdentity::profile)),
    )
}

/// Makes new commits and tags in a repo use this node's identity, or a placeholder
/// if it has none, and hides when they were made and by whom they are signed.
/// Returns what to tell the user.
pub fn protect(data_dir: &Path, repo: &Repo) -> Result<String, Box<dyn Error>> {
    let identity = LockedIdentity::load(data_dir)?;
    let author = author(identity.as_ref().map(LockedIdentity::profile));
    save(data_dir, &author)?;
    Settings::new(data_dir)
        .apply(repo, &author)
        .map_err(|error| format!("can't change this repo's settings: {error}"))?;
    Ok(describe(&author, identity.is_some()))
}

fn save(data_dir: &Path, author: &Author) -> Result<(), Box<dyn Error>> {
    // All programs are in the same folder.
    let program = env::current_exe()?.with_file_name("gittorrent");
    Ok(Settings::new(data_dir).save(author, &program)?)
}

fn author(identity: Option<&Profile>) -> Author {
    identity.map_or_else(Author::placeholder, |identity| Author {
        name: identity.nickname.to_string(),
        email: identity.email(),
    })
}

fn describe(author: &Author, has_identity: bool) -> String {
    let mut text = format!("New commits here are by {author}, without a time or signature.");
    if !has_identity {
        text += " To use a name of your own, run: gittorrent identity create";
    }
    text
}

#[cfg(test)]
mod tests {
    use gittorrent_core::identity::{Identity, Nickname};

    use super::*;

    #[test]
    fn commits_are_by_the_identity_or_else_by_a_placeholder() {
        let alice = Identity::generate(Nickname::parse("alice b").unwrap()).unwrap();
        let expected = format!("alice b <{}@gittorrent.invalid>", alice.public_key());
        let named = author(Some(&alice.profile()));
        assert_eq!(named.to_string(), expected);
        let text = describe(&named, true);
        assert!(text.contains(&expected), "{text}");
        assert!(!text.contains("identity create"), "{text}");

        let expected = "anonymous <anonymous@gittorrent.invalid>";
        assert_eq!(author(None).to_string(), expected);
        let text = describe(&author(None), false);
        assert!(text.contains(expected), "{text}");
        assert!(text.contains("gittorrent identity create"), "{text}");
    }
}
