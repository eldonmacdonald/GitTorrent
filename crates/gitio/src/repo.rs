//! Finds out what a git repo contains, and adds remotes to it.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct Repo {
    dir: PathBuf,
}

/// The branches and tags to share, as they are now.
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The full name of the branch that is checked out.
    pub default_branch: String,
    /// The full name of each branch and tag, with the hash of its git object.
    pub refs: BTreeMap<String, String>,
}

impl Repo {
    /// Finds the git repo that contains `dir`.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let repo = Self {
            dir: dir.to_owned(),
        };
        let output = repo.run(&["rev-parse", "--git-dir"], "")?;
        let message = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() && message.contains("not a git repository") {
            return Err(io::Error::other(
                "this folder isn't in a git repo. Go to the repo's folder, or create a repo with: git init",
            ));
        }
        succeeded(output)?;
        Ok(repo)
    }

    /// Returns the name and URL of each remote.
    pub fn remotes(&self) -> io::Result<Vec<(String, String)>> {
        let pattern = r"^remote\..*\.url$";
        let output = self.run(&["config", "--null", "--get-regexp", pattern], "")?;
        if output.status.code() == Some(1) {
            return Ok(Vec::new()); // Nothing matches.
        }
        let remotes = String::from_utf8_lossy(&succeeded(output)?)
            .split_terminator('\0')
            .filter_map(|entry| {
                let (key, url) = entry.split_once('\n')?;
                let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
                Some((name.to_owned(), url.to_owned()))
            })
            .collect();
        Ok(remotes)
    }

    /// Adds a remote, or returns false if the repo already has one by that name.
    pub fn add_remote(&self, name: &str, url: &str) -> io::Result<bool> {
        let output = self.run(&["remote", "add", name, url], "")?;
        if output.status.code() == Some(3) {
            return Ok(false);
        }
        succeeded(output)?;
        Ok(true)
    }

    /// Lists the current branch and the tags in its history, or every local
    /// branch and tag. Fails if any of their history is missing.
    pub fn snapshot(&self, all: bool) -> io::Result<Snapshot> {
        let head = self.run(&["symbolic-ref", "--quiet", "HEAD"], "")?;
        let default_branch = text(head.stdout)?.trim_end().to_owned();
        let Some(name) = default_branch.strip_prefix("refs/heads/") else {
            return Err(io::Error::other(
                "no branch is checked out. Switch to the branch to share, such as with: git switch main",
            ));
        };

        let commit = format!("{default_branch}^{{commit}}");
        let commit = self.run(&["rev-parse", "--verify", "--quiet", &commit], "")?;
        if !commit.status.success() {
            return Err(io::Error::other(format!(
                "the branch '{name}' has no commits yet. Make a commit first"
            )));
        }

        let shallow = self.run(&["rev-parse", "--is-shallow-repository"], "")?;
        if succeeded(shallow)? == b"true\n" {
            return Err(io::Error::other(
                "this is a shallow clone, so part of its history is missing. To download the rest, run: git fetch --unshallow",
            ));
        }

        let merged = format!("--merged={default_branch}");
        let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
        if all {
            args.extend(["refs/heads", "refs/tags"]);
        } else {
            args.extend([&merged, &default_branch, "refs/tags"]);
        }
        let refs: BTreeMap<_, _> = text(succeeded(self.run(&args, "")?)?)?
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, hash)| (name.to_owned(), hash.to_owned()))
            .collect();

        // This reads the whole history, and fails if any of it is missing.
        let hashes: String = refs.values().map(|hash| format!("{hash}\n")).collect();
        let args = ["rev-list", "--objects", "--quiet", "--stdin"];
        succeeded(self.run(&args, &hashes)?).map_err(|error| {
            io::Error::other(format!(
                "part of this repo's history is missing or damaged. If it was cloned with --filter, clone it again without that and share the new clone. {error}"
            ))
        })?;

        Ok(Snapshot {
            default_branch,
            refs,
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs git with `input`, and returns its output even if git fails.
    pub(crate) fn run(&self, args: &[&str], input: &str) -> io::Result<Output> {
        output_of(command(&self.dir, args), input)
    }
}

/// Prepares to run git in `dir`. What it prints to stdout is captured.
pub(crate) fn command(dir: &Path, args: &[&str]) -> Command {
    let mut git = Command::new("git");
    git.args(args)
        .current_dir(dir)
        // In a partial clone, git would otherwise connect directly to the remote
        // to download missing objects.
        .env("GIT_ALLOW_PROTOCOL", "")
        // Look at the real history, not at what `git replace` shows instead.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        // Keep messages in English, so that they can be recognized.
        .env("LC_ALL", "C")
        .stdout(Stdio::piped());
    git
}

/// Runs git with `input`, and returns what it printed even if it fails.
pub(crate) fn output_of(mut git: Command, input: &str) -> io::Result<Output> {
    let mut child = git
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("can't run git: {e}")))?;
    // Every command used here reads all of its input before it prints much, so
    // this can't get stuck. If git stops early, its own error says why.
    let written = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    if output.status.success() {
        written?;
    }
    Ok(output)
}

