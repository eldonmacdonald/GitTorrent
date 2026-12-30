//! Takes identifying details out of commits. This works on git's own format,
//! because everything else has to stay as it is, byte for byte.

use std::io;

const DAY: u64 = 24 * 60 * 60;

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
    let mut is_signature = false;
    let mut rest = commit;
    // An empty line ends the headers. The message follows it.
    while !rest.is_empty() && !rest.starts_with(b"\n") {
        let end = rest.iter().position(|&byte| byte == b'\n');
        let (line, after) = rest.split_at(end.map_or(rest.len(), |end| end + 1));
        rest = after;
        // Headers with several lines start all but the first with a space.
        if !line.starts_with(b" ") {
            is_signature = line.starts_with(b"gpgsig ") || line.starts_with(b"gpgsig-sha256 ");
            was_signed |= is_signature;
        }
        if is_signature {
            continue;
        }
        if line.starts_with(b"author ") || line.starts_with(b"committer ") {
            hidden.extend(at_midnight(line).ok_or_else(|| {
                io::Error::other("git made a commit with a date in an unknown format")
            })?);
        } else {
            hidden.extend(line);
        }
    }
    hidden.extend(rest);
    Ok(Hidden {
        commit: hidden,
        was_signed,
    })
}

/// Takes a line such as `author alice <alice@example.com> 1700000000 +0100`.
fn at_midnight(line: &[u8]) -> Option<Vec<u8>> {
    let end_of_email = line.iter().rposition(|&byte| byte == b'>')?;
    let (person, date) = line.split_at(end_of_email + 1);
    let date = std::str::from_utf8(date).ok()?;
    // The seconds since 1970 are the same in every timezone.
    let (seconds, _timezone) = date.trim().split_once(' ')?;
    let seconds: u64 = seconds.parse().ok()?;
    let date = format!(" {} +0000\n", seconds - seconds % DAY);
    Some([person, date.as_bytes()].concat())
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
}
