//! What new commits show about the user.

use std::collections::{BTreeSet, HashSet};
use std::env;
use std::error::Error;
use std::io;
use std::path::Path;

use gittorrent_core::identity::{LockedIdentity, Profile};
use gittorrent_core::records::State;
use gittorrent_core::store::Store;
use gittorrent_gitio::count::list_commits_and_tags;
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::repo::Repo;
use gittorrent_gitio::sanitize::{Detail, find_details};
use gittorrent_gitio::settings::{Author, Settings};

use crate::fetch;
use crate::links::printable;

/// How much of a commit's title an error shows.
const MAX_TITLE: usize = 50;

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

/// Fails if publishing the commits and tags in `new` would show more about the user than
/// their `identity`. What was published up to the `official` state is exempt.
pub fn check_new(
    store: &Store,
    identity: &Profile,
    new: &[Object],
    official: &State,
) -> Result<(), Box<dyn Error>> {
    let author = author(Some(identity));
    let details = |object: &Object| find_details(&object.content, &author);
    let mut revealing: Vec<_> = new.iter().map(|object| (object, details(object))).collect();
    revealing.retain(|(_, details)| !details.is_empty());
    let has_all = leave_out_published(store, official, &mut revealing)?;
    if revealing.is_empty() {
        return Ok(());
    }
    Err(describe_revealing(&revealing, has_all).into())
}

/// Leaves out the commits and tags that were ever published up to this state. This can be
/// from before a branch was deleted or replaced, or the repo doesn't have the newest
/// commits. Returns whether this computer has everything that was published.
pub(crate) fn leave_out_published<T>(
    store: &Store,
    official: &State,
    objects: &mut Vec<(&Object, T)>,
) -> io::Result<bool> {
    // Reading all of it takes a while.
    let Some((first, _)) = objects.first() else {
        return Ok(true);
    };
    let (published, has_all) = list_published(store, official, first.hash.len() == 64)?;
    objects.retain(|(object, _)| !published.contains(&object.hash));
    Ok(has_all)
}

/// Returns the hashes of all commits and tags that were ever published up to this state,
/// as far as this computer has them, and whether it has them all.
pub(crate) fn list_published(
    store: &Store,
    official: &State,
    is_sha256: bool,
) -> io::Result<(HashSet<String>, bool)> {
    let mut packs = fetch::new_packs(official, None);
    let count = packs.len();
    packs.retain(|&pack| store.pack_path(official.repo, pack).exists());
    let has_all = packs.len() == count;
    let files = packs.iter().map(|&pack| store.pack(official.repo, pack));
    Ok((list_commits_and_tags(files, is_sha256)?, has_all))
}

fn describe_revealing(revealing: &[(&Object, BTreeSet<Detail>)], has_all: bool) -> String {
    let mut text = "nothing was published, because these commits and tags show more about you than your GitTorrent name:\n".to_owned();
    for (object, details) in revealing {
        let details: Vec<_> = details.iter().map(describe_detail).collect();
        let details = details.join(", ");
        text += &format!("  {}: {details}\n", describe_object(object));
    }
    if !has_all {
        text += "This computer doesn't have the whole repo, so some of them may already be published. To find out, run: git fetch\n";
    }
    text + "To clean them, run: gittorrent scrub"
}

/// Such as `commit 1234567890ab (its title)`.
pub(crate) fn describe_object(object: &Object) -> String {
    let hash = short(&object.hash);
    let title = title(object);
    if object.is_tag {
        format!("tag {title} ({hash})")
    } else {
        format!("commit {hash} ({title})")
    }
}

/// The start of a hash, which is enough for git to find it.
pub(crate) fn short(hash: &str) -> &str {
    &hash[..12]
}

/// The first line of a commit's message, or a part of it with at most `max` characters. It
/// can contain any characters.
pub(crate) fn message_title(commit: &Object, max: usize) -> (String, bool) {
    let content = String::from_utf8_lossy(&commit.content);
    let (_, message) = content.split_once("\n\n").unwrap_or_default();
    let title = message.trim_start().lines().next().unwrap_or_default();
    let short: String = title.chars().take(max).collect();
    let is_cut = short.len() < title.len();
    (short, is_cut)
}

