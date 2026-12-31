//! Finds text in commits and tags that can show who the user is: in their messages, in
//! the names of files and in the lines that they add.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead};
use std::ops::Range;

use crate::pack::Object;
use crate::repo::{Repo, read_output};
use crate::settings::Author;

/// What the addresses that GitTorrent makes up end with.
const OUR_DOMAIN: &str = "gittorrent.invalid";

/// Names of users and computers that many people have, so they show nothing. Whonix and
/// Tails give these to everyone.
const COMMON_NAMES: [&str; 5] = ["amnesia", "host", "localhost", "root", "user"];

/// Shorter ones are ignored in data that isn't text, where they appear by chance.
/// With these, that happens about once in a GB.
const MIN_NAME_IN_DATA: usize = 5;
const MIN_EMAIL_IN_DATA: usize = 12;

/// The names on this computer that can show who uses it, in lower case.
#[derive(Debug, PartialEq, Eq)]
pub struct LocalNames {
    homes: BTreeSet<String>,
    users: BTreeSet<String>,
    hosts: BTreeSet<String>,
    /// The name and email that all of the user's commits show anyway. The nickname can be
    /// the same as one of the names above.
    author: String,
}

impl LocalNames {
    /// Takes paths of home folders, usernames and hostnames, and what the user's commits
    /// show. Leaves out names that say nothing about the user.
    pub fn new(homes: &[String], users: &[String], hosts: &[String], author: &Author) -> Self {
        let is_common = |name: &str| COMMON_NAMES.contains(&name);
        let clean = |names: &[String]| -> BTreeSet<String> {
            let names = names.iter().map(|name| name.trim().to_ascii_lowercase());
            names
                .filter(|name| !name.is_empty() && !is_common(name))
                .collect()
        };
        let mut all_hosts = clean(hosts);
        // Such as the `laptop` in `laptop.example.com`.
        let short = hosts.iter().filter_map(|host| host.split('.').next());
        all_hosts.extend(clean(&short.map(str::to_owned).collect::<Vec<_>>()));
        let homes = homes.iter().map(|home| home.trim_end_matches('/'));
        let mut homes = clean(&homes.map(str::to_owned).collect::<Vec<_>>());
        homes.retain(|home| home != "/root" && !home.strip_prefix("/home/").is_some_and(is_common));
        Self {
            homes,
            users: clean(users),
            hosts: all_hosts,
            author: author.to_string().to_ascii_lowercase(),
        }
    }
}

/// Text that can show who the user is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Clue {
    Home(String),
    Username(String),
    Hostname(String),
    /// A line of a message that names someone, such as `Co-authored-by: Alice <a@x>`.
    Trailer(String),
    Email(String),
}

/// Where a clue is. Lines are counted from 1.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    Message { line: usize },
    Filename { path: String },
    AddedLine { path: String, line: usize },
}

impl Repo {
    /// Finds the clues in each of these commits and tags. Each place is listed once for
    /// each clue in it.
    pub fn scan(
        &self,
        objects: &[Object],
        names: &LocalNames,
    ) -> io::Result<Vec<BTreeSet<(Clue, Place)>>> {
        let mut found: Vec<_> = objects
            .iter()
            .map(|object| scan_message(&object.content, names))
            .collect();
        let commits: HashMap<_, _> = objects
            .iter()
            .enumerate()
            .filter(|(_, object)| !object.is_tag)
            .map(|(index, object)| (object.hash.as_str(), index))
            .collect();
        if commits.is_empty() {
            return Ok(found);
        }

        let borrowed = self.borrow_objects()?;
        // Treat every file as text. A program can contain the path of the home folder that
        // it was built in.
        let info = borrowed.path().join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("attributes"), "* diff\n")?;
        let diff = borrowed.git(&[
            "-c",
            "core.quotePath=false",
            "diff-tree",
            "--stdin",
            "-r",
            "--root",
            // What was only moved isn't new.
            "--find-renames",
            // Of a merge, show only what none of its parents has.
            "-c",
            "--raw",
            "--patch",
            "--unified=0",
            "--no-prefix",
        ]);
        let hashes: String = objects
            .iter()
            .filter(|object| !object.is_tag)
            .map(|object| format!("{}\n", object.hash))
            .collect();
        read_output(diff, hashes.as_bytes(), |diffs| {
            read_diffs(diffs, |commit, place, text| {
                let clues = match place {
                    Place::AddedLine { .. } => names.find_in_line(text),
                    _ => names.find_in(&String::from_utf8_lossy(text), false),
                };
                if let Some(&index) = commits.get(commit) {
                    found[index].extend(clues.into_iter().map(|clue| (clue, place.clone())));
                }
            })
        })?;
        Ok(found)
    }
}

