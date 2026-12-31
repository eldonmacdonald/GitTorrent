//! Warns about text in new commits that can show who the user is, before a push
//! publishes it.

use std::collections::BTreeSet;
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, BufReader};
use std::mem::discriminant;

use gittorrent_core::identity::Profile;
use gittorrent_core::records::State;
use gittorrent_core::store::Store;
use gittorrent_gitio::pack::Object;
use gittorrent_gitio::repo::Repo;
use gittorrent_gitio::scan::{Clue, LocalNames, Place};
use gittorrent_gitio::settings::Author;
use rustix::process::getuid;
use rustix::system::uname;

use crate::commits::{author, describe_object, leave_out_published};
use crate::links::printable;
use crate::terminal;

/// How many places a warning lists for each commit and kind of clue, so that many of one
/// kind don't hide the others.
const MAX_LISTED: usize = 10;

/// How many characters of a clue or path a warning shows.
const MAX_SHOWN: usize = 200;

const QUESTION: &str = "To publish all of this anyway, type yes: ";

type Clues = BTreeSet<(Clue, Place)>;

/// Describes what all of these commits and tags would show, or returns nothing if there is
/// nothing to warn about.
pub(crate) fn find(repo: &Repo, author: &Author, objects: &[Object]) -> io::Result<String> {
    let clues = repo.scan(objects, &local_names(author))?;
    let mut found: Vec<_> = objects.iter().zip(clues).collect();
    found.retain(|(_, clues)| !clues.is_empty());
    Ok(if found.is_empty() {
        String::new()
    } else {
        list(&found)
    })
}

/// Warns about what the commits and tags in `new` would show, and asks whether to go on.
/// What was published up to the `official` state is exempt. An error means that nothing
/// may be published. With `only_show`, it doesn't ask.
pub fn confirm(
    repo: &Repo,
    store: &Store,
    identity: &Profile,
    new: &[Object],
    official: &State,
    only_show: bool,
) -> Result<(), Box<dyn Error>> {
    let clues = repo.scan(new, &local_names(&author(Some(identity))))?;
    let mut found: Vec<_> = new.iter().zip(clues).collect();
    found.retain(|(_, clues)| !clues.is_empty());
    let has_all = leave_out_published(store, official, &mut found)?;
    if found.is_empty() {
        return Ok(());
    }
    eprint!("{}", describe(&found, has_all));
    if only_show {
        return Ok(());
    }
    let Some(mut terminal) = terminal::open() else {
        return Err("nothing was published, because there is no terminal to ask in whether to go on. To be asked, run this push in a terminal".into());
    };
    let mut input = BufReader::new(terminal.try_clone()?);
    if !terminal::confirm(&mut input, &mut terminal, QUESTION)? {
        return Err("the answer wasn't 'yes', so nothing was published".into());
    }
    Ok(())
}

/// The names of this computer, the user and the home folder.
fn local_names(author: &Author) -> LocalNames {
    let variable = |name| env::var_os(name).map(|value| value.to_string_lossy().into_owned());
    let mut homes: Vec<_> = variable("HOME").into_iter().collect();
    let mut users: Vec<_> = ["USER", "LOGNAME"]
        .into_iter()
        .filter_map(variable)
        .collect();
    // The variables can be missing or changed.
    let accounts = fs::read("/etc/passwd").unwrap_or_default();
    let accounts = String::from_utf8_lossy(&accounts);
    if let Some((user, home)) = find_account(&accounts, getuid().as_raw()) {
        users.push(user.to_owned());
        homes.push(home.to_owned());
    }
    let host = uname().nodename().to_string_lossy().into_owned();
    LocalNames::new(&homes, &users, &[host], author)
}

/// Finds the name and home folder of the user with this ID in `/etc/passwd`.
fn find_account(accounts: &str, id: u32) -> Option<(&str, &str)> {
    let id = id.to_string();
    accounts.lines().find_map(|line| {
        let fields: Vec<_> = line.split(':').collect();
        (fields.len() == 7 && fields[2] == id).then(|| (fields[0], fields[5]))
    })
}

fn describe(found: &[(&Object, Clues)], has_all: bool) -> String {
    let mut text = list(found);
    if !has_all {
        text += "This computer doesn't have the whole repo, so some of this may already be published. To find out, run: git fetch\n";
    }
    text + "Another commit on top can't hide it, because the older ones are published too. To change the newest commit, run: git commit --amend. To change older ones, run: git rebase --interactive\n"
}

fn list(found: &[(&Object, Clues)]) -> String {
    let mut text =
        "warning: these commits and tags contain text that can show who you are:\n".to_owned();
    for (object, clues) in found {
        text += &format!("  {}:\n", describe_object(object));
        let clues: Vec<_> = clues.iter().collect();
        for same in clues.chunk_by(|(a, _), (b, _)| discriminant(a) == discriminant(b)) {
            for (clue, place) in same.iter().take(MAX_LISTED) {
                text += &format!("    {}: {}\n", describe_place(place), describe_clue(clue));
            }
            if same.len() > MAX_LISTED {
                let more = same.len() - MAX_LISTED;
                text += &format!("    and {more} more places with {}\n", kind(&same[0].0));
            }
        }
    }
    text
}