/// Returns what git printed, or an error with git's message if it failed.
pub(crate) fn succeeded(output: Output) -> io::Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let message = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!("git says: {}", message.trim())))
}

fn text(output: Vec<u8>) -> io::Result<String> {
    String::from_utf8(output).map_err(|_| {
        io::Error::other("a branch or tag has a name that isn't valid UTF-8. Rename it")
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use tempfile::TempDir;

    use super::*;

    /// Runs git as someone testing it would, without the developer's settings.
    pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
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

    pub(crate) fn commit(dir: &Path, contents: &str) {
        std::fs::write(dir.join("file"), contents).unwrap();
        git(dir, &["add", "file"]);
        git(dir, &["commit", "--message", contents]);
    }

    pub(crate) fn empty_repo() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        dir
    }

    /// Has the tags `old` and `new` on `main`, then a commit and the tag
    /// `side-tag` that are only on the branch `side`.
    pub(crate) fn repo_with_history() -> TempDir {
        let dir = empty_repo();
        commit(dir.path(), "one");
        git(dir.path(), &["tag", "old"]);
        commit(dir.path(), "two");
        git(dir.path(), &["tag", "--annotate", "new", "--message=new"]);
        git(dir.path(), &["switch", "--create", "side"]);
        commit(dir.path(), "three");
        git(dir.path(), &["tag", "side-tag"]);
        git(dir.path(), &["switch", "main"]);
        dir
    }

    fn snapshot(dir: &Path, all: bool) -> io::Result<Snapshot> {
        Repo::open(dir).unwrap().snapshot(all)
    }

    fn names(snapshot: &Snapshot) -> Vec<&str> {
        snapshot.refs.keys().map(String::as_str).collect()
    }

    fn assert_fails<T>(result: io::Result<T>, reason: &str) {
        let error = result.err().expect(reason).to_string();
        assert!(error.contains(reason), "{error}");
    }

    #[test]
    fn a_snapshot_has_the_current_branch_and_the_tags_in_its_history() {
        let dir = repo_with_history();
        let main = snapshot(dir.path(), false).unwrap();
        assert_eq!(main.default_branch, "refs/heads/main");
        assert_eq!(
            names(&main),
            ["refs/heads/main", "refs/tags/new", "refs/tags/old"]
        );
        for (name, hash) in &main.refs {
            assert_eq!(*hash, git(dir.path(), &["rev-parse", name]));
        }

        git(dir.path(), &["switch", "side"]);
        let side = snapshot(dir.path(), false).unwrap();
        assert_eq!(side.default_branch, "refs/heads/side");
        assert_eq!(
            names(&side),
            [
                "refs/heads/side",
                "refs/tags/new",
                "refs/tags/old",
                "refs/tags/side-tag"
            ]
        );
    }

    #[test]
    fn a_snapshot_of_all_has_every_local_branch_and_tag() {
        let dir = repo_with_history();
        // These aren't local branches or tags.
        git(dir.path(), &["update-ref", "refs/remotes/x/main", "main"]);
        git(dir.path(), &["update-ref", "refs/notes/commits", "main"]);
        // A tag doesn't have to be on a commit.
        git(dir.path(), &["tag", "files", "main^{tree}"]);

        let all = snapshot(dir.path(), true).unwrap();
        assert_eq!(all.default_branch, "refs/heads/main");
        assert_eq!(
            names(&all),
            [
                "refs/heads/main",
                "refs/heads/side",
                "refs/tags/files",
                "refs/tags/new",
                "refs/tags/old",
                "refs/tags/side-tag"
            ]
        );
    }

    #[test]
    fn a_snapshot_follows_the_real_history_and_not_replacements() {
        let dir = repo_with_history();
        git(dir.path(), &["replace", "--graft", "main"]);
        assert_eq!(git(dir.path(), &["rev-list", "--count", "main"]), "1");
        let main = snapshot(dir.path(), false).unwrap();
        assert!(main.refs.contains_key("refs/tags/old"));
    }

    #[test]
    fn works_in_a_subfolder() {
        let dir = repo_with_history();
        let subfolder = dir.path().join("sub");
        std::fs::create_dir(&subfolder).unwrap();
        assert_eq!(
            snapshot(&subfolder, true).unwrap(),
            snapshot(dir.path(), true).unwrap()
        );
    }

    #[test]
    fn refuses_a_folder_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_fails(Repo::open(dir.path()), "git init");
    }

    #[test]
    fn passes_on_other_problems_that_git_reports() {
        let dir = empty_repo();
        std::fs::write(dir.path().join(".git/config"), "[broken").unwrap();
        assert_fails(Repo::open(dir.path()), "git says: fatal: bad config");
    }

    #[test]
    fn refuses_a_branch_without_commits() {
        let dir = empty_repo();
        assert_fails(snapshot(dir.path(), false), "'main' has no commits yet");
        assert_fails(snapshot(dir.path(), true), "'main' has no commits yet");
    }

    #[test]
    fn refuses_a_repo_without_a_branch_checked_out() {
        let dir = repo_with_history();
        git(dir.path(), &["switch", "--detach"]);
        assert_fails(snapshot(dir.path(), false), "no branch is checked out");
        assert_fails(snapshot(dir.path(), true), "no branch is checked out");
    }

    /// Clones over a transport that supports `--depth` and `--filter`.
    fn clone(source: &Path, option: &str) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(source, &["config", "uploadpack.allowFilter", "true"]);
        let url = format!("file://{}", source.display());
        git(dir.path(), &["clone", option, &url, "."]);
        dir
    }

    #[test]
    fn refuses_a_shallow_clone_until_it_has_the_whole_history() {
        let source = repo_with_history();
        let dir = clone(source.path(), "--depth=1");
        assert_fails(snapshot(dir.path(), false), "git fetch --unshallow");

        git(dir.path(), &["fetch", "--unshallow", "--tags"]);
        assert_eq!(
            snapshot(dir.path(), false).unwrap(),
            snapshot(source.path(), false).unwrap()
        );
    }

    #[test]
    fn refuses_a_partial_clone_without_downloading_the_rest() {
        let source = repo_with_history();
        let dir = clone(source.path(), "--filter=blob:none");
        let objects = || git(dir.path(), &["count-objects", "--verbose"]);
        let before = objects();
        assert_fails(snapshot(dir.path(), false), "cloned with --filter");
        assert_eq!(objects(), before);
    }

    #[test]
    fn lists_remotes() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert_eq!(repo.remotes().unwrap(), []);

        git(dir.path(), &["remote", "add", "a.b", "https://a.example"]);
        git(dir.path(), &["remote", "add", "c", "c d"]);
        let expected = [("a.b", "https://a.example"), ("c", "c d")];
        assert_eq!(
            repo.remotes().unwrap(),
            expected.map(|(name, url)| (name.to_owned(), url.to_owned()))
        );
    }

    #[test]
    fn never_replaces_a_remote() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert!(repo.add_remote("origin", "first").unwrap());
        assert!(!repo.add_remote("origin", "second").unwrap());
        let expected = [("origin".to_owned(), "first".to_owned())];
        assert_eq!(repo.remotes().unwrap(), expected);
    }
}