/// Looks through the message of a commit or tag, which follows the first empty line.
fn scan_message(object: &[u8], names: &LocalNames) -> BTreeSet<(Clue, Place)> {
    let start = object.windows(2).position(|pair| pair == b"\n\n");
    let message = start.map_or(&b""[..], |start| &object[start + 2..]);
    let mut found = BTreeSet::new();
    for (index, line) in message.split(|&byte| byte == b'\n').enumerate() {
        let line = String::from_utf8_lossy(line);
        let clues = match find_trailer(&line) {
            // It is shown as a whole, with everything else in it.
            Some(trailer) => [Clue::Trailer(trailer)].into(),
            None => names.find_in(&line, false),
        };
        let place = Place::Message { line: index + 1 };
        found.extend(clues.into_iter().map(|clue| (clue, place.clone())));
    }
    found
}

/// Returns the line if it is one such as `Signed-off-by: Alice <a@x>`, unless it has only
/// GitTorrent addresses.
fn find_trailer(line: &str) -> Option<String> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim().to_ascii_lowercase();
    let is_word = key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !is_word || !(key.ends_with("-by") || key == "cc") || value.trim().is_empty() {
        return None;
    }
    let emails = find_emails(value);
    let has_only_ours =
        !emails.is_empty() && emails.iter().all(|email| is_ours(&value[email.clone()]));
    (!has_only_ours).then(|| line.trim().to_owned())
}

impl LocalNames {
    /// Finds everything but trailers in a line of a file, which can also be data.
    fn find_in_line(&self, line: &[u8]) -> BTreeSet<Clue> {
        let is_control = |byte: &u8| matches!(byte, 0..=8 | 14..=26 | 28..=31 | 127);
        let is_data = line.iter().any(is_control);
        self.find_in(&String::from_utf8_lossy(line), is_data)
    }

    /// Finds everything but trailers in a text.
    fn find_in(&self, text: &str, is_data: bool) -> BTreeSet<Clue> {
        let mut clues = BTreeSet::new();
        // Whatever is part of one clue isn't another one.
        let mut taken = Vec::new();

        // This keeps the place of each character.
        let lower = text.to_ascii_lowercase();
        taken.extend(find_name(&lower, &self.author));
        for home in &self.homes {
            let places: Vec<_> = find_name(&lower, home).collect();
            if !places.is_empty() {
                clues.insert(Clue::Home(home.clone()));
                taken.extend(places);
            }
        }
        for place in find_emails(text) {
            let email = &text[place.clone()];
            if !is_ours(email) && (!is_data || email.chars().count() >= MIN_EMAIL_IN_DATA) {
                clues.insert(Clue::Email(email.to_owned()));
            }
            taken.push(place);
        }

        let mut rest = lower.into_bytes();
        for place in taken {
            rest[place].fill(b' ');
        }
        let rest = String::from_utf8(rest).expect("only whole characters were replaced");
        let mut find = |names: &BTreeSet<String>, clue: fn(String) -> Clue| {
            for name in names {
                let is_long = !is_data || name.len() >= MIN_NAME_IN_DATA;
                if is_long && find_name(&rest, name).next().is_some() {
                    clues.insert(clue(name.clone()));
                }
            }
        };
        find(&self.users, Clue::Username);
        find(&self.hosts, Clue::Hostname);
        clues
    }
}

/// Finds a name where it isn't part of a longer word.
fn find_name<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    let is_in_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let starts_word = is_in_word(name.chars().next());
    let ends_word = is_in_word(name.chars().next_back());
    text.match_indices(name).filter_map(move |(start, _)| {
        let end = start + name.len();
        let goes_on = starts_word && is_in_word(text[..start].chars().next_back())
            || ends_word && is_in_word(text[end..].chars().next());
        (!goes_on).then_some(start..end)
    })
}

