//! Finds identifying details in commits and tags, and takes them out.
//! This works on git's own format, because everything else has to stay as it is, byte
//! for byte, and because `git log` doesn't show every header.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::{io, iter};

use crate::count::hash_object;
use crate::pack::Object;
use crate::settings::Author;

const DAY: u64 = 24 * 60 * 60;

/// How the first line of a signature in a tag's message starts. Git knows the same ones.
const SIGNATURES: [&[u8]; 4] = [
    b"-----BEGIN PGP SIGNATURE-----",
    b"-----BEGIN PGP MESSAGE-----",
    b"-----BEGIN SIGNED MESSAGE-----",
    b"-----BEGIN SSH SIGNATURE-----",
];

#[derive(Debug, PartialEq, Eq)]
pub struct Hidden {
    pub commit: Vec<u8>,
    pub was_signed: bool,
}

/// Moves both dates of a commit to the midnight before, in UTC. A signature would
/// no longer match, so it is removed.
pub fn hide_time(commit: &[u8]) -> io::Result<Hidden> {
    let mut hidden = Vec::with_capacity(commit.len());
    let mut was_signed = false;
    let mut rest = commit;
    while let Some((header, after)) = split_header(rest) {
        rest = after;
        if is_signature(header) {
            was_signed = true;
        } else if header.starts_with(b"author ") || header.starts_with(b"committer ") {
            let stamp = Stamp::read(header).ok_or_else(|| {
                io::Error::other("git made a commit with a date in an unknown format")
            })?;
            hidden.extend(stamp.person);
            hidden.extend(format!(" {} +0000\n", stamp.midnight()).as_bytes());
        } else {
            hidden.extend(header);
        }
    }
    hidden.extend(rest);
    Ok(Hidden {
        commit: hidden,
        was_signed,
    })
}

/// Something in a commit or tag that can show who made it, or when.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Detail {
    /// A name and email other than the expected ones.
    Person(String),
    /// A time other than midnight UTC.
    Time,
    /// A timezone other than UTC.
    Timezone(String),
    /// A date that can't be read, so it could say anything.
    UnknownDate,
    Signature,
    /// Merging a signed tag copies the whole tag into the commit, with the name, email
    /// and time of whoever made it. An ordinary `git log` doesn't show that.
    MergedTag,
}

/// Finds everything in a commit or tag that shows more than that `author` made it, each
/// thing only once.
pub fn find_details(object: &[u8], author: &Author) -> BTreeSet<Detail> {
    let mut details = BTreeSet::new();
    let mut is_tag = false;
    let mut rest = object;
    while let Some((header, after)) = split_header(rest) {
        rest = after;
        is_tag |= header.starts_with(b"object ");
        if is_signature(header) {
            details.insert(Detail::Signature);
        } else if header.starts_with(b"mergetag ") {
            details.insert(Detail::MergedTag);
        }
        let Some(role) = role(header) else {
            continue;
        };
        let person = match Stamp::read(header) {
            Some(stamp) => {
                if !stamp.seconds.is_multiple_of(DAY) {
                    details.insert(Detail::Time);
                }
                // Git also knows -0000, which says that the timezone is a secret.
                if stamp.timezone != "+0000" {
                    details.insert(Detail::Timezone(stamp.timezone.to_owned()));
                }
                stamp.person
            }
            None => {
                details.insert(Detail::UnknownDate);
                // Whatever is there, it isn't only the name.
                header
            }
        };
        let person = person[role.len()..].trim_ascii_end();
        if person != author.to_string().as_bytes() {
            let person = String::from_utf8_lossy(person).into_owned();
            details.insert(Detail::Person(person));
        }
    }
    // The signature of a tag is at the end of its message.
    let mut lines = rest.split(|&byte| byte == b'\n');
    if is_tag && lines.any(|line| SIGNATURES.iter().any(|start| line.starts_with(start))) {
        details.insert(Detail::Signature);
    }
    details
}

