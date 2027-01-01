//! Keeps submodules and Git LFS from connecting to other servers without a word. Git
//! connects to those directly, without Tor.

use std::collections::BTreeSet;
use std::env;
use std::error::Error;

use gittorrent_core::records::State;
use gittorrent_core::url::URL_SCHEME;
use gittorrent_gitio::links::{Links, Submodule, is_lfs_installed, skips_push};
use gittorrent_gitio::repo::Repo;
use gittorrent_gitio::settings::quote_for_shell;

use crate::fetch;

/// How many URLs one warning lists.
const MAX_LISTED: usize = 10;

const RISK: &str = "without Tor, which shows your IP address to";

const NO_LFS_SERVER: &str = "\
warning: this repo has Git LFS files, but doesn't say which server keeps them. LFS would look up a server named gittorrent without Tor, which shows that you use GitTorrent.
LFS downloads are now off in this repo, so new LFS files stay small text pointers. To get back those that this computer already has, run: git lfs checkout
";

/// Checks what a clone has just downloaded, before git writes any files. Returns what to
/// tell the user, first the warnings and then other advice. An error means that git must
/// not go on.
pub fn check_clone(repo: &Repo, state: &State) -> Result<(String, String), Box<dyn Error>> {
    // LFS can also be installed later.
    repo.turn_off_lfs_downloads()?;
    let links = repo.links(&fetch::hashes(state))?;
    let ordinary = ordinary_submodules(&links);
    if !ordinary.is_empty() && repo.will_fetch_submodules()? {
        return Err(format!(
            "--recurse-submodules would fetch these submodules directly, {RISK} the server:\n{}Clone the repo without that option instead",
            list(&ordinary)
        )
        .into());
    }
    let default = state.refs.get(&state.default_branch);
    let default: Vec<_> = default.into_iter().map(String::as_str).collect();
    let checked_out = repo.links(&default)?;
    let advice = fetch_command(&links, &checked_out).map(|command| {
        format!(
            "This repo has submodules that are shared with GitTorrent too. To fetch them, go to the new folder and run: {command}\n"
        )
    });
    Ok((warnings(&links), advice.unwrap_or_default()))
}

/// Checks what a fetch has just downloaded, before git changes any branches. Returns
/// warnings about what this repo didn't have before.
pub fn check_fetch(repo: &Repo, state: &State) -> Result<String, Box<dyn Error>> {
    let mut known = repo.all_tips()?;
    // The user may have fetched only some branches, but was warned about all of them.
    if let Some(last) = fetch::load(repo, state.repo)? {
        known.extend(fetch::hashes(&last).into_iter().map(str::to_owned));
    }
    let known: Vec<_> = known.iter().map(String::as_str).collect();
    let mut commits = fetch::hashes(state);
    let new = repo.links(&commits)?.since(&repo.links(&known)?);
    let mut text = warnings(&new);
    // With `git pull`, LFS would contact a server right after the warning.
    if new.lfs.iter().any(|url| is_ordinary(url)) {
        repo.turn_off_lfs_downloads()?;
    } else if !repo.are_lfs_downloads_off()? {
        commits.retain(|commit| !known.contains(commit));
        if repo.has_lfs_without_server(&commits)? {
            repo.turn_off_lfs_downloads()?;
            text += NO_LFS_SERVER;
        }
    }
    Ok(text)
}

/// Fails if Git LFS would connect to a server during a push. It does so as soon as git
/// knows the official branches, so this has to come before that.
pub fn check_push(repo: &Repo, remote: &str) -> Result<(), Box<dyn Error>> {
    if skips_push(env::var_os("GIT_LFS_SKIP_PUSH").as_deref()) || !is_lfs_installed() {
        return Ok(());
    }
    let commits = repo.local_commits()?;
    let commits: Vec<_> = commits.iter().map(String::as_str).collect();
    if !repo.has_lfs_hook()? && !repo.uses_lfs(&commits)? {
        return Ok(());
    }
    let command = fetch::git_command("push").and_then(|command| show_command(&command));
    let command = command.unwrap_or_else(|| format!("git push {} HEAD", quote(remote)));
    Err(format!(
        "Git LFS is set up in this repo. It would now upload files directly, {RISK} its server. GitTorrent doesn't share LFS files, only the small text pointers to them. To push without uploading files, run: GIT_LFS_SKIP_PUSH=1 {command}"
    )
    .into())
}

