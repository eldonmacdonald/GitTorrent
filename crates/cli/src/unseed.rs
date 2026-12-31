//! Stops seeding a repo, and deletes what this node stores of it.

use std::error::Error;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use gittorrent::local;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::RepoId;
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;

/// How many others the URL for getting the repo again names. More would only make it
/// longer.
const MAX_NAMED: usize = 3;

pub fn unseed(data_dir: &Path, id: &str) -> Result<(), Box<dyn Error>> {
    let see_ids = "To see the IDs of your repos, run: gittorrent status";
    let repo = RepoId::parse(id).ok_or_else(|| {
        format!("'{id}' isn't a repo ID, which has 64 characters from 0 to 9 and a to f. {see_ids}")
    })?;
    // This also finds one that is damaged.
    if !Store::new(data_dir).repos()?.contains(&repo) {
        return Err(format!("this node doesn't have the repo {repo}. {see_ids}").into());
    }

    if io::stderr().is_terminal() {
        eprintln!("Asking others whether they have this repo too. This can take a few minutes...");
    }
    let others = local::find_copies(data_dir, repo);
    if let Err(reason) = &others {
        println!("{}", describe_risk(&reason.to_string()));
        if !confirm(&mut io::stdin().lock(), &mut io::stdout())? {
            return Err("the answer wasn't 'yes', so nothing was changed".into());
        }
    }
    local::remove(data_dir, repo)?;
    println!("{}", describe_removal(repo, &others.unwrap_or_default()));
    Ok(())
}

fn describe_risk(reason: &str) -> String {
    format!(
        "Warning: nobody else is known to have the newest state of this repo: {reason}.\nIf nobody has it, deleting it here means that the repo is lost, and nobody can clone it any more."
    )
}

/// Asks whether to go on. Without an answer, that is a no.
fn confirm(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<bool> {
    write!(output, "To delete it anyway, type yes: ")?;
    output.flush()?;
    let mut answer = Vec::new();
    input.read_until(b'\n', &mut answer)?;
    if answer.last() != Some(&b'\n') {
        // Otherwise, whatever comes next would be on the same line.
        writeln!(output)?;
    }
    Ok(answer.trim_ascii().eq_ignore_ascii_case(b"yes"))
}

/// What the user has to know afterwards. `others` have the repo too.
fn describe_removal(repo: RepoId, others: &[OnionAddress]) -> String {
    let mut text = "Stopped seeding the repo, and deleted what this node stored of it. Your own git repos weren't changed.
Copies that others have remain, because GitTorrent can't delete those.
This node seeds the repo again only if you clone, fetch or push it again."
        .to_owned();
    if !others.is_empty() {
        let peers = others.iter().copied().take(MAX_NAMED).collect();
        let url = RepoUrl { repo, peers };
        text += &format!(
            "\nThe address where this node served it is gone for good. This URL has the addresses of others instead: {url}\nIf your own git repo still uses the old address, run this there before you fetch or push: git remote set-url origin '{url}'"
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_yes_counts() {
        for (answer, expected) in [
            ("yes\n", true),
            (" YES \r\n", true),
            ("yes", true),
            ("y\n", false),
            ("no\n", false),
            ("\nyes\n", false),
            ("yes, no\n", false),
            ("", false),
        ] {
            let mut output = Vec::new();
            let confirmed = confirm(&mut answer.as_bytes(), &mut output).unwrap();
            assert_eq!(confirmed, expected, "{answer:?}");
            let output = String::from_utf8(output).unwrap();
            assert!(output.starts_with("To delete it anyway"), "{output}");
            assert_eq!(output.ends_with('\n'), !answer.contains('\n'), "{answer:?}");
        }
    }

    #[test]
    fn says_what_remains_and_where_to_get_the_repo_again() {
        let repo = RepoId::parse(&"ab".repeat(32)).unwrap();
        let remains = "Copies that others have remain";
        let alone = describe_removal(repo, &[]);
        assert!(alone.contains(remains), "{alone}");
        assert!(!alone.contains("gittorrent://"), "{alone}");

        let others: Vec<_> = (1..=5)
            .map(|byte| OnionAddress::from_public_key([byte; 32]))
            .collect();
        let text = describe_removal(repo, &others);
        assert!(text.contains(remains), "{text}");
        let url = RepoUrl {
            repo,
            peers: others[..3].to_vec(),
        };
        let advice = format!("git remote set-url origin '{url}'");
        assert!(text.ends_with(&advice), "{text}");
    }
}