/// Adds everyone whom a commit or tag names as its author, committer or tagger to `people`,
/// with these roles. That includes the tagger of a signed tag that was merged.
pub fn find_people(object: &[u8], people: &mut BTreeMap<String, BTreeSet<&'static str>>) {
    let mut rest = object;
    while let Some((header, after)) = split_header(rest) {
        rest = after;
        if let Some(tag) = header.strip_prefix(b"mergetag ") {
            // Each line of the tag but the first has a space before it.
            let lines = tag.split_inclusive(|&byte| byte == b'\n');
            let lines = lines.map(|line| line.strip_prefix(b" ").unwrap_or(line));
            find_people(&lines.collect::<Vec<_>>().concat(), people);
        }
        let Some(role) = role(header) else {
            continue;
        };
        // Without a date that can be read, any of it could be a name.
        let person = Stamp::read(header).map_or(header, |stamp| stamp.person);
        let person = String::from_utf8_lossy(person[role.len()..].trim_ascii());
        let role = std::str::from_utf8(role).unwrap_or_default().trim_end();
        people.entry(person.into_owned()).or_default().insert(role);
    }
}

/// Makes a commit with the same files as another one, but with nothing else of it. It has
/// no parents. `now` is in seconds since 1970, and only the day is used.
pub fn squash(commit: &Object, author: &Author, now: u64) -> io::Result<Object> {
    let tree = split_header(&commit.content).map(|(header, _)| header);
    let tree = tree.filter(|header| header.starts_with(b"tree ") && !commit.is_tag);
    let tree = tree.ok_or_else(|| {
        io::Error::other(format!("the commit {} has an unknown format", commit.hash))
    })?;
    let stamp = format!("{author} {} +0000", now - now % DAY);
    let rest = format!("author {stamp}\ncommitter {stamp}\n\nInitial commit\n");
    let content = [tree, rest.as_bytes()].concat();
    Ok(Object {
        hash: hash_object(false, &content, commit.hash.len() == 64),
        is_tag: false,
        content,
    })
}

/// A commit or tag that was cleaned.
#[derive(Debug, PartialEq, Eq)]
pub struct Cleaned {
    pub old: Object,
    pub new: Object,
}

/// Takes everything that `find_details` finds out of these commits and tags, and changes
/// nothing else. Whatever builds on one that changes gets a new hash too. Returns only
/// those that change. The parents of each commit must come before it.
pub fn clean_all(objects: Vec<Object>, author: &Author) -> io::Result<Vec<Cleaned>> {
    let (mut tags, commits): (Vec<_>, Vec<_>) =
        objects.into_iter().partition(|object| object.is_tag);
    let mut renamed = HashMap::new();
    let mut cleaned = Vec::new();
    let mut clean_next = |old: Object| -> io::Result<()> {
        let is_moved = links(&old.content).any(|hash| renamed.contains_key(hash));
        if !is_moved && find_details(&old.content, author).is_empty() {
            return Ok(());
        }
        let content = clean(&old.content, author, &renamed);
        if !find_details(&content, author).is_empty() {
            let message = format!("can't clean {}, which has an unknown format", old.hash);
            return Err(io::Error::other(message));
        }
        let new = Object {
            hash: hash_object(old.is_tag, &content, old.hash.len() == 64),
            is_tag: old.is_tag,
            content,
        };
        renamed.insert(old.hash.clone(), new.hash.clone());
        cleaned.push(Cleaned { old, new });
        Ok(())
    };
    commits.into_iter().try_for_each(&mut clean_next)?;
    // A tag can be on another tag, which has to come first.
    while !tags.is_empty() {
        let waiting: HashSet<_> = tags.iter().map(|tag| tag.hash.clone()).collect();
        let is_ready = |tag: &mut Object| !links(&tag.content).any(|hash| waiting.contains(hash));
        let ready: Vec<_> = tags.extract_if(.., is_ready).collect();
        if ready.is_empty() {
            return Err(io::Error::other("these tags are on each other"));
        }
        ready.into_iter().try_for_each(&mut clean_next)?;
    }
    Ok(cleaned)
}

/// The parents of a commit, or what a tag is on.
pub(crate) fn links(object: &[u8]) -> impl Iterator<Item = &str> {
    let mut rest = object;
    let headers = iter::from_fn(move || {
        let (header, after) = split_header(rest)?;
        rest = after;
        Some(header)
    });
    headers.filter_map(|header| link(header).map(|(_, hash)| hash))
}