/// What `gittorrent init` says about a repo that shares this state, if it uses Git LFS.
pub fn describe_lfs(repo: &Repo, state: &State) -> Result<Option<&'static str>, Box<dyn Error>> {
    let uses_lfs = repo.uses_lfs(&fetch::hashes(state))?;
    Ok(uses_lfs.then_some(
        "This repo uses Git LFS. The LFS files themselves are not shared, only the small text pointers to them.",
    ))
}

/// Git turns a URL such as `../other` into an address that isn't GitTorrent's either.
fn is_ordinary(url: &str) -> bool {
    !url.starts_with(URL_SCHEME)
}

fn ordinary_submodules(links: &Links) -> Vec<String> {
    let ordinary = links
        .submodules
        .iter()
        .filter(|link| is_ordinary(&link.url));
    ordinary
        .map(|Submodule { url, path }| format!("{} (in {})", printable(url), printable(path)))
        .collect()
}

fn warnings(links: &Links) -> String {
    let mut text = String::new();
    let submodules = ordinary_submodules(links);
    if !submodules.is_empty() {
        text += &format!(
            "warning: this repo has submodules at ordinary URLs. Git would fetch them directly, {RISK} the server:\n{}",
            list(&submodules)
        );
    }
    let lfs = links.lfs.iter().filter(|url| is_ordinary(url));
    let lfs: Vec<_> = lfs.map(|url| printable(url)).collect();
    if !lfs.is_empty() {
        text += &format!(
            "warning: this repo keeps files at ordinary URLs with Git LFS. It would download them directly, {RISK} the server:\n{}LFS downloads are now off in this repo, so those files stay small text pointers. To download them anyway, run: git lfs pull --exclude=\n",
            list(&lfs)
        );
    }
    text
}

fn list(items: &[String]) -> String {
    let mut text = String::new();
    for item in items.iter().take(MAX_LISTED) {
        text += &format!("  {item}\n");
    }
    if items.len() > MAX_LISTED {
        text += &format!("  and {} more\n", items.len() - MAX_LISTED);
    }
    text
}

/// Escapes characters that could change the terminal display.
pub(crate) fn printable(text: &str) -> String {
    let mut shown = String::new();
    for c in text.chars() {
        match c {
            // These would be escaped too, but can't change anything.
            '\'' | '"' => shown.push(c),
            _ => shown.extend(c.escape_debug()),
        }
    }
    shown
}

/// The command that fetches the submodules with GitTorrent URLs, if there are any. Git
/// doesn't allow such URLs in submodules by default. The command allows no others.
fn fetch_command(links: &Links, checked_out: &Links) -> Option<String> {
    let has_gittorrent =
        |links: &Links| links.submodules.iter().any(|link| !is_ordinary(&link.url));
    let mut command =
        "git -c protocol.allow=never -c protocol.gittorrent.allow=always submodule update --init"
            .to_owned();
    if !has_gittorrent(links) {
        return None;
    }
    if links.submodules.iter().any(|link| is_ordinary(&link.url)) {
        // Without their folders, git would stop at the first ordinary one.
        let paths: BTreeSet<_> = checked_out
            .submodules
            .iter()
            .filter(|link| !is_ordinary(&link.url) && !link.path.contains(char::is_control))
            .map(|link| quote(&link.path))
            .collect();
        if paths.is_empty() {
            return None;
        }
        command += " --";
        for path in paths {
            command += &format!(" {path}");
        }
    }
    Some(command)
}

/// Writes a command whose parts end with zero bytes as the user would type it.
fn show_command(command: &[u8]) -> Option<String> {
    let command = std::str::from_utf8(command).ok()?;
    let parts: Vec<_> = command.split_terminator('\0').collect();
    if parts.iter().any(|part| part.contains(char::is_control)) {
        return None;
    }
    Some(parts.into_iter().map(quote).collect::<Vec<_>>().join(" "))
}