fn describe_place(place: &Place) -> String {
    match place {
        Place::Message { line } => format!("message, line {line}"),
        Place::Filename { path } => format!("filename {}", shorten(path)),
        Place::AddedLine { path, line } => format!("added line {}:{line}", shorten(path)),
    }
}

fn describe_clue(clue: &Clue) -> String {
    let (Clue::Home(text)
    | Clue::Username(text)
    | Clue::Hostname(text)
    | Clue::Trailer(text)
    | Clue::Email(text)) = clue;
    format!("{} {}", kind(clue), shorten(text))
}

fn kind(clue: &Clue) -> &'static str {
    match clue {
        Clue::Home(_) => "your home folder",
        Clue::Username(_) => "your username",
        Clue::Hostname(_) => "this computer's name",
        Clue::Trailer(_) => "the identity trailer",
        Clue::Email(_) => "the email address",
    }
}

fn shorten(text: &str) -> String {
    let mut short: String = text.chars().take(MAX_SHOWN).collect();
    if short.len() < text.len() {
        short += "...";
    }
    printable(&short)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(is_tag: bool, content: &str) -> Object {
        Object {
            hash: "0123456789abcdef".to_owned(),
            is_tag,
            content: content.as_bytes().to_owned(),
        }
    }

    fn added(path: &str, line: usize) -> Place {
        let path = path.to_owned();
        Place::AddedLine { path, line }
    }

    #[test]
    fn a_warning_says_what_was_found_and_where() {
        let commit = object(false, "tree 1\n\nThe title\n");
        let tag = object(true, "object 1\ntag v1\n\nmessage\n");
        let path = "notes/jdoe.txt".to_owned();
        let clues = [
            (Clue::Home("/home/jdoe".to_owned()), added("a b.rs", 12)),
            (Clue::Username("jdoe".to_owned()), Place::Filename { path }),
            (Clue::Hostname("laptop".to_owned()), added("x", 1)),
            (
                Clue::Trailer("Cc: Real".to_owned()),
                Place::Message { line: 5 },
            ),
            (
                Clue::Email("a@b.org".to_owned()),
                Place::Message { line: 1 },
            ),
        ];
        let email = Clue::Email("c@d.org".to_owned());
        let found = [
            (&commit, clues.into()),
            (&tag, [(email, Place::Message { line: 1 })].into()),
        ];
        let expected = "warning: these commits and tags contain text that can show who you are:
  commit 0123456789ab (The title):
    added line a b.rs:12: your home folder /home/jdoe
    filename notes/jdoe.txt: your username jdoe
    added line x:1: this computer's name laptop
    message, line 5: the identity trailer Cc: Real
    message, line 1: the email address a@b.org
  tag v1 (0123456789ab):
    message, line 1: the email address c@d.org
Another commit on top can't hide it, ";
        let text = describe(&found, true);
        assert!(text.starts_with(expected), "{text}");
        assert!(!text.contains("git fetch"), "{text}");
        let text = describe(&found, false);
        let advice = "may already be published. To find out, run: git fetch\n";
        assert!(text.contains(advice), "{text}");
    }

    #[test]
    fn many_clues_of_one_kind_dont_hide_the_others() {
        let commit = object(false, "tree 1\n\ntitle\n");
        let email = |line| (Clue::Email("a@b.org".to_owned()), added("list", line));
        let mut clues: Clues = (1..=25).map(email).collect();
        clues.insert((Clue::Username("jdoe".to_owned()), added("list", 30)));
        clues.insert((Clue::Trailer("Cc: a".to_owned()), added("list", 31)));
        let text = describe(&[(&commit, clues)], true);
        assert!(text.contains("list:30: your username jdoe\n"), "{text}");
        assert!(text.contains("the identity trailer Cc: a\n"), "{text}");
        let end =
            "list:10: the email address a@b.org\n    and 15 more places with the email address\n";
        assert!(text.contains(end), "{text}");
        assert!(!text.contains("list:11:"), "{text}");
    }

    #[test]
    fn a_warning_is_short_and_cant_change_the_terminal() {
        let bad = format!("\u{1b}[2J\r\n\u{202e}{}", "x".repeat(1000));
        for clue in [Clue::Trailer(bad.clone()), Clue::Email(bad.clone())] {
            let shown = describe_clue(&clue);
            assert!(!shown.contains(char::is_control), "{shown}");
            assert!(!shown.contains('\u{202e}') && shown.len() < 300, "{shown}");
        }
        let path = bad.clone();
        for place in [Place::Filename { path }, added(&bad, 1)] {
            let shown = describe_place(&place);
            assert!(!shown.contains(char::is_control), "{shown}");
            assert!(!shown.contains('\u{202e}') && shown.len() < 300, "{shown}");
        }
    }

    #[test]
    fn finds_the_account_of_a_user() {
        let accounts = "root:x:0:0:root:/root:/bin/bash\nbroken:x:10\n\
            jdoe:x:1000:1000:J Doe,,,:/home/jdoe:/bin/sh\n";
        let find = |id| find_account(accounts, id);
        assert_eq!(find(1000), Some(("jdoe", "/home/jdoe")));
        assert_eq!(find(0), Some(("root", "/root")));
        assert_eq!(find(10), None);
        assert_eq!(find(100), None);
    }
}