/// Splits a header that links to another object into its name and the hash.
fn link(header: &[u8]) -> Option<(&str, &str)> {
    let (name, hash) = std::str::from_utf8(header).ok()?.split_once(' ')?;
    matches!(name, "parent" | "object").then_some((name, hash.trim_end()))
}

/// Cleans one commit or tag. `renamed` has the new hash of each object that it can link
/// to and that has changed.
fn clean(object: &[u8], author: &Author, renamed: &HashMap<String, String>) -> Vec<u8> {
    let mut clean = Vec::with_capacity(object.len());
    let mut is_tag = false;
    let mut rest = object;
    while let Some((header, after)) = split_header(rest) {
        rest = after;
        is_tag |= header.starts_with(b"object ");
        if is_signature(header) || header.starts_with(b"mergetag ") {
            continue;
        }
        if let Some(role) = role(header) {
            // Git shows this date too if it can't read the real one.
            let midnight = Stamp::read(header).map_or(0, |stamp| stamp.midnight());
            clean.extend(role);
            clean.extend(format!("{author} {midnight} +0000\n").bytes());
        } else if let Some((name, hash)) = link(header)
            && let Some(new) = renamed.get(hash)
        {
            clean.extend(format!("{name} {new}\n").bytes());
        } else {
            clean.extend(header);
        }
    }
    if !is_tag {
        clean.extend(rest);
        return clean;
    }
    // Anything around a signature is part of the message.
    let mut end_of_signature: Option<Vec<u8>> = None;
    for line in rest.split_inclusive(|&byte| byte == b'\n') {
        if let Some(end) = &end_of_signature {
            if line.starts_with(end.as_slice()) {
                end_of_signature = None;
            }
        } else if let Some(start) = SIGNATURES.iter().find(|start| line.starts_with(start)) {
            let kind = &start[b"-----BEGIN ".len()..];
            end_of_signature = Some([b"-----END ", kind].concat());
        } else {
            clean.extend(line);
        }
    }
    clean
}

/// Splits the first header from the rest of a commit or tag. All lines of a header but
/// the first start with a space. Returns `None` at the empty line that ends the headers,
/// which the message follows.
fn split_header(object: &[u8]) -> Option<(&[u8], &[u8])> {
    if object.is_empty() || object.starts_with(b"\n") {
        return None;
    }
    let is_end = |pair: &[u8]| pair[0] == b'\n' && pair[1] != b' ';
    let end = object.windows(2).position(is_end);
    Some(object.split_at(end.map_or(object.len(), |end| end + 1)))
}

fn is_signature(header: &[u8]) -> bool {
    header.starts_with(b"gpgsig ") || header.starts_with(b"gpgsig-sha256 ")
}

/// The first word of a header that names a person, with the space after it.
fn role(header: &[u8]) -> Option<&'static [u8]> {
    let roles: [&[u8]; 3] = [b"author ", b"committer ", b"tagger "];
    roles.into_iter().find(|role| header.starts_with(role))
}

/// What a header such as `author alice <alice@example.com> 1700000000 +0100` says.
struct Stamp<'a> {
    /// Everything before the date, with the first word.
    person: &'a [u8],
    /// Since 1970, which is the same in every timezone.
    seconds: u64,
    timezone: &'a str,
}

impl<'a> Stamp<'a> {
    fn read(header: &'a [u8]) -> Option<Self> {
        let end_of_email = header.iter().rposition(|&byte| byte == b'>')?;
        let (person, date) = header.split_at(end_of_email + 1);
        let date = std::str::from_utf8(date).ok()?;
        let (seconds, timezone) = date.trim().split_once(' ')?;
        let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        // Anything else could be a text.
        if !is_number(seconds) || !timezone.strip_prefix(['+', '-']).is_some_and(is_number) {
            return None;
        }
        Some(Self {
            person,
            seconds: seconds.parse().ok()?,
            timezone,
        })
    }