/// Quotes text for a shell if it needs that.
fn quote(text: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c);
    if !text.is_empty() && text.chars().all(is_plain) {
        return text.to_owned();
    }
    String::from_utf8_lossy(&quote_for_shell(text.as_bytes())).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARY: &str = "gittorrent://ab?peer=cd.onion";

    fn links(submodules: &[(&str, &str)], lfs: &[&str]) -> Links {
        let submodule = |&(url, path): &(&str, &str)| Submodule {
            url: url.to_owned(),
            path: path.to_owned(),
        };
        Links {
            submodules: submodules.iter().map(submodule).collect(),
            lfs: lfs.iter().map(|&url| url.to_owned()).collect(),
        }
    }

    #[test]
    fn only_gittorrent_urls_cause_no_warning() {
        assert_eq!(warnings(&Links::default()), "");
        assert_eq!(warnings(&links(&[(LIBRARY, "a")], &[LIBRARY])), "");

        for url in [
            "https://x.example/y",
            "git@x.example:y",
            "../y",
            "/srv/y",
            "gittorrent::https://x.example",
            "GITTORRENT://ab",
        ] {
            let text = warnings(&links(&[(LIBRARY, "a"), (url, "b c")], &[]));
            assert!(text.contains(&format!("  {url} (in b c)\n")), "{text}");
            assert!(text.contains("shows your IP address"), "{text}");
            assert!(!text.contains(LIBRARY) && !text.contains("LFS"), "{text}");
            let text = warnings(&links(&[], &[LIBRARY, url]));
            assert!(text.contains(&format!("  {url}\n")), "{text}");
            assert!(text.contains("shows your IP address"), "{text}");
            assert!(!text.contains(LIBRARY), "{text}");
            assert!(!text.contains("submodules"), "{text}");
        }
    }

    #[test]
    fn a_warning_is_short_and_cant_change_the_terminal() {
        let urls: Vec<_> = (10..35).map(|number| format!("https://{number}")).collect();
        let urls: Vec<_> = urls.iter().map(String::as_str).collect();
        let text = warnings(&links(&[], &urls));
        assert!(text.contains("  https://19\n  and 15 more\n"), "{text}");
        assert!(!text.contains("https://20"), "{text}");

        let text = warnings(&links(&[("a\u{1b}[2J\nwarning: b", "\u{202e}c")], &["\r"]));
        assert!(!text.contains(['\u{1b}', '\u{202e}', '\r']), "{text}");
        assert_eq!(text.lines().count(), 5, "{text}");
    }

    #[test]
    fn the_command_fetches_only_gittorrent_submodules() {
        let start = "git -c protocol.allow=never -c protocol.gittorrent.allow=always submodule update --init";
        let command = |all: &Links, checked_out: &Links| fetch_command(all, checked_out);
        let ordinary = links(&[("https://x", "x")], &[]);
        assert_eq!(command(&Links::default(), &Links::default()), None);
        assert_eq!(command(&ordinary, &ordinary), None);

        // This also works for a branch other than the default one.
        let only = links(&[(LIBRARY, "a"), (LIBRARY, "b")], &[]);
        assert_eq!(command(&only, &Links::default()).unwrap(), start);

        let mixed = [(LIBRARY, "it's b"), (LIBRARY, "a"), ("https://x", "x")];
        let mixed = links(&mixed, &[]);
        let expected = format!(r"{start} -- 'it'\''s b' a");
        assert_eq!(command(&mixed, &mixed).unwrap(), expected);
        assert_eq!(command(&mixed, &ordinary), None);
        let hidden = links(&[(LIBRARY, "a\u{1b}"), ("https://x", "x")], &[]);
        assert_eq!(command(&hidden, &hidden), None);
    }

    #[test]
    fn shows_a_command_as_the_user_would_type_it() {
        let show = |command: &[u8]| show_command(command);
        let push = b"git\0push\0--force-with-lease=main:ab\0origin\0a b\0$x\0\0";
        let expected = "git push --force-with-lease=main:ab origin 'a b' '$x' ''";
        assert_eq!(show(push).unwrap(), expected);
        assert_eq!(show(b"git\0push\0a\nb\0"), None);
        assert_eq!(show(b"git\0push\0\xff\0"), None);
    }
}