fn find_emails(text: &str) -> Vec<Range<usize>> {
    text.match_indices('@')
        .filter_map(|(at, _)| {
            let is_local = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
            let start = text[..at].trim_end_matches(is_local).len();
            let local = text[start..at].trim_start_matches(|c: char| !c.is_alphanumeric());

            let after = &text[at + 1..];
            let is_domain = |c: char| c.is_alphanumeric() || ".-".contains(c);
            let end = after.len() - after.trim_start_matches(is_domain).len();
            let domain = after[..end].trim_end_matches(['.', '-']);
            let (first, _) = domain.split_once('.')?;
            let (_, last) = domain.rsplit_once('.')?;
            let is_top_level = last.starts_with("xn--")
                || last.chars().count() >= 2 && last.chars().all(char::is_alphabetic);
            // Such as `icon@2x.png`, a picture for screens with small pixels.
            let is_scale = first
                .strip_suffix('x')
                .is_some_and(|number| number.parse::<u32>().is_ok());
            let is_email = !local.is_empty()
                && !first.is_empty()
                && !domain.contains("..")
                && is_top_level
                && !is_scale;
            is_email.then(|| at - local.len()..at + 1 + domain.len())
        })
        .collect()
}

fn is_ours(email: &str) -> bool {
    let domain = email.rsplit('@').next().unwrap_or_default();
    domain.eq_ignore_ascii_case(OUR_DOMAIN)
}

/// Reads what `git diff-tree --stdin --raw --patch` prints. Calls `see` with the hash of a
/// commit, a place and the text there, for each new filename and each added line.
fn read_diffs(diffs: &mut dyn BufRead, mut see: impl FnMut(&str, Place, &[u8])) -> io::Result<()> {
    let unknown = || io::Error::other("git printed changes in an unknown format");
    let mut commit = String::new();
    let mut path = String::new();
    let mut hunk = Hunk::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if diffs.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        line.pop_if(|last| *last == b'\n');
        // What was removed is ignored, wherever it is. So is the note about a missing
        // newline at the end of a file.
        if hunk.left > 0 {
            if line.starts_with(b"\\") {
                continue;
            }
            let (marks, text) = line.split_at_checked(hunk.parents).ok_or_else(unknown)?;
            if marks.contains(&b'-') {
                continue;
            }
            if marks.iter().all(|&mark| mark == b'+') {
                let place = Place::AddedLine {
                    path: path.clone(),
                    line: hunk.line,
                };
                see(&commit, place, text);
            }
            hunk.line += 1;
            hunk.left -= 1;
        } else if line.starts_with(b":") {
            if let Some(path) = new_filename(&line).ok_or_else(unknown)? {
                let text = path.clone();
                see(&commit, Place::Filename { path }, text.as_bytes());
            }
        } else if let Some(name) = line.strip_prefix(b"+++ ") {
            // Git adds a tab after a name with spaces.
            path = unquote(name.strip_suffix(b"\t").unwrap_or(name));
        } else if line.starts_with(b"@@") {
            hunk = Hunk::read(&line).ok_or_else(unknown)?;
        } else if matches!(line.len(), 40 | 64) && line.iter().all(u8::is_ascii_hexdigit) {
            commit = String::from_utf8_lossy(&line).into_owned();
        }
    }
    if hunk.left > 0 {
        return Err(unknown());
    }
    Ok(())
}

/// Lines of a file that a commit changed.
#[derive(Debug, Default, PartialEq, Eq)]
struct Hunk {
    /// Each line starts with one character for each parent of the commit.
    parents: usize,
    /// The number of the next line in the new file.
    line: usize,
    /// How many lines of the new file are still to come.
    left: usize,
}

impl Hunk {
    /// Reads a line such as `@@ -3 +3,2 @@`, or `@@@ -3,1 -3,1 +3,2 @@@` for a merge.
    fn read(line: &[u8]) -> Option<Self> {
        let line = String::from_utf8_lossy(line);
        let new = line.split(' ').find_map(|part| part.strip_prefix('+'))?;
        let (start, count) = new.split_once(',').unwrap_or((new, "1"));
        Some(Self {
            parents: line.chars().take_while(|&c| c == '@').count() - 1,
            line: start.parse().ok()?,
            left: count.parse().ok()?,
        })
    }
}

