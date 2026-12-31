//! Asks what to do with the history that a repo has before it is shared, because that can
//! name people who never agreed to be published.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::io::{self, BufRead, IsTerminal, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use gittorrent_core::identity::Profile;
use gittorrent_core::records::RepoId;
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::repo::{Repo, Snapshot};
use gittorrent_gitio::sanitize::{Cleaned, clean_all, find_people, squash};
use gittorrent_gitio::settings::Author;

use crate::commits::author;
use crate::links::printable;
use crate::warnings;

/// What the names start with under which the original history stays in the user's repo.
/// These aren't branches or tags, so not even `git push --mirror` publishes them.
pub(crate) const KEPT: &str = "refs/gittorrent/original-";

const CHOICES: &str = "Choose how to share this history:
  squash   One new commit for each branch, with its newest files. Leaves out all older commits, and all tags.
  scrub    The same commits and tags, but all under your GitTorrent name, without exact times and signatures. Their messages and files stay the same, their hashes don't.
  publish  Everything as it is, with all of the above. You can't take that back.
";
const QUESTION: &str = "Type squash, scrub or publish: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Squash,
    Scrub,
    Publish,
}

/// The history to share, as the user wants it.
pub struct Prepared {
    pub snapshot: Snapshot,
    pub original: Original,
}

/// What the branches and tags that will change are now.
#[derive(Debug, PartialEq, Eq)]
pub struct Original {
    changes: Vec<Change>,
}

#[derive(Debug, PartialEq, Eq)]
struct Change {
    /// The full name of a branch or tag.
    name: String,
    old: String,
    /// `None` to delete it.
    new: Option<String>,
}

/// Shows whom and what this history names, and asks how to share it. This can save new
/// commits and tags in the repo, but doesn't change any branches and tags yet. An error
/// means that nothing may be published.
pub fn prepare(
    repo: &Repo,
    identity: &Profile,
    snapshot: Snapshot,
) -> Result<Prepared, Box<dyn Error>> {
    if io::stderr().is_terminal() {
        eprintln!("Reading the history. This takes a while if it is long...");
    }
    let author = author(Some(identity));
    let tips: Vec<_> = snapshot.refs.values().map(String::as_str).collect();
    let objects = repo.new_commits_and_tags(&tips, &[])?;
    let mut people = BTreeMap::new();
    for object in &objects {
        find_people(&object.content, &mut people);
    }
    let warning = warnings::find(repo, &author, &objects)?;
    eprint!("{}{warning}{CHOICES}", describe_people(&people, &author));
    let choice = ask(&mut io::stdin().lock(), &mut io::stderr())?
        .ok_or("nothing was shared, because you chose neither squash, scrub nor publish")?;

    if choice != Choice::Publish && repo.is_rebasing()? {
        return Err("git rebase or git am has stopped halfway here, and needs the old commits. Finish or abort that first".into());
    }
    let (new, refs) = match choice {
        Choice::Publish => (Vec::new(), snapshot.refs.clone()),
        Choice::Scrub => scrub_all(objects, &snapshot.refs, &author)?,
        Choice::Squash => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            squash_all(&objects, &snapshot.refs, &author, now)?
        }
    };
    repo.save(&new.iter().collect::<Vec<_>>())?;
    Ok(Prepared {
        original: Original {
            changes: compare(&snapshot.refs, &refs),
        },
        snapshot: Snapshot { refs, ..snapshot },
    })
}

type Refs = BTreeMap<String, String>;

/// Returns the commits and tags that replace others, and all branches and tags.
fn scrub_all(
    objects: Vec<Object>,
    refs: &Refs,
    author: &Author,
) -> io::Result<(Vec<Object>, Refs)> {
    let cleaned = clean_all(objects, author)?;
    let renamed: HashMap<_, _> = cleaned
        .iter()
        .map(|Cleaned { old, new }| (&old.hash, &new.hash))
        .collect();
    let rename = |hash| (*renamed.get(hash).unwrap_or(&hash)).clone();
    let refs = refs
        .iter()
        .map(|(name, hash)| (name.clone(), rename(hash)))
        .collect();
    Ok((cleaned.into_iter().map(|c| c.new).collect(), refs))
}

/// Returns a new commit for each branch, and all branches. No tags are left.
fn squash_all(
    objects: &[Object],
    refs: &Refs,
    author: &Author,
    now: u64,
) -> io::Result<(Vec<Object>, Refs)> {
    // Branches with the same files get the same commit.
    let mut commits = BTreeMap::new();
    let mut branches = Refs::new();
    for (name, hash) in refs
        .iter()
        .filter(|(name, _)| name.starts_with("refs/heads/"))
    {
        let old = objects.iter().find(|object| object.hash == *hash);
        let old = old.ok_or_else(|| io::Error::other(format!("git didn't list {name}")))?;
        let new = squash(old, author, now)?;
        branches.insert(name.clone(), new.hash.clone());
        commits.insert(new.hash.clone(), new);
    }
    Ok((commits.into_values().collect(), branches))
}