    /// The midnight before, in UTC.
    fn midnight(&self) -> u64 {
        self.seconds - self.seconds % DAY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIDDEN: &str = "tree 1\nparent 2\nparent 3\n\
        author alice <a@x> 1699920000 +0000\ncommitter bob <b@x> 1700006400 +0000\n";

    fn hide(commit: &str) -> (String, bool) {
        let hidden = hide_time(commit.as_bytes()).unwrap();
        (String::from_utf8(hidden.commit).unwrap(), hidden.was_signed)
    }

    #[test]
    fn both_dates_become_the_midnight_before_in_utc() {
        // 22:13:20 on 14 November, and 00:13:20 on 15 November, both in UTC.
        for (author, committer) in [
            ("1700000000 +0000", "1700007200 +0000"),
            ("1700000000 +0530", "1700007200 -0800"),
            ("1699920000 +0100", "1700092799 +0000"),
        ] {
            let commit = format!(
                "tree 1\nparent 2\nparent 3\n\
                 author alice <a@x> {author}\ncommitter bob <b@x> {committer}\n\nmessage\n"
            );
            assert_eq!(hide(&commit), (format!("{HIDDEN}\nmessage\n"), false));
        }
    }

    #[test]
    fn a_commit_without_a_time_stays_the_same() {
        for message in ["\nmessage\n", "\n", ""] {
            let commit = format!("{HIDDEN}{message}");
            assert_eq!(hide(&commit), (commit, false));
        }
    }

    #[test]
    fn other_headers_and_the_message_stay_the_same() {
        // The header of a merged tag contains lines that look like other headers.
        let rest = "encoding ISO-8859-1\nmergetag object 4\n type commit\n \
            tagger c <c@x> 1700000000 +0100\n author c <c@x> 1700000000 +0100\n \n \
            gpgsig no\n\n\n  subject\n\nauthor d <d@x> 1700000000 +0100\ngpgsig no\n no newline";
        let commit = format!("{HIDDEN}{rest}");
        assert_eq!(hide(&commit), (commit, false));

        // Text doesn't have to be UTF-8.
        let author = b"author \xe9 <a@x> 1700000000 +0100\n\n\xe9\0\r\n";
        let expected = b"author \xe9 <a@x> 1699920000 +0000\n\n\xe9\0\r\n";
        assert_eq!(hide_time(author).unwrap().commit, expected);
    }

    #[test]
    fn signatures_are_removed() {
        let signature = "-----BEGIN SIGNATURE-----\n \n abc\n -----END SIGNATURE-----\n";
        for header in ["gpgsig", "gpgsig-sha256"] {
            let commit = format!("{HIDDEN}{header} {signature}encoding x\n\nmessage\n");
            let expected = format!("{HIDDEN}encoding x\n\nmessage\n");
            assert_eq!(hide(&commit), (expected, true));
        }
    }

    #[test]
    fn an_unknown_date_is_an_error() {
        for date in ["", " ", " 1700000000", " -5 +0000", " today +0000"] {
            let commit = format!("tree 1\nauthor alice <a@x>{date}\n\nmessage\n");
            assert!(hide_time(commit.as_bytes()).is_err(), "{date}");
        }
    }

    const ALICE: &str = "alice <ab@gittorrent.invalid>";

    fn find(object: &str) -> Vec<Detail> {
        let author = Author {
            name: "alice".to_owned(),
            email: "ab@gittorrent.invalid".to_owned(),
        };
        let details = find_details(object.as_bytes(), &author);
        details.into_iter().collect()
    }

    fn person(text: &str) -> Detail {
        Detail::Person(text.to_owned())
    }

    fn timezone(text: &str) -> Detail {
        Detail::Timezone(text.to_owned())
    }

    /// A commit with these two people and dates, then these headers and message.
    fn commit(author: &str, committer: &str, rest: &str) -> String {
        format!("tree 1\nparent 2\nauthor {author}\ncommitter {committer}\n{rest}")
    }

    /// A tag with this person and date, then this message.
    fn tag(tagger: &str, message: &str) -> String {
        format!("object 1\ntype commit\ntag v1\ntagger {tagger}\n\n{message}")
    }

    #[test]
    fn a_clean_commit_or_tag_has_no_details() {
        let clean = format!("{ALICE} 1699920000 +0000");
        for message in ["\nmessage\n", "\n", "", "encoding x\n\nmessage"] {
            assert_eq!(find(&commit(&clean, &clean, message)), []);
        }
        assert_eq!(find(&tag(&clean, "message\n")), []);
        // Very old tags don't say who made them.
        assert_eq!(find("object 1\ntype commit\ntag v1\n\nmessage\n"), []);
        // The time that computers without a clock have is a midnight too.
        let first = format!("{ALICE} 0 +0000");
        assert_eq!(find(&commit(&first, &clean, "\n")), []);
    }

    #[test]
    fn finds_what_the_author_the_committer_and_the_tagger_show() {
        let clean = format!("{ALICE} 1699920000 +0000");
        for (stamp, expected) in [
            (
                "Real <ab@gittorrent.invalid> 1699920000 +0000",
                vec![person("Real <ab@gittorrent.invalid>")],
            ),
            (
                "alice <real@x> 1699920000 +0000",
                vec![person("alice <real@x>")],
            ),
            ("Alice <ab@gittorrent.invalid> 0 +0000", {
                vec![person("Alice <ab@gittorrent.invalid>")]
            }),
            (" <> 0 +0000", vec![person(" <>")]),
            (&format!("{ALICE} 1699920001 +0000"), vec![Detail::Time]),
            (
                &format!("{ALICE} 1699920000 +0530"),
                vec![timezone("+0530")],
            ),
            (
                &format!("{ALICE} 1699920000 -0000"),
                vec![timezone("-0000")],
            ),
            // Midnight there isn't midnight in UTC.
            (
                &format!("{ALICE} 1699900200 +0530"),
                vec![Detail::Time, timezone("+0530")],
            ),
            (
                "Real <real@x> 1700000000 -0800",
                vec![person("Real <real@x>"), Detail::Time, timezone("-0800")],
            ),
        ] {
            assert_eq!(find(&commit(stamp, &clean, "\n")), expected, "{stamp}");
            assert_eq!(find(&commit(&clean, stamp, "\n")), expected, "{stamp}");
            // The same for both is listed once.
            assert_eq!(find(&commit(stamp, stamp, "\n")), expected, "{stamp}");
            assert_eq!(find(&tag(stamp, "message")), expected, "{stamp}");
        }
        let both = commit("a <a@x> 0 +0000", "b <b@x> 0 +0000", "\n");
        assert_eq!(find(&both), [person("a <a@x>"), person("b <b@x>")]);
    }

    #[test]
    fn a_date_that_cant_be_read_is_never_clean() {
        let clean = format!("{ALICE} 0 +0000");
        for date in [
            "",
            " 0",
            " -5 +0000",
            " +5 +0000",
            " today +0000",
            " 0 UTC",
            " 0 +0000 Real",
            " 0 +0000\n Real",
            " 99999999999999999999 +0000",
        ] {
            let found = find(&commit(&format!("{ALICE}{date}"), &clean, "\n"));
            assert!(found.contains(&Detail::UnknownDate), "{date:?}");
        }
        for nobody in ["no email 0 +0000", "", " ", ">", "> 0 +0000"] {
            let found = find(&commit(nobody, &clean, "\n"));
            assert!(!found.is_empty(), "{nobody:?}");
            let found = find(&format!("object 1\ntagger {nobody}"));
            assert!(!found.is_empty(), "{nobody:?}");
        }
    }

    #[test]
    fn finds_signatures_and_merged_tags() {
        let clean = format!("{ALICE} 0 +0000");
        let signature = "-----BEGIN SSH SIGNATURE-----\n abc\n -----END SSH SIGNATURE-----\n";
        for header in ["gpgsig", "gpgsig-sha256"] {
            let signed = commit(&clean, &clean, &format!("{header} {signature}\nmessage\n"));
            assert_eq!(find(&signed), [Detail::Signature]);
        }
        // What the merged tag itself says isn't about this commit.
        let merged = "mergetag object 4\n type commit\n tagger c <c@x> 1700000000 +0100\n \n \
            subject\n -----BEGIN PGP SIGNATURE-----\n\nMerged\n";
        assert_eq!(find(&commit(&clean, &clean, merged)), [Detail::MergedTag]);

        for start in SIGNATURES {
            let start = String::from_utf8_lossy(start);
            let message = format!("message\n{start}\nabc\n");
            assert_eq!(find(&tag(&clean, &message)), [Detail::Signature]);
            // A commit has its signature in a header, so this is only text.
            let quoted = commit(&clean, &clean, &format!("\n{message}"));
            assert_eq!(find(&quoted), []);
            let quoted = tag(&clean, &format!("> {start}\n"));
            assert_eq!(find(&quoted), []);
        }
    }

    #[test]
    fn only_headers_say_who_made_a_commit() {
        let clean = format!("{ALICE} 0 +0000");
        let message = "\nsubject\n\nauthor d <d@x> 1700000000 +0100\ngpgsig no\nmergetag no\n";
        assert_eq!(find(&commit(&clean, &clean, message)), []);
    }

    /// Whom a commit or tag names, each with the roles.
    fn people(object: &[u8]) -> Vec<(String, Vec<&'static str>)> {
        let mut people = BTreeMap::new();
        find_people(object, &mut people);
        let people = people.into_iter();
        people
            .map(|(person, roles)| (person, roles.into_iter().collect()))
            .collect()
    }

    fn named(name: &str, roles: &[&'static str]) -> (String, Vec<&'static str>) {
        (name.to_owned(), roles.to_vec())
    }

    #[test]
    fn lists_everyone_whom_a_header_names() {
        let two = commit(
            "a <a@x> 0 +0000",
            "b <b@x> 5 +0530",
            "\nauthor c <c@x> 0 +0000\n",
        );
        let expected = [
            named("a <a@x>", &["author"]),
            named("b <b@x>", &["committer"]),
        ];
        assert_eq!(people(two.as_bytes()), expected);
        let same = commit("a <a@x> 0 +0000", "a <a@x> 5 +0530", "\n");
        assert_eq!(
            people(same.as_bytes()),
            [named("a <a@x>", &["author", "committer"])]
        );
        let by = tag("t <t@x> 0 +0000", "tagger no <no@x> 0 +0000\n");
        assert_eq!(people(by.as_bytes()), [named("t <t@x>", &["tagger"])]);
        assert_eq!(people(b"object 1\ntype commit\ntag v1\n\nmessage\n"), []);

        // Nobody is left out because of a date or name that git can't read.
        for (stamp, shown) in [
            ("a <a@x>", "a <a@x>"),
            ("a <a@x> today", "a <a@x> today"),
            ("no email", "no email"),
            ("<> 0 +0000", "<>"),
        ] {
            let bad = commit(stamp, stamp, "\n");
            assert_eq!(
                people(bad.as_bytes()),
                [named(shown, &["author", "committer"])]
            );
        }
        let latin = b"tree 1\nauthor \xe9 <a@x> 0 +0000\n\n";
        assert_eq!(people(latin), [named("\u{fffd} <a@x>", &["author"])]);
    }

    #[test]
    fn lists_the_tagger_of_a_tag_that_was_merged() {
        // `git log` doesn't show this one.
        let merged = "mergetag object 4\n type commit\n tag v1\n tagger t <t@x> 1700000000 +0100\n \n \
            tagger no <no@x> 0 +0000\n -----BEGIN PGP SIGNATURE-----\n\nMerged\n";
        let merge = commit("a <a@x> 0 +0000", "a <a@x> 0 +0000", merged);
        let expected = [
            named("a <a@x>", &["author", "committer"]),
            named("t <t@x>", &["tagger"]),
        ];
        assert_eq!(people(merge.as_bytes()), expected);
    }

    #[test]
    fn a_squashed_commit_keeps_only_the_files() {
        let old = commit(
            "Real <real@x> 5 +0530",
            "Real <real@x> 5 +0530",
            "gpgsig a\n b\n\nsecret\n",
        );
        for (length, is_sha256) in [(40, false), (64, true)] {
            let hash = "1".repeat(length);
            let is_tag = false;
            let content = old.clone().into_bytes();
            let old = Object {
                hash,
                is_tag,
                content,
            };
            let new = squash(&old, &alice(), 1_700_000_000).unwrap();
            let expected = format!(
                "tree 1\nauthor {ALICE} 1699920000 +0000\ncommitter {ALICE} 1699920000 +0000\n\nInitial commit\n"
            );
            assert_eq!(new.content, expected.as_bytes());
            assert_eq!(new.hash, hash_object(false, expected.as_bytes(), is_sha256));
            assert_eq!(new.hash.len(), length);
            assert_eq!(find(&expected), []);
        }
        for bad in ["", "\n", "parent 1\n\n", "object 1\ntype commit\n\n"] {
            assert!(squash(&object("1", bad), &alice(), 0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_hidden_time_is_clean() {
        let stamp = format!("{ALICE} 1700000000 +0530");
        let commit = commit(&stamp, &stamp, "gpgsig a\n b\n\nmessage\n");
        assert_eq!(
            find(&commit),
            [Detail::Time, timezone("+0530"), Detail::Signature]
        );
        let (hidden, _) = hide(&commit);
        assert_eq!(find(&hidden), []);
    }

    fn alice() -> Author {
        Author {
            name: "alice".to_owned(),
            email: "ab@gittorrent.invalid".to_owned(),
        }
    }

    fn object(hash: &str, content: &str) -> Object {
        Object {
            hash: hash.to_owned(),
            is_tag: content.starts_with("object "),
            content: content.as_bytes().to_owned(),
        }
    }

    /// Cleans objects with these hashes, which are shorter than real ones. Returns the
    /// old hash of each that changed, and its new content, in which hashes that were new
    /// are written as `new` and the old one.
    fn clean_these(objects: &[(&str, &str)]) -> Vec<(String, String)> {
        let objects = objects.iter().map(|(hash, content)| object(hash, content));
        let cleaned = clean_all(objects.collect(), &alice()).unwrap();
        let mut names = HashMap::new();
        let describe = |Cleaned { old, new }: Cleaned| {
            assert_eq!(new.hash, hash_object(new.is_tag, &new.content, false));
            assert_eq!(old.is_tag, new.is_tag);
            assert_eq!(find_details(&new.content, &alice()), BTreeSet::new());
            let hash = old.hash;
            let mut content = String::from_utf8(new.content).unwrap();
            for (new, old) in &names {
                content = content.replace(new, &format!("new {old}"));
            }
            names.insert(new.hash, hash.clone());
            (hash, content)
        };
        cleaned.into_iter().map(describe).collect()
    }

    /// Cleans one commit or tag.
    #[track_caller]
    fn clean_one(content: &str) -> String {
        let mut cleaned = clean_these(&[("a", content)]);
        assert_eq!(cleaned.len(), 1, "{content}");
        cleaned.remove(0).1
    }

    #[test]
    fn cleaning_changes_only_what_reveals_something() {
        let clean = format!("{ALICE} 1699920000 +0000");
        let rest = "encoding x\nother y\n z\n\n subject\n\nauthor d <d@x> 1700000000 +0100\ngpgsig no\n no newline";
        let expected = commit(&clean, &clean, rest);
        for stamp in [
            "Real <real@x> 1700000000 -0800",
            "Real <real@x> 1699920000 +0000",
            &format!("{ALICE} 1700000000 +0000"),
            &format!("{ALICE} 1699920000 -0000"),
        ] {
            assert_eq!(clean_one(&commit(stamp, &clean, rest)), expected);
            assert_eq!(clean_one(&commit(&clean, stamp, rest)), expected);
            assert_eq!(clean_one(&tag(stamp, rest)), tag(&clean, rest));
        }
        let signature = "-----BEGIN SIGNATURE-----\n \n abc\n -----END SIGNATURE-----\n";
        let merged = "mergetag object 4\n type commit\n tagger c <c@x> 1700000000 +0100\n \n m\n";
        for header in [
            format!("gpgsig {signature}"),
            format!("gpgsig-sha256 {signature}"),
            merged.to_owned(),
            format!("{merged}{merged}gpgsig {signature}"),
        ] {
            let revealing = commit(&clean, &clean, &format!("{header}{rest}"));
            assert_eq!(clean_one(&revealing), expected);
        }

        // Text doesn't have to be UTF-8.
        let start = commit("Real <real@x> 0 +0000", "R <r@x> 0 +0000", "");
        let end = b"\n\xe9\0\r\n";
        let old = Object {
            content: [start.as_bytes(), end].concat(),
            ..object("a", "")
        };
        let new = &clean_all(vec![old], &alice()).unwrap()[0].new;
        let start = commit(&format!("{ALICE} 0 +0000"), &format!("{ALICE} 0 +0000"), "");
        assert_eq!(new.content, [start.as_bytes(), end].concat());
    }

    #[test]
    fn a_date_that_cant_be_read_becomes_the_one_that_git_shows() {
        let clean = format!("{ALICE} 0 +0000");
        for stamp in ["Real <real@x>", "Real <real@x> today +0000", "Real", ""] {
            let expected = commit(&clean, &clean, "\nmessage\n");
            assert_eq!(clean_one(&commit(stamp, &clean, "\nmessage\n")), expected);
        }
    }

    #[test]
    fn a_tag_keeps_all_of_its_message_but_the_signature() {
        let clean = format!("{ALICE} 0 +0000");
        for start in SIGNATURES {
            let start = String::from_utf8_lossy(start);
            let end = start.replace("BEGIN", "END");
            let signature = format!("{start}\nabc\n-----END OTHER-----\n{end}\n");
            for (message, expected) in [
                (format!("a\n\nb\n{signature}"), "a\n\nb\n"),
                (format!("a\n{signature}b\n{signature}c\n"), "a\nb\nc\n"),
                (signature, ""),
                // Its end is missing.
                (format!("a\n{start}\nabc\n"), "a\n"),
            ] {
                assert_eq!(clean_one(&tag(&clean, &message)), tag(&clean, expected));
            }
        }
    }

    #[test]
    fn what_builds_on_a_cleaned_commit_follows_it() {
        let clean = format!("{ALICE} 0 +0000");
        let real = "Real <real@x> 0 +0000";
        let commit = |parents: &str, author: &str| {
            format!("tree 1\n{parents}author {author}\ncommitter {clean}\n\nparent b\n")
        };
        let tag = |target: &str, tagger: &str| {
            format!("object {target}\ntype commit\ntag t\ntagger {tagger}\n\nmessage\n")
        };
        let objects = [
            // On a published commit, which isn't in this list.
            ("a", commit("parent 9\n", &clean)),
            ("b", commit("parent a\n", real)),
            ("c", commit("parent a\n", &clean)),
            ("d", commit("parent c\nparent b\n", &clean)),
            // The tags can be in any order.
            ("e", tag("f", &clean)),
            ("f", tag("d", &clean)),
            ("0", tag("a", &clean)),
            ("1", tag("0", real)),
            ("2", tag("c", &clean)),
        ];
        let objects: Vec<_> = objects.iter().map(|(h, c)| (*h, c.as_str())).collect();
        // The messages mention a hash too, which stays the same.
        let mut cleaned = clean_these(&objects);
        cleaned.sort();
        let expected = [
            ("1", tag("0", &clean)),
            ("b", commit("parent a\n", &clean)),
            ("d", commit("parent c\nparent new b\n", &clean)),
            ("e", tag("new f", &clean)),
            ("f", tag("new d", &clean)),
        ];
        let expected = expected.map(|(hash, content)| (hash.to_owned(), content));
        assert_eq!(cleaned, expected);
    }

    #[test]
    fn cleaning_again_changes_nothing() {
        let clean = format!("{ALICE} 0 +0000");
        let objects = || vec![object("a", &commit(&clean, &clean, "\nm\n"))];
        assert_eq!(clean_all(objects(), &alice()).unwrap(), []);
        assert_eq!(clean_all(Vec::new(), &alice()).unwrap(), []);
    }

    #[test]
    fn the_new_hash_is_of_the_same_kind() {
        let old = Object {
            hash: "a".repeat(64),
            ..object("a", &commit("R <r@x> 0 +0000", "R <r@x> 0 +0000", "\n"))
        };
        let cleaned = clean_all(vec![old], &alice()).unwrap();
        assert_eq!(cleaned[0].new.hash.len(), 64);
    }
}