/// Reads a line such as `:000000 100644 <no hash> <hash> A<tab><path>`. Returns the path if
/// no parent of the commit has a file there, or `None` if the line can't be read.
fn new_filename(line: &[u8]) -> Option<Option<String>> {
    let mut parts = line.split(|&byte| byte == b'\t');
    // There is one letter for each parent. A number can follow, for how similar a renamed
    // file is. Then the old name comes first.
    let status = parts.next()?.rsplit(|&byte| byte == b' ').next()?;
    let mut letters = status.iter().filter(|byte| !byte.is_ascii_digit());
    let is_new = letters.all(|letter| b"AR".contains(letter));
    let path = parts.next_back()?;
    Some(is_new.then(|| unquote(path)))
}

/// Git writes names with special characters in quotes, such as `"a\tb\303\251"`.
fn unquote(name: &[u8]) -> String {
    let quoted = name
        .strip_prefix(b"\"")
        .and_then(|name| name.strip_suffix(b"\""));
    let Some(mut rest) = quoted else {
        return String::from_utf8_lossy(name).into_owned();
    };
    let mut plain = Vec::new();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'\\' {
            plain.push(byte);
            continue;
        }
        let Some((&escaped, after)) = rest.split_first() else {
            break;
        };
        let number = rest.get(..3).and_then(|digits| {
            let digits = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(digits, 8).ok()
        });
        if let Some(number) = number {
            plain.push(number);
            rest = &rest[3..];
            continue;
        }
        rest = after;
        plain.push(match escaped {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            other => other,
        });
    }
    String::from_utf8_lossy(&plain).into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::repo::tests::{empty_repo, git};

    fn names() -> LocalNames {
        let own = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        LocalNames::new(
            &own(&["/home/jdoe/"]),
            &own(&["jdoe"]),
            &own(&["Laptop-7.lan"]),
            &author(),
        )
    }

    /// The nickname is the same as the username.
    fn author() -> Author {
        Author {
            name: "JDoe".to_owned(),
            email: "abc@gittorrent.invalid".to_owned(),
        }
    }

    fn home() -> Clue {
        Clue::Home("/home/jdoe".to_owned())
    }

    fn user() -> Clue {
        Clue::Username("jdoe".to_owned())
    }

    fn host(name: &str) -> Clue {
        Clue::Hostname(name.to_owned())
    }

    fn email(email: &str) -> Clue {
        Clue::Email(email.to_owned())
    }

    #[track_caller]
    fn assert_finds(text: &(impl AsRef<[u8]> + ?Sized), expected: &[Clue]) {
        let text = text.as_ref();
        let expected: BTreeSet<_> = expected.iter().cloned().collect();
        assert_eq!(
            names().find_in_line(text),
            expected,
            "{}",
            text.escape_ascii()
        );
    }

    #[test]
    fn finds_the_names_of_the_user_and_the_computer() {
        for text in [
            "jdoe",
            "by JDoe.",
            "x_jdoe_y",
            "~jdoe/x",
            "\u{e9} jdoe",
            "xjdoe jdoe",
        ] {
            assert_finds(text, &[user()]);
        }
        for text in [
            "/home/jdoe",
            "file:///home/jdoe/x",
            "'/HOME/JDOE'",
            "x/home/jdoe:",
        ] {
            assert_finds(text, &[home()]);
        }
        assert_finds("/home/jdoe/x by jdoe", &[home(), user()]);
        assert_finds("jdoe@laptop-7:~$", &[user(), host("laptop-7")]);
        assert_finds("laptop-7.lan", &[host("laptop-7"), host("laptop-7.lan")]);
        // These are other words.
        for text in [
            "",
            "jdoes",
            "xjdoe",
            "jdoe2",
            "\u{e9}jdoe",
            "laptop-70",
            "/home/john",
        ] {
            assert_finds(text, &[]);
        }
        assert_finds("/home/jdoe2", &[]);
    }

    #[test]
    fn names_that_many_people_have_are_ignored() {
        let own = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        for (home, user, host) in [
            ("/root", "root", "localhost"),
            ("/home/user/", "user", "host"),
            ("/home/amnesia", "Amnesia", "amnesia"),
            ("/", "", ""),
            ("", " ", ""),
        ] {
            let names = LocalNames::new(&own(&[home]), &own(&[user]), &own(&[host]), &author());
            let none = LocalNames::new(&[], &[], &[], &author());
            assert_eq!(names, none, "{home} {user} {host}");
        }
        // Another folder with such a name can still show something.
        let names = LocalNames::new(&own(&["/srv/acme/user"]), &[], &[], &author());
        assert_eq!(names.homes.len(), 1);
    }

    #[test]
    fn finds_email_addresses() {
        for (text, expected) in [
            ("a@b.org", "a@b.org"),
            (
                "<First.Last+tag@Mail.Example.COM>,",
                "First.Last+tag@Mail.Example.COM",
            ),
            ("mailto:a_b-c%d@x-y.org?x", "a_b-c%d@x-y.org"),
            ("Write to a@b.org.", "a@b.org"),
            ("...a@b.org...", "a@b.org"),
            (
                "\u{201c}jos\u{e9}@m\u{fc}ller.de\u{201d}",
                "jos\u{e9}@m\u{fc}ller.de",
            ),
            ("a@b.xn--p1ai", "a@b.xn--p1ai"),
            ("git@github.com:x/y", "git@github.com"),
            ("jdoe@laptop.local", "jdoe@laptop.local"),
        ] {
            assert_finds(text, &[email(expected)]);
        }
        assert_finds("a@b.org,c@d.org", &[email("a@b.org"), email("c@d.org")]);
        for text in [
            "@",
            "a@",
            "@b.org",
            "a@b",
            "a @b.org",
            "a@ b.org",
            "a@b.c",
            "x@1.2.3",
            "a@b..org",
            "a@.org",
            "icon@2x.png",
            "@app.route",
        ] {
            assert_finds(text, &[]);
        }
    }

    #[test]
    fn gittorrent_addresses_cause_no_warning() {
        for text in [
            "Alice <abc@gittorrent.invalid>",
            "abc@GitTorrent.Invalid.",
            // The name is only part of the address.
            "jdoe@gittorrent.invalid",
            // Every commit shows this.
            "Reviewed-by: JDoe <abc@gittorrent.invalid>",
        ] {
            assert_finds(text, &[]);
        }
        assert_finds("abc@gittorrent.invalid a@b.org", &[email("a@b.org")]);
        assert_finds("jdoe <other@gittorrent.invalid>", &[user()]);
        assert_finds("jdoe, JDoe <abc@gittorrent.invalid>", &[user()]);
        for other in [
            "a@gittorrent.invalid.example.com",
            "a@x.gittorrent.invalid",
            "a@notgittorrent.invalid",
        ] {
            assert_finds(other, &[email(other)]);
        }
    }

    #[test]
    fn in_data_only_long_matches_count() {
        assert_finds(b"\0/home/jdoe/x.c\0", &[home()]);
        assert_finds(b"\x01laptop-7\0", &[host("laptop-7")]);
        assert_finds(b"\0real@example.com\0", &[email("real@example.com")]);
        assert_finds(b"\0a@b.org jdoe\0", &[]);
        // Few characters can be many bytes.
        assert_finds("\0e\u{1d8}@EU.\u{37d4}md\0", &[]);
        // Text doesn't have to be UTF-8.
        assert_finds(b"\xe9 a@b.org\r", &[email("a@b.org")]);
    }

    #[test]
    fn finds_trailers_that_name_someone() {
        for line in [
            "Co-authored-by: Real Name <real@example.com>",
            "Signed-off-by: Real Name",
            "  reviewed-by : jdoe",
            "Cc: real@example.com",
            "Co-authored-by: A <a@gittorrent.invalid>, B <b@x.org>",
        ] {
            assert_eq!(find_trailer(line).as_deref(), Some(line.trim()));
        }
        for line in [
            "",
            "Co-authored-by:",
            "Co-authored-by: Alice <abc@gittorrent.invalid>",
            "Change-Id: 1",
            "Fixes: 12",
            "This was written by: me",
            "Co-authored-by Real",
        ] {
            assert_eq!(find_trailer(line), None, "{line}");
        }
    }

    fn message(clue: Clue, line: usize) -> (Clue, Place) {
        (clue, Place::Message { line })
    }

    fn filename(clue: Clue, path: &str) -> (Clue, Place) {
        let path = path.to_owned();
        (clue, Place::Filename { path })
    }

    fn added(clue: Clue, path: &str, line: usize) -> (Clue, Place) {
        let path = path.to_owned();
        (clue, Place::AddedLine { path, line })
    }

    #[test]
    fn a_message_is_searched_line_by_line_without_the_headers() {
        let trailer = "Signed-off-by: J <j@x.org>";
        let object = format!(
            "tree 1\nauthor J <head@x.org> 0 +0000\ngpgsig a\n \n b\n\nby jdoe\n\na@b.org /home/jdoe\n{trailer}\n"
        );
        let expected = [
            message(user(), 1),
            message(email("a@b.org"), 3),
            message(home(), 3),
            message(Clue::Trailer(trailer.to_owned()), 4),
        ];
        assert_eq!(scan_message(object.as_bytes(), &names()), expected.into());
        for empty in ["", "tree 1\n", "tree 1\nauthor jdoe\n\n"] {
            assert_eq!(scan_message(empty.as_bytes(), &names()), [].into());
        }
    }

    /// Commits everything in the folder, with this message.
    fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "--all"]);
        git(dir, &["commit", "--message", message]);
    }

    fn write(dir: &TempDir, name: &str, contents: impl AsRef<[u8]>) {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// Scans what is new in `HEAD` since a commit, or everything. Returns what is found in
    /// each commit and tag, the oldest first.
    fn scan(dir: &TempDir, wanted: &str, since: Option<&str>) -> Vec<Vec<(Clue, Place)>> {
        let repo = Repo::open(dir.path()).unwrap();
        let find = |name: &str| git(dir.path(), &["rev-parse", name]);
        let since: Vec<_> = since.into_iter().map(find).collect();
        let since: Vec<_> = since.iter().map(String::as_str).collect();
        let new = repo.new_commits_and_tags(&[&find(wanted)], &since).unwrap();
        let found = repo.scan(&new, &names()).unwrap();
        assert_eq!(found.len(), new.len());
        let found = found.into_iter().map(|found| found.into_iter().collect());
        found.collect()
    }

    #[test]
    fn says_where_each_clue_is() {
        let dir = empty_repo();
        write(&dir, "file", "a\n\n/home/jdoe\nb\n");
        write(&dir, "notes/jdoe.txt", "");
        commit_all(dir.path(), "first\n\na@b.org");
        // The first commit already had the old lines and the name of the other file.
        write(&dir, "file", "a\nx\n\n/home/jdoe\nb\nc@d.org");
        write(&dir, "notes/jdoe.txt", "x\n");
        commit_all(dir.path(), "second");
        fs::remove_file(dir.path().join("file")).unwrap();
        commit_all(dir.path(), "removed");
        git(
            dir.path(),
            &["tag", "--annotate", "v1", "--message=x\njdoe"],
        );

        let second = vec![added(email("c@d.org"), "file", 6)];
        let tag = vec![message(user(), 2)];
        let expected = [
            vec![
                added(home(), "file", 3),
                filename(user(), "notes/jdoe.txt"),
                message(email("a@b.org"), 3),
            ],
            second.clone(),
            vec![],
            tag.clone(),
        ];
        assert_eq!(scan(&dir, "v1", None), expected);
        // Only what is new is searched.
        let expected = [second, vec![], tag];
        assert_eq!(scan(&dir, "v1", Some("HEAD~2")), expected);
        assert_eq!(scan(&dir, "v1", Some("v1")), [[]; 0]);
        // The folder that git runs in makes no difference.
        let repo = Repo::open(&dir.path().join("notes")).unwrap();
        let first = git(dir.path(), &["rev-parse", "HEAD~2"]);
        let new = repo.new_commits_and_tags(&[&first], &[]).unwrap();
        assert_eq!(repo.scan(&new, &names()).unwrap()[0].len(), 3);
    }

    #[test]
    fn a_moved_file_shows_only_its_new_name() {
        let dir = empty_repo();
        write(&dir, "a", "1\n2\n3\n4\n5\n6\n/home/jdoe\n");
        commit_all(dir.path(), "first");
        fs::remove_file(dir.path().join("a")).unwrap();
        write(&dir, "jdoe/b", "1\n2\n3\n4\n5\n6\n/home/jdoe\nc@d.org\n");
        commit_all(dir.path(), "moved");
        let expected = [
            added(email("c@d.org"), "jdoe/b", 8),
            filename(user(), "jdoe/b"),
        ];
        let mut found = scan(&dir, "HEAD", Some("HEAD~")).remove(0);
        found.reverse();
        assert_eq!(found, expected);
    }

    #[test]
    fn unusual_filenames_are_shown_as_they_are() {
        let dir = empty_repo();
        let names = [
            "with space",
            "quo\"te\\back",
            "tab\there",
            "line\nbreak",
            "\u{1}\u{e9}",
            " b ",
            "\"quoted\"",
        ];
        for name in names {
            write(&dir, &format!("{name}.jdoe"), "a@b.org");
        }
        commit_all(dir.path(), "names");
        let found = scan(&dir, "HEAD", None).remove(0);
        assert_eq!(found.len(), 2 * names.len());
        for name in names {
            let path = format!("{name}.jdoe");
            assert!(found.contains(&filename(user(), &path)), "{path:?}");
            let line = added(email("a@b.org"), &path, 1);
            assert!(found.contains(&line), "{path:?}");
        }
    }

    #[test]
    fn contents_that_look_like_changes_are_only_contents() {
        let dir = empty_repo();
        let hash = "a".repeat(40);
        write(&dir, "old", "- a\n-- jdoe\n@@ -1 +1 @@\n");
        commit_all(dir.path(), "first");
        let tricky = format!(
            "++ other\n+++ other\n@@ -1 +1,9 @@\n{hash}\n:000000 1 a b A\tjdoe\n\\ No newline\n-x\na@b.org"
        );
        write(&dir, "file", &tricky);
        write(&dir, "old", "new");
        commit_all(dir.path(), "second");
        let expected = [added(user(), "file", 5), added(email("a@b.org"), "file", 8)];
        assert_eq!(scan(&dir, "HEAD", Some("HEAD~")), [expected]);
    }

    #[test]
    fn a_merge_shows_only_what_no_parent_has() {
        let dir = empty_repo();
        write(&dir, "file", "1\n2\n3\n");
        commit_all(dir.path(), "base");
        git(dir.path(), &["switch", "--create", "side"]);
        write(&dir, "file", "1\nside@x.org\n3\n");
        write(&dir, "jdoe-side", "");
        commit_all(dir.path(), "side");
        git(dir.path(), &["switch", "main"]);
        write(&dir, "file", "1\nmain@x.org\n3\n");
        commit_all(dir.path(), "main");
        let merge = ["merge", "--strategy=ours", "--no-commit", "side"];
        git(dir.path(), &merge);
        write(&dir, "jdoe-side", "");
        write(&dir, "file", "1\nmain@x.org\nside@x.org\nmerge@x.org\n3\n");
        write(&dir, "jdoe-merge", "a@b.org\n");
        commit_all(dir.path(), "merge");
        let expected = [
            filename(user(), "jdoe-merge"),
            added(email("a@b.org"), "jdoe-merge", 1),
            added(email("merge@x.org"), "file", 4),
        ];
        assert_eq!(scan(&dir, "HEAD", Some("HEAD~")).pop().unwrap(), expected);
    }

    #[test]
    fn programs_and_links_are_searched_too() {
        let dir = empty_repo();
        write(
            &dir,
            "program",
            b"\x7fELF\0\x01\n\0/home/jdoe/src/main.rs\0",
        );
        std::os::unix::fs::symlink("/home/jdoe/x", dir.path().join("link")).unwrap();
        // The user's own settings make no difference.
        write(&dir, ".gitattributes", "* -diff\n");
        git(dir.path(), &["config", "diff.noprefix", "false"]);
        git(dir.path(), &["config", "diff.external", "false"]);
        commit_all(dir.path(), "first");
        let expected = [added(home(), "link", 1), added(home(), "program", 2)];
        assert_eq!(scan(&dir, "HEAD", None), [expected]);
    }

    #[test]
    fn works_with_longer_hashes() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--object-format=sha256"]);
        write(&dir, "file", "jdoe");
        commit_all(dir.path(), "first");
        assert_eq!(scan(&dir, "HEAD", None), [[added(user(), "file", 1)]]);
    }

    #[test]
    fn output_that_ends_too_early_is_an_error() {
        let hash = "a".repeat(40);
        let whole = format!("{hash}\n:0 1 a b A\tx\n\n+++ x\n@@ -0,0 +1,2 @@\n+a\n+b\n");
        let read = |diffs: &str| {
            let mut places = Vec::new();
            let see = |commit: &str, place, _: &[u8]| {
                assert_eq!(commit, hash);
                places.push(place);
            };
            read_diffs(&mut diffs.as_bytes(), see).map(|()| places.len())
        };
        assert_eq!(read(&whole).unwrap(), 3);
        assert!(read(whole.strip_suffix("+b\n").unwrap()).is_err());
        for broken in ["@@ x @@\n", "@@ -1 +x @@\n", ":0 1 a b A\n"] {
            assert!(read(broken).is_err(), "{broken}");
        }
    }
}