fn compare(old: &Refs, new: &Refs) -> Vec<Change> {
    old.iter()
        .filter(|(name, hash)| new.get(*name) != Some(hash))
        .map(|(name, hash)| Change {
            name: name.clone(),
            old: hash.clone(),
            new: new.get(name).cloned(),
        })
        .collect()
}

impl Original {
    /// Moves the user's branches and tags to what is shared, and keeps the original ones
    /// under other names. Returns what to tell the user, if anything has changed. An error
    /// means that nothing has.
    pub fn set_aside(&self, repo: &Repo, id: RepoId) -> io::Result<Option<String>> {
        let Some(first) = self.changes.first() else {
            return Ok(None);
        };
        // The same repo can be shared again later, under another ID.
        let folder = format!("{KEPT}{}", &id.to_string()[..8]);
        let kept = |change: &Change| change.name.replacen("refs", &folder, 1);
        let nothing = "0".repeat(first.old.len());
        let local = repo.local_refs()?;
        let names: Vec<_> = self.changes.iter().map(kept).collect();
        let mut moves = Vec::new();
        for (change, kept) in self.changes.iter().zip(&names) {
            let Change { name, old, new } = change;
            moves.push((kept.as_str(), old.as_str(), nothing.as_str()));
            // One that only points to another branch moves with that.
            if local.contains_key(name) {
                moves.push((name, new.as_deref().unwrap_or(&nothing), old));
            }
        }
        repo.move_refs(&moves, "gittorrent: init")?;
        Ok(Some(format!(
            "The original history is not shared, and stays only in this repo. What was {} is now {}. To list everything that was kept, run: git for-each-ref {folder}",
            printable(&first.name),
            printable(&names[0]),
        )))
    }
}

fn describe_people(people: &BTreeMap<String, BTreeSet<&str>>, author: &Author) -> String {
    let mut text =
        "The history that you are about to share names these authors, committers and taggers:\n"
            .to_owned();
    let ours = author.to_string();
    for (person, roles) in people {
        let roles: Vec<_> = roles.iter().copied().collect();
        text += &format!("  {} ({})", printable(person), roles.join(", "));
        text += if *person == ours {
            ", which is your GitTorrent name\n"
        } else {
            "\n"
        };
    }
    text
}