/// The name of a tag, or the title of a commit.
pub(crate) fn title(object: &Object) -> String {
    if object.is_tag {
        let content = String::from_utf8_lossy(&object.content);
        let headers = content.split("\n\n").next().unwrap_or_default();
        let name = headers.lines().find_map(|line| line.strip_prefix("tag "));
        return printable(name.unwrap_or_default());
    }
    let (mut short, is_cut) = message_title(object, MAX_TITLE);
    if is_cut {
        short += "...";
    }
    printable(&short)
}

fn describe_detail(detail: &Detail) -> String {
    match detail {
        Detail::Person(person) => format!("another name or email: {}", printable(person)),
        Detail::Time => "an exact time".to_owned(),
        Detail::Timezone(timezone) => format!("the timezone {timezone}"),
        Detail::UnknownDate => "a date in an unknown format".to_owned(),
        Detail::Signature => "a signature".to_owned(),
        Detail::MergedTag => "the signed tag that was merged".to_owned(),
    }
}

fn save(data_dir: &Path, author: &Author) -> Result<(), Box<dyn Error>> {
    // All programs are in the same folder.
    let program = env::current_exe()?.with_file_name("gittorrent");
    Ok(Settings::new(data_dir).save(author, &program)?)
}

pub(crate) fn author(identity: Option<&Profile>) -> Author {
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

    fn object(is_tag: bool, content: &str) -> Object {
        Object {
            hash: "0123456789abcdef".to_owned(),
            is_tag,
            content: content.as_bytes().to_owned(),
        }
    }

    #[test]
    fn an_error_names_each_commit_and_tag_with_every_reason() {
        let commit = object(false, "tree 1\nauthor x\n\nThe title\n\nMore\n");
        let all = [
            Detail::Person("Real O'Name <real@x>".to_owned()),
            Detail::Person("Other <other@x>".to_owned()),
            Detail::Time,
            Detail::Timezone("+0530".to_owned()),
            Detail::UnknownDate,
            Detail::Signature,
            Detail::MergedTag,
        ];
        let tag = object(true, "object 1\ntype commit\ntag v1\ntagger x\n\ntag no\n");
        let revealing = [(&commit, all.into()), (&tag, [Detail::Time].into())];
        let expected = "nothing was published, because these commits and tags show more about you than your GitTorrent name:
  commit 0123456789ab (The title): another name or email: Other <other@x>, another name or email: Real O'Name <real@x>, an exact time, the timezone +0530, a date in an unknown format, a signature, the signed tag that was merged
  tag v1 (0123456789ab): an exact time
To clean them, run: gittorrent scrub";
        assert_eq!(describe_revealing(&revealing, true), expected);

        let text = describe_revealing(&revealing, false);
        assert!(text.contains("may already be published"), "{text}");
        assert!(text.ends_with("run: gittorrent scrub"), "{text}");
    }

    #[test]
    fn an_error_is_short_and_cant_change_the_terminal() {
        let long = format!("tree 1\n\n{}\n", "é".repeat(60));
        let expected = format!("commit 0123456789ab ({}...)", "é".repeat(50));
        assert_eq!(describe_object(&object(false, &long)), expected);
        for empty in ["tree 1\n\n", "tree 1\n", ""] {
            let shown = describe_object(&object(false, empty));
            assert_eq!(shown, "commit 0123456789ab ()");
        }

        let bad = "\u{1b}[2J\r\u{202e}";
        let title = describe_object(&object(false, &format!("tree 1\n\n{bad}")));
        let tag = describe_object(&object(true, &format!("object 1\ntag {bad}\n\n")));
        let person = describe_detail(&Detail::Person(bad.to_owned()));
        for shown in [title, tag, person] {
            assert!(!shown.contains(['\u{1b}', '\r', '\u{202e}']), "{shown}");
        }
    }
}
