//! Works out which packs a git repo still needs. For that, each repo remembers the
//! last official state that it got completely.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use gittorrent_core::chunks::PackId;
use gittorrent_core::files::{create_private_dir, describe, write_private};
use gittorrent_core::records::{Records, RepoId, State};
use gittorrent_gitio::repo::Repo;

/// Lists the packs that bring a git repo up to the `official` state.
pub fn packs_to_get(repo: &Repo, official: &State) -> io::Result<Vec<PackId>> {
    if repo.has_history(&hashes(official))? {
        return Ok(Vec::new());
    }
    let mut last = load(repo, official.repo)?;
    // Git deletes what no branch or tag needs any more, such as after a branch was
    // deleted. New packs can build on that.
    if let Some(state) = &last
        && !repo.has_history(&hashes(state))?
    {
        last = None;
    }
    Ok(new_packs(official, last.as_ref()))
}

/// Whether this state is newer than the last one that a git repo got.
pub fn is_new(repo: &Repo, state: &State) -> io::Result<bool> {
    match load(repo, state.repo)? {
        Some(last) => Ok(last.number < state.number),
        None => Ok(!repo.has_history(&hashes(state))?),
    }
}

/// Fails if a git repo already got a newer state than this one. The node can have
/// forgotten that, such as when its data was deleted, and git would go back to the old
/// one without saying so.
pub fn refuse_older(repo: &Repo, state: &State) -> io::Result<()> {
    match load(repo, state.repo)? {
        Some(last) if last.number > state.number => Err(io::Error::other(format!(
            "this repo already has the official state number {}, but only the older number {} can be found now. Try again later, when others are online",
            last.number, state.number
        ))),
        _ => Ok(()),
    }
}

/// Lists the packs that whoever has everything in the state `last` needs for the
/// `official` one. Without `last`, those are all packs.
pub fn new_packs(official: &State, last: Option<&State>) -> Vec<PackId> {
    let new = last
        // A peer that is behind can offer an older state, with branches that were
        // deleted since.
        .filter(|last| last.number < official.number)
        .and_then(|last| official.packs.strip_prefix(&last.packs[..]))
        .unwrap_or(&official.packs);
    let mut listed = HashSet::new();
    let is_first = |pack: &PackId| listed.insert(*pack);
    new.iter().copied().filter(is_first).collect()
}

/// Remembers that a git repo has everything in this state, if that is so.
pub fn remember(repo: &Repo, official: &State, records: &Records) -> io::Result<()> {
    if !repo.has_history(&hashes(official))? {
        return Ok(());
    }
    let path = path(repo, official.repo)?;
    let contents = postcard::to_allocvec(records).map_err(io::Error::other)?;
    if fs::read(&path).is_ok_and(|old| old == contents) {
        return Ok(());
    }
    create_private_dir(path.parent().unwrap())
        .and_then(|()| write_private(&path, &contents))
        .map_err(|e| describe(e, "can't write", &path))
}

