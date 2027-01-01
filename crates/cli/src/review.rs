//! Shows maintainers the patches that wait for a review. Whoever submitted one chose its
//! title and nickname, so neither can be trusted.

use std::error::Error;
use std::io;
use std::path::Path;

use gittorrent_core::identity::MAX_NICKNAME_LENGTH;
use gittorrent_core::records::{Patch, PatchId, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::{RepoUrl, URL_SCHEME};
use gittorrent_gitio::repo::Repo;

use crate::commits::list_published;
use crate::links::printable;

/// A patch that isn't merged, or why it can't be shown.
type Listed = (PatchId, io::Result<Patch>);

/// Lists the unmerged patches that this node has for a git repo's GitTorrent remotes, and
/// returns what to tell the user. This works without the daemon.
pub fn list(data_dir: &Path, repo: &Repo) -> Result<String, Box<dyn Error>> {
    let store = Store::new(data_dir);
    let mut lists: Vec<(String, RepoId, Vec<Listed>)> = Vec::new();
    for (name, url) in repo.remotes()? {
        if !url.starts_with(URL_SCHEME) {
            continue;
        }
        let id = RepoUrl::parse(&url)?.repo;
        // The same repo can be there twice, with the addresses of other peers.
        if lists.iter().any(|(_, listed, _)| *listed == id) {
            continue;
        }
        let patches = unmerged(&store, id)?.ok_or_else(|| {
            format!("this node doesn't have the repo at the remote '{name}' yet. To get it and its patches, run: git fetch {name}")
        })?;
        lists.push((name, id, patches));
    }
    match &lists[..] {
        [] => Err("this repo has no GitTorrent remote, so there are no patches for it".into()),
        [(_, _, patches)] => Ok(describe(patches)),
        lists => {
            let texts = lists
                .iter()
                .map(|(name, _, patches)| format!("Remote '{name}': {}", describe(patches)));
            Ok(texts.collect::<Vec<_>>().join("\n\n"))
        }
    }
}

/// Returns `None` if this node doesn't have the repo.
fn unmerged(store: &Store, repo: RepoId) -> io::Result<Option<Vec<Listed>>> {
    let Some(state) = store.state(repo)? else {
        return Ok(None);
    };
    let mut patches = store.patches(repo)?;
    let unsent = store.unsent_patches(repo)?;
    patches.extend(unsent.into_iter().map(|(patch, _)| patch));
    patches.sort_unstable();
    // A crash can leave one in both places.
    patches.dedup();
    if patches.is_empty() {
        // Reading everything that is official takes a while.
        return Ok(Some(Vec::new()));
    }
    let is_sha256 = state.refs.values().any(|hash| hash.len() == 64);
    let (published, _) = list_published(store, &state, is_sha256)?;
    let mut unmerged = Vec::new();
    for id in patches {
        match store.read_patch(repo, id) {
            // A patch is merged once its newest commit is official.
            Ok(Some(patch)) if published.contains(&patch.head) => {}
            Ok(Some(patch)) => unmerged.push((id, Ok(patch))),
            // It was removed in the meantime.
            Ok(None) => {}
            Err(error) => unmerged.push((id, Err(error))),
        }
    }
    Ok(Some(unmerged))
}

/// Everything that someone else chose is on a line of its own, so that it can't pass as
/// something else, such as a fingerprint.
fn describe(patches: &[Listed]) -> String {
    let mut text = match patches.len() {
        0 => {
            return "There are no unmerged patches. To look for new ones, run: git fetch"
                .to_owned();
        }
        1 => "1 unmerged patch:".to_owned(),
        count => format!("{count} unmerged patches:"),
    };
    for (id, patch) in patches {
        text += &format!("\n\nPatch {id}\n");
        text += &match patch {
            Ok(patch) => format!(
                "  Title:       {}\n  Nickname:    {}\n  Fingerprint: {}",
                printable(&patch.title),
                nickname(&patch.nickname),
                patch.author
            ),
            Err(error) => format!("  Problem: {error}"),
        };
    }
    text
}

/// An honest one is never cut.
fn nickname(nickname: &str) -> String {
    let short: String = nickname.chars().take(MAX_NICKNAME_LENGTH).collect();
    let dots = if short.len() < nickname.len() {
        "..."
    } else {
        ""
    };
    printable(&short) + dots
}

#[cfg(test)]
mod tests {
    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;

    use super::*;

    fn patch(nickname: &str, title: &str) -> Patch {
        let author = Identity::generate(Nickname::parse("a").unwrap()).unwrap();
        Patch {
            repo: Genesis::generate(author.public_key()).unwrap().id(),
            author: author.public_key(),
            random: [1; 32],
            revision: 1,
            nickname: nickname.to_owned(),
            title: title.to_owned(),
            day: 20_454,
            base: Vec::new(),
            head: "a".repeat(40),
            pack: Manifest::of(&b"pack"[..]).unwrap().id(),
        }
    }

    #[test]
    fn each_patch_is_shown_with_its_id_title_nickname_and_fingerprint() {
        // Only the fingerprints tell these two authors apart.
        let (first, second) = (patch("Bob", "Fix 'it'"), patch("Bob", "Fix \\ it é"));
        let expected = format!(
            "2 unmerged patches:

Patch {}
  Title:       Fix 'it'
  Nickname:    Bob
  Fingerprint: {}

Patch {}
  Title:       Fix \\\\ it é
  Nickname:    Bob
  Fingerprint: {}",
            first.id(),
            first.author,
            second.id(),
            second.author
        );
        assert_ne!(first.author, second.author);
        let patches = [(first.id(), Ok(first)), (second.id(), Ok(second))];
        assert_eq!(describe(&patches), expected);
        assert!(describe(&patches[..1]).starts_with("1 unmerged patch:\n"));
    }

    #[test]
    fn without_patches_it_says_how_to_look_for_new_ones() {
        let text = describe(&[]);
        assert!(text.contains("no unmerged patches"), "{text}");
        assert!(text.ends_with("run: git fetch"), "{text}");
    }

    #[test]
    fn titles_and_nicknames_cant_change_the_terminal_or_add_lines() {
        let bad = "\u{1b}[2J\r\n\u{7}\u{8}\u{9b}\u{202e}\u{200b}\u{2028}x";
        let shown = r"\u{1b}[2J\r\n\u{7}\u{8}\u{9b}\u{202e}\u{200b}\u{2028}x";
        let patch = patch(bad, bad);
        let text = describe(&[(patch.id(), Ok(patch))]);
        let is_harmless = |c: char| c == '\n' || c == ' ' || c.is_ascii_graphic();
        assert!(text.chars().all(is_harmless), "{text:?}");
        assert_eq!(text.lines().count(), 6, "{text}");
        for name in ["Title:       ", "Nickname:    "] {
            assert!(text.contains(&format!("  {name}{shown}\n")), "{text}");
        }
    }

    #[test]
    fn only_a_nickname_that_breaks_the_rules_is_cut() {
        let longest = "é".repeat(MAX_NICKNAME_LENGTH);
        assert_eq!(nickname(&longest), longest);
        let long = format!("{longest}é");
        assert_eq!(nickname(&long), format!("{longest}..."));
    }

    #[test]
    fn a_damaged_patch_doesnt_hide_the_others() {
        let (good, bad) = (patch("Bob", "good"), patch("Bob", "bad"));
        let damaged = Err(io::Error::other("it is damaged"));
        let text = describe(&[(bad.id(), damaged), (good.id(), Ok(good))]);
        let problem = format!("Patch {}\n  Problem: it is damaged\n", bad.id());
        assert!(text.contains(&problem), "{text}");
        assert!(text.contains("  Title:       good\n"), "{text}");
    }
}