/// Asks until there is a clear answer. Returns `None` if there are no more answers.
fn ask(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<Option<Choice>> {
    loop {
        write!(output, "{QUESTION}")?;
        output.flush()?;
        let mut answer = Vec::new();
        input.read_until(b'\n', &mut answer)?;
        if answer.last() != Some(&b'\n') {
            // Otherwise, whatever comes next would be on the same line.
            writeln!(output)?;
        }
        if answer.is_empty() {
            return Ok(None);
        }
        match answer.trim_ascii().to_ascii_lowercase().as_slice() {
            b"squash" => return Ok(Some(Choice::Squash)),
            b"scrub" => return Ok(Some(Choice::Scrub)),
            b"publish" => return Ok(Some(Choice::Publish)),
            _ => writeln!(
                output,
                "Nothing is shared until you type one of these words."
            )?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> Author {
        Author {
            name: "alice".to_owned(),
            email: "ab@gittorrent.invalid".to_owned(),
        }
    }

    fn object(hash: &str, is_tag: bool, content: &str) -> Object {
        Object {
            hash: hash.repeat(40),
            is_tag,
            content: content.as_bytes().to_owned(),
        }
    }

    /// Two commits, of which only the second is by someone else, and a tag on that.
    fn objects() -> Vec<Object> {
        let us = "alice <ab@gittorrent.invalid> 0 +0000";
        let parent = "a".repeat(40);
        let (tip, real) = ("b".repeat(40), "Real <real@x> 5 +0530");
        vec![
            object(
                "a",
                false,
                &format!("tree 1\nauthor {us}\ncommitter {us}\n\none\n"),
            ),
            object(
                "b",
                false,
                &format!("tree 2\nparent {parent}\nauthor {real}\ncommitter {us}\n\ntwo\n"),
            ),
            object(
                "c",
                true,
                &format!("object {tip}\ntype commit\ntag v1\ntagger {real}\n\nv1\n"),
            ),
        ]
    }

    fn refs(refs: &[(&str, &str)]) -> Refs {
        let refs = refs.iter();
        refs.map(|(name, hash)| (format!("refs/{name}"), hash.repeat(40)))
            .collect()
    }

    /// Two branches have the same commit.
    fn all_refs() -> Refs {
        refs(&[
            ("heads/copy", "b"),
            ("heads/main", "b"),
            ("heads/old", "a"),
            ("tags/plain", "a"),
            ("tags/v1", "c"),
        ])
    }

    fn try_ask(input: &str) -> (Option<Choice>, String) {
        let mut output = Vec::new();
        let choice = ask(&mut input.as_bytes(), &mut output).unwrap();
        (choice, String::from_utf8(output).unwrap())
    }

    #[test]
    fn only_a_whole_word_is_a_choice() {
        for (input, expected) in [
            ("squash\n", Choice::Squash),
            ("scrub\n", Choice::Scrub),
            ("publish\n", Choice::Publish),
            (" Scrub \r\nsquash\n", Choice::Scrub),
            ("publish", Choice::Publish),
        ] {
            let (choice, output) = try_ask(input);
            assert_eq!(choice, Some(expected), "{input:?}");
            assert_eq!(output.matches(QUESTION).count(), 1, "{output}");
        }
    }

    #[test]
    fn anything_else_asks_again_and_there_is_no_default() {
        let bad = [
            "",
            " ",
            "y",
            "yes",
            "s",
            "p",
            "1",
            "squash scrub",
            "publish as is",
        ];
        for bad in bad {
            let (choice, output) = try_ask(&format!("{bad}\n\nsquash\n"));
            assert_eq!(choice, Some(Choice::Squash), "{bad:?}");
            assert_eq!(output.matches(QUESTION).count(), 3, "{output}");
            // Without another answer, nothing is chosen.
            let (choice, output) = try_ask(&format!("{bad}\n"));
            assert_eq!(choice, None, "{bad:?}");
            assert!(output.ends_with(&format!("{QUESTION}\n")), "{output}");
        }
        assert_eq!(try_ask("").0, None);
    }

    #[test]
    fn the_list_has_everyone_and_cant_change_the_terminal() {
        let mut people = BTreeMap::new();
        for object in objects() {
            find_people(&object.content, &mut people);
        }
        people.insert("\u{1b}[2J\u{202e} <x@x>".to_owned(), ["author"].into());
        let expected =
            "The history that you are about to share names these authors, committers and taggers:
  \\u{1b}[2J\\u{202e} <x@x> (author)
  Real <real@x> (author, tagger)
  alice <ab@gittorrent.invalid> (author, committer), which is your GitTorrent name
";
        assert_eq!(describe_people(&people, &alice()), expected);
        // However many there are.
        let many = (0..1000).map(|n| (format!("{n} <{n}@x>"), ["author"].into()));
        let text = describe_people(&many.collect(), &alice());
        assert_eq!(text.lines().count(), 1001);
    }

    #[test]
    fn a_scrub_changes_only_what_shows_something() {
        let before = all_refs();
        let (new, after) = scrub_all(objects(), &before, &alice()).unwrap();
        assert_eq!(new.len(), 2);
        let (commit, tag) = (&new[0].hash, &new[1].hash);
        assert!(!new[0].is_tag && new[1].is_tag);
        let changes = compare(&before, &after);
        let changes: Vec<_> = changes
            .iter()
            .map(|change| (change.name.as_str(), change.new.as_ref()))
            .collect();
        let expected = [
            ("refs/heads/copy", Some(commit)),
            ("refs/heads/main", Some(commit)),
            ("refs/tags/v1", Some(tag)),
        ];
        assert_eq!(changes, expected);
        assert_eq!(after.len(), before.len());
        assert_eq!(after["refs/heads/old"], before["refs/heads/old"]);
    }

    #[test]
    fn a_squash_leaves_one_commit_for_each_branch_and_no_tags() {
        let before = all_refs();
        let (new, after) = squash_all(&objects(), &before, &alice(), 0).unwrap();
        let names: Vec<_> = after.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["refs/heads/copy", "refs/heads/main", "refs/heads/old"]
        );
        // Those with the same files are at the same commit.
        assert_eq!(new.len(), 2);
        assert_eq!(after["refs/heads/copy"], after["refs/heads/main"]);
        for commit in &new {
            let content = String::from_utf8_lossy(&commit.content);
            assert!(
                !content.contains("parent") && !content.contains("Real"),
                "{content}"
            );
        }
        let changes = compare(&before, &after);
        assert_eq!(changes.len(), before.len());
        assert!(
            changes
                .iter()
                .all(|c| c.new.is_none() == c.name.starts_with("refs/tags/"))
        );

        let unknown = refs(&[("heads/main", "d")]);
        assert!(squash_all(&objects(), &unknown, &alice(), 0).is_err());
    }

    #[test]
    fn publishing_as_it_is_changes_nothing() {
        assert_eq!(compare(&all_refs(), &all_refs()), []);
    }
}