/// Returns the last state that was remembered. If that is damaged, there is none,
/// because it only saves time.
pub fn load(repo: &Repo, id: RepoId) -> io::Result<Option<State>> {
    let path = path(repo, id)?;
    match fs::read(&path) {
        Ok(bytes) => {
            let records: Option<Records> = postcard::from_bytes(&bytes).ok();
            Ok(records.and_then(|records| records.verify(id).ok()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(describe(e, "can't read", &path)),
    }
}

fn path(repo: &Repo, id: RepoId) -> io::Result<PathBuf> {
    Ok(repo.data_dir()?.join(id.to_string()))
}

/// The git objects at which its branches and tags are.
pub fn hashes(state: &State) -> Vec<&str> {
    state.refs.values().map(String::as_str).collect()
}

/// Whether git runs this program for `git fetch`, which `git pull` uses too. When
/// there is nothing new, git asks for the same as for `git ls-remote`, so only its
/// own command tells.
pub fn is_fetch() -> bool {
    git_command("fetch").is_some()
}

/// Returns the whole command, such as `git push origin main`, if git runs this program
/// for the `git push` or other subcommand with this name. Each part ends with a zero
/// byte.
pub fn git_command(name: &str) -> Option<Vec<u8>> {
    // Between that command and this program is `git remote-gittorrent`.
    let parent = std::os::unix::process::parent_id();
    let command = |process: u32| {
        let command = fs::read(format!("/proc/{process}/cmdline")).ok()?;
        (subcommand(&command) == Some(name.as_bytes())).then_some(command)
    };
    command(parent).or_else(|| command(parent_of(parent)?))
}

fn parent_of(process: u32) -> Option<u32> {
    let status = fs::read(format!("/proc/{process}/status")).ok()?;
    let status = String::from_utf8_lossy(&status);
    let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
    parent.trim().parse().ok()
}

/// Finds the `fetch` in `git -C folder fetch origin`, where each part ends with a
/// zero byte.
fn subcommand(command: &[u8]) -> Option<&[u8]> {
    let mut parts = command.split(|&byte| byte == 0);
    let program = OsStr::from_bytes(parts.next()?);
    if std::path::Path::new(program).file_name() != Some(OsStr::new("git")) {
        return None;
    }
    while let Some(part) = parts.next() {
        match part {
            // The next part belongs to these.
            b"-C" | b"-c" | b"--git-dir" | b"--work-tree" | b"--namespace" | b"--config-env" => {
                parts.next();
            }
            _ if part.starts_with(b"-") => {}
            _ => return Some(part),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use gittorrent_core::chunks::Manifest;
    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::Genesis;
    use tempfile::TempDir;

    use super::*;

    fn pack(contents: &str) -> PackId {
        Manifest::of(contents.as_bytes()).unwrap().id()
    }

    /// Signs states of one repo.
    struct Founder {
        identity: Identity,
        genesis: Genesis,
    }

    impl Founder {
        fn new() -> Self {
            let identity = Identity::generate(Nickname::parse("alice").unwrap()).unwrap();
            let genesis = Genesis::generate(identity.public_key()).unwrap();
            Self { identity, genesis }
        }

        /// The state where `main` is at this commit.
        fn state(&self, number: u64, main: &str, packs: &[&str]) -> (State, Records) {
            let state = State {
                repo: self.genesis.id(),
                number,
                default_branch: "refs/heads/main".to_owned(),
                refs: [("refs/heads/main".to_owned(), main.to_owned())].into(),
                packs: packs.iter().map(|contents| pack(contents)).collect(),
            };
            let records = Records::new(&self.genesis, &state, &self.identity);
            (state, records)
        }
    }

    #[test]
    fn only_what_is_listed_after_the_last_state_is_new() {
        let founder = Founder::new();
        let state = |number, packs| founder.state(number, &"a".repeat(40), packs).0;
        let last = state(2, &["a", "b"]);
        for (number, official, expected) in [
            (3, &["a", "b", "c"][..], &["c"][..]),
            (5, &["a", "b", "c", "d"], &["c", "d"]),
            (3, &["a", "b"], &[]),
            // Something was deleted and came back.
            (4, &["a", "b", "a"], &["a"]),
            (6, &["a", "b", "a", "c", "a"], &["a", "c"]),
            // It doesn't follow on the last state.
            (3, &["a", "c"], &["a", "c"]),
            (3, &["a"], &["a"]),
            // From a peer that is behind.
            (1, &["a", "b"], &["a", "b"]),
            (2, &["a", "b"], &["a", "b"]),
        ] {
            let new = new_packs(&state(number, official), Some(&last));
            let expected: Vec<_> = expected.iter().map(|contents| pack(contents)).collect();
            assert_eq!(new, expected, "{number} {official:?}");
        }
        // Each one is needed only once.
        let all = new_packs(&state(3, &["a", "b", "a"]), None);
        assert_eq!(all, [pack("a"), pack("b")]);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A repo with one commit, and the hash of that.
    fn repo() -> (TempDir, Repo, String) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(dir.path(), &["commit", "--allow-empty", "--message=one"]);
        let repo = Repo::open(dir.path()).unwrap();
        let hash = git(dir.path(), &["rev-parse", "HEAD"]);
        (dir, repo, hash)
    }

    #[test]
    fn a_repo_needs_only_the_packs_since_the_state_that_it_remembers() {
        let (_dir, repo, main) = repo();
        let founder = Founder::new();
        let (first, records) = founder.state(1, &main, &["a", "b"]);
        let (next, next_records) = founder.state(2, &"1".repeat(40), &["a", "b", "c"]);
        let all = [pack("a"), pack("b"), pack("c")];
        assert_eq!(packs_to_get(&repo, &next).unwrap(), all);
        // It has all of this, even though nobody told it before.
        assert_eq!(packs_to_get(&repo, &first).unwrap(), []);
        for (state, expected) in [(&first, false), (&next, true)] {
            assert_eq!(is_new(&repo, state).unwrap(), expected);
        }

        remember(&repo, &first, &records).unwrap();
        assert_eq!(packs_to_get(&repo, &next).unwrap(), all[2..]);
        // It doesn't have this one yet.
        remember(&repo, &next, &next_records).unwrap();
        assert_eq!(packs_to_get(&repo, &next).unwrap(), all[2..]);
        for (state, expected) in [(&first, false), (&next, true)] {
            assert_eq!(is_new(&repo, state).unwrap(), expected);
        }
        // Here, only a branch was deleted, which needs no new commits.
        let (without, _) = founder.state(3, &main, &["a", "b", "c"]);
        assert!(is_new(&repo, &without).unwrap());
        // It never goes back.
        for state in [&first, &next, &without] {
            refuse_older(&repo, state).unwrap();
        }
        remember(
            &repo,
            &without,
            &founder.state(3, &main, &["a", "b", "c"]).1,
        )
        .unwrap();
        refuse_older(&repo, &without).unwrap();
        for (state, number) in [(&first, 1), (&next, 2)] {
            let error = refuse_older(&repo, state).unwrap_err().to_string();
            let expected = format!(
                "already has the official state number 3, but only the older number {number} can"
            );
            assert!(error.contains(&expected), "{error}");
        }
        // Another repo has nothing to do with that.
        refuse_older(&repo, &Founder::new().state(1, &main, &["a"]).0).unwrap();
        let (other, _) = Founder::new().state(2, &"1".repeat(40), &["a", "b", "c"]);
        assert_eq!(packs_to_get(&repo, &other).unwrap(), all);
    }

    #[test]
    fn a_repo_needs_every_pack_if_what_it_remembers_is_gone_or_damaged() {
        let (dir, repo, main) = repo();
        let founder = Founder::new();
        let (first, records) = founder.state(1, &main, &["a"]);
        let (next, _) = founder.state(2, &"1".repeat(40), &["a", "b"]);
        let all = [pack("a"), pack("b")];
        remember(&repo, &first, &records).unwrap();
        assert_eq!(packs_to_get(&repo, &next).unwrap(), all[1..]);

        let path = path(&repo, first.repo).unwrap();
        let good = fs::read(&path).unwrap();
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        for contents in [&bad[..], b""] {
            fs::write(&path, contents).unwrap();
            assert_eq!(packs_to_get(&repo, &next).unwrap(), all);
        }
        fs::write(&path, good).unwrap();

        git(dir.path(), &["switch", "--orphan", "other"]);
        git(dir.path(), &["branch", "--delete", "--force", "main"]);
        git(dir.path(), &["reflog", "expire", "--expire=now", "--all"]);
        git(dir.path(), &["gc", "--prune=now"]);
        assert_eq!(packs_to_get(&repo, &next).unwrap(), all);
    }

    #[test]
    fn finds_the_subcommand_of_git() {
        for (command, expected) in [
            ("git fetch origin", Some("fetch")),
            ("/usr/lib/git-core/git fetch --all", Some("fetch")),
            ("git -C fetch -c a.b=fetch --no-pager pull", Some("pull")),
            ("git --git-dir=x --work-tree x fetch", Some("fetch")),
            ("git ls-remote fetch", Some("ls-remote")),
            ("git remote-gittorrent fetch url", Some("remote-gittorrent")),
            ("git --version", None),
            ("git", None),
            ("bash fetch", None),
            ("", None),
        ] {
            let bytes = command.replace(' ', "\0") + "\0";
            // The last part is empty, because every part ends with a zero byte.
            let found = subcommand(bytes.as_bytes()).filter(|part| !part.is_empty());
            assert_eq!(found, expected.map(str::as_bytes), "{command}");
        }
    }

    #[test]
    fn finds_the_parent_of_a_process() {
        let parent = std::os::unix::process::parent_id();
        assert_eq!(parent_of(std::process::id()), Some(parent));
        assert_eq!(parent_of(u32::MAX), None);
        // Cargo runs this.
        assert!(!is_fetch());
    }
}
