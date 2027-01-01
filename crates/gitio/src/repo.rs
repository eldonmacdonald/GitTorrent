//! Finds out what a git repo contains, and changes its remotes, settings, branches and
//! tags.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::{fs, thread};

use crate::pack::Object;
use crate::sanitize::hide_time;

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

    /// Undoes `add_remote`.
    pub fn remove_new_remote(&self, name: &str) -> io::Result<()> {
        let section = format!("remote.{name}");
        let args = ["config", "--local", "--remove-section", &section];
        succeeded(self.run(&args, "")?)?;
        Ok(())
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

    /// Finds what the user calls `name`, such as a branch or `HEAD~2`. Returns the
    /// hash and the kind of that git object, such as "commit".
    pub fn find(&self, name: &str) -> io::Result<(String, String)> {
        let args = ["cat-file", "--batch-check=%(objectname) %(objecttype)"];
        let found = text(succeeded(self.run(&args, &format!("{name}\n"))?)?)?;
        match found.trim_end().split_once(' ') {
            Some((hash, kind)) if found.trim_end() != format!("{name} missing") => {
                Ok((hash.to_owned(), kind.to_owned()))
            }
            _ => Err(io::Error::other(format!("this repo has no '{name}'"))),
        }
    }

    /// Whether the history of the commit `new` contains the commit `old`. Both must
    /// be in this repo.
    pub fn is_ancestor(&self, old: &str, new: &str) -> io::Result<bool> {
        let output = self.run(&["merge-base", "--is-ancestor", old, new], "")?;
        if output.status.code() == Some(1) {
            return Ok(false);
        }
        succeeded(output)?;
        Ok(true)
    }

    /// Leaves out the commits that are in the history of another one of these. All of them
    /// must be in this repo.
    pub fn independent(&self, commits: &[&str]) -> io::Result<Vec<String>> {
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let args = [&["merge-base", "--independent"], commits].concat();
        let output = succeeded(self.run(&args, "")?)?;
        Ok(text(output)?.lines().map(str::to_owned).collect())
    }

    /// The folder for what GitTorrent keeps about this repo, which may not exist
    /// yet. All of the repo's worktrees share it.
    pub fn data_dir(&self) -> io::Result<PathBuf> {
        let dir = self.ask(&["--path-format=absolute", "--git-common-dir"])?;
        Ok(Path::new(OsStr::from_bytes(&dir)).join("gittorrent"))
    }

    /// Changes a setting of only this repo.
    pub(crate) fn set(&self, key: &str, value: &OsStr) -> io::Result<()> {
        let mut git = command(&self.dir, &["config", "--local", "--replace-all", key]);
        git.arg(value);
        succeeded(output_of(git, b"")?)?;
        Ok(())
    }

    /// Returns the hashes of the newest commit's parents.
    pub fn parents(&self) -> io::Result<Vec<String>> {
        let output = succeeded(self.run(&["rev-parse", "HEAD^@"], "")?)?;
        Ok(text(output)?.lines().map(str::to_owned).collect())
    }

    /// Replaces the newest commit with one that differs only in its dates, which
    /// are midnight UTC. Nobody else may have that commit yet. The index and the
    /// files aren't touched. Returns whether this removed a signature.
    pub fn hide_time_of_newest_commit(&self) -> io::Result<bool> {
        let head = ["rev-parse", "--verify", "HEAD^{commit}"];
        let old = text(succeeded(self.run(&head, "")?)?)?;
        let old = old.trim_end();
        let commit = succeeded(self.run(&["cat-file", "commit", old], "")?)?;
        let hidden = hide_time(&commit)?;
        if hidden.commit == commit {
            return Ok(false);
        }
        let write = ["hash-object", "-t", "commit", "-w", "--stdin"];
        let git = command(&self.dir, &write);
        let new = text(succeeded(output_of(git, &hidden.commit)?)?)?;
        // This fails if something else has changed the branch since.
        let reason = "gittorrent: hide the time";
        let update = ["update-ref", "-m", reason, "HEAD", new.trim_end(), old];
        succeeded(self.run(&update, "")?)?;
        Ok(hidden.was_signed)
    }

    /// Lists the local branches and tags, and `HEAD` if no branch is checked out, each
    /// with the hash of its git object.
    pub fn local_refs(&self) -> io::Result<BTreeMap<String, String>> {
        let format = "--format=%(refname) %(objectname) %(symref)";
        let args = ["for-each-ref", format, "refs/heads", "refs/tags"];
        let mut refs: BTreeMap<_, _> = text(succeeded(self.run(&args, "")?)?)?
            .lines()
            // One that only points to another branch moves with that.
            .filter_map(|line| line.strip_suffix(' ')?.split_once(' '))
            .map(|(name, hash)| (name.to_owned(), hash.to_owned()))
            .collect();
        let branch = self.run(&["symbolic-ref", "--quiet", "HEAD"], "")?;
        if branch.status.code() == Some(1) {
            let head = self.ask(&["--verify", "HEAD"])?;
            refs.insert("HEAD".to_owned(), text(head)?);
        }
        Ok(refs)
    }

    /// Whether `git rebase` or `git am` has stopped halfway, in any worktree. It goes on
    /// from commits that it remembers by their hashes.
    pub fn is_rebasing(&self) -> io::Result<bool> {
        let common = self.ask(&["--path-format=absolute", "--git-common-dir"])?;
        let common = PathBuf::from(OsStr::from_bytes(&common));
        let mut dirs = Vec::new();
        match fs::read_dir(common.join("worktrees")) {
            Ok(worktrees) => {
                for worktree in worktrees {
                    dirs.push(worktree?.path());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        dirs.push(common);
        let mut folders = dirs
            .iter()
            .flat_map(|dir| ["rebase-merge", "rebase-apply"].map(|name| dir.join(name)));
        Ok(folders.any(|folder| folder.exists()))
    }

    /// Saves these commits and tags, without any name for them yet.
    pub fn save(&self, new: &[&Object]) -> io::Result<()> {
        // One process for each of them would take minutes in a repo with a long history.
        let folder = tempfile::tempdir()?;
        for (kind, is_tag) in [("commit", false), ("tag", true)] {
            let new: Vec<_> = new.iter().filter(|o| o.is_tag == is_tag).collect();
            let mut paths = Vec::new();
            for object in &new {
                let path = folder.path().join(&object.hash);
                fs::write(&path, &object.content)?;
                paths.extend(path.as_os_str().as_bytes());
                paths.push(b'\n');
            }
            let write = ["hash-object", "-t", kind, "-w", "--no-filters"];
            let mut git = command(&self.dir, &write);
            git.arg("--stdin-paths");
            let saved = text(succeeded(output_of(git, &paths)?)?)?;
            if !saved.lines().eq(new.iter().map(|object| &object.hash)) {
                return Err(io::Error::other("git saved something else than expected"));
            }
        }
        Ok(())
    }

    /// Moves branches, tags and other names, and notes the `reason`. Each move has a full
    /// name, the new hash and the old one. A hash of only zeros means that the name doesn't
    /// exist then. If anything else has changed one of them since, none is moved. The index
    /// and the files aren't touched.
    pub fn move_refs(&self, moves: &[(&str, &str, &str)], reason: &str) -> io::Result<()> {
        let mut updates = String::new();
        for (name, new, old) in moves {
            updates += &format!("update {name}\0{new}\0{old}\0");
        }
        let update = ["update-ref", "-m", reason, "--no-deref", "-z", "--stdin"];
        succeeded(self.run(&update, &updates)?)?;
        Ok(())
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs git with `input`, and returns its output even if git fails.
    pub(crate) fn run(&self, args: &[&str], input: &str) -> io::Result<Output> {
        output_of(command(&self.dir, args), input.as_bytes())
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
pub(crate) fn output_of(mut git: Command, input: &[u8]) -> io::Result<Output> {
    let mut child = git
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("can't run git: {e}")))?;
    let mut stdin = child.stdin.take().unwrap();
    // Some commands print a lot before they have read everything.
    let (written, output) = thread::scope(|scope| {
        let written = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output();
        (written.join().unwrap(), output)
    });
    let output = output?;
    // If git stops early, its own error says why.
    if output.status.success() {
        written?;
    }
    Ok(output)
}

/// Runs git with `input`, while `read` reads what it prints. That can be too much to keep
/// in memory.
pub(crate) fn read_output<T>(
    mut git: Command,
    input: &[u8],
    read: impl FnOnce(&mut dyn BufRead) -> io::Result<T>,
) -> io::Result<T> {
    let mut child = git
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("can't run git: {e}")))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (written, message, result) = thread::scope(|scope| {
        let written = scope.spawn(move || stdin.write_all(input));
        let message = scope.spawn(move || {
            let mut message = Vec::new();
            stderr.read_to_end(&mut message).map(|_| message)
        });
        let result = read(&mut stdout);
        // If that failed early, this keeps git from waiting for it.
        drop(stdout);
        (written.join().unwrap(), message.join().unwrap(), result)
    });
    let status = child.wait()?;
    let result = result?;
    succeeded(Output {
        status,
        stdout: Vec::new(),
        stderr: message?,
    })?;
    written?;
    Ok(result)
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
    fn commits_in_the_history_of_others_are_left_out() {
        let dir = repo_with_history();
        let repo = Repo::open(dir.path()).unwrap();
        let [old, new, side] =
            ["old", "new^{commit}", "side"].map(|name| git(dir.path(), &["rev-parse", name]));
        let independent = |commits: &[&str]| repo.independent(commits).unwrap();
        assert_eq!(independent(&[]), Vec::<String>::new());
        assert_eq!(independent(&[&old]), [&old[..]]);
        assert_eq!(independent(&[&old, &side, &new]), [&side[..]]);
        git(dir.path(), &["switch", "--create", "other", "old"]);
        commit(dir.path(), "other");
        let other = git(dir.path(), &["rev-parse", "other"]);
        let mut both = independent(&[&other, &old, &new]);
        both.sort();
        let mut expected = [new, other];
        expected.sort();
        assert_eq!(both, expected);
        assert!(repo.independent(&[&"0".repeat(40)]).is_err());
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
    fn finds_an_object_by_any_name() {
        let dir = repo_with_history();
        let repo = Repo::open(dir.path()).unwrap();
        for (name, kind) in [
            ("main", "commit"),
            ("refs/heads/side", "commit"),
            ("HEAD~1", "commit"),
            ("new", "tag"),
            ("main^{tree}", "tree"),
            ("main:file", "blob"),
        ] {
            let hash = git(dir.path(), &["rev-parse", name]);
            assert_eq!(repo.find(name).unwrap(), (hash, kind.to_owned()));
        }
        let unknown = "1".repeat(40);
        for name in ["missing", "-x", "", &unknown] {
            assert_fails(repo.find(name), "this repo has no '");
        }
    }

    #[test]
    fn knows_whether_a_commit_is_in_the_history_of_another() {
        let dir = repo_with_history();
        let repo = Repo::open(dir.path()).unwrap();
        for (old, new, expected) in [
            ("main", "side", true),
            ("old", "main", true),
            ("main", "main", true),
            ("side", "main", false),
        ] {
            assert_eq!(repo.is_ancestor(old, new).unwrap(), expected, "{old} {new}");
        }
        assert_fails(repo.is_ancestor(&"1".repeat(40), "main"), "git says: ");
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

    /// Makes a commit by someone else at a time that isn't midnight, on `HEAD`.
    fn commit_at(dir: &Path, date: &str) -> String {
        let output = Command::new("git")
            .args(["commit", "--allow-empty", "--message=subject\n\n body \n"])
            .current_dir(dir)
            .envs([("GIT_AUTHOR_NAME", "A"), ("GIT_AUTHOR_EMAIL", "a@x")])
            .envs([("GIT_COMMITTER_NAME", "C"), ("GIT_COMMITTER_EMAIL", "c@x")])
            .envs([("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn hiding_the_time_changes_only_the_dates_of_the_newest_commit() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            git(dir, &["init", &format!("--object-format={format}")]);
            commit(dir, "one");
            commit(dir, "two");
            let old = commit_at(dir, "1700000000 +0530");
            // Neither of these is part of it.
            std::fs::write(dir.join("staged"), "x").unwrap();
            git(dir, &["add", "staged"]);
            std::fs::write(dir.join("file"), "changed").unwrap();
            let status = git(dir, &["status", "--porcelain"]);

            let repo = Repo::open(dir).unwrap();
            assert!(!repo.hide_time_of_newest_commit().unwrap());
            let raw = |hash: &str| git(dir, &["cat-file", "commit", hash]);
            let expected = raw(&old).replace("1700000000 +0530", "1699920000 +0000");
            assert_eq!(raw("HEAD"), expected);
            assert_eq!(git(dir, &["status", "--porcelain"]), status);
            assert_eq!(git(dir, &["branch", "--show-current"]), "main");
            assert_eq!(repo.parents().unwrap(), [git(dir, &["rev-parse", "HEAD~"])]);

            // There is nothing left to do.
            let new = git(dir, &["rev-parse", "HEAD"]);
            repo.hide_time_of_newest_commit().unwrap();
            assert_eq!(git(dir, &["rev-parse", "HEAD"]), new);
        }
    }

    #[test]
    fn hiding_the_time_works_without_a_branch_and_in_the_first_commit() {
        let dir = empty_repo();
        commit_at(dir.path(), "1700000000 +0000");
        git(dir.path(), &["switch", "--detach"]);
        let main = git(dir.path(), &["rev-parse", "main"]);
        let repo = Repo::open(dir.path()).unwrap();
        repo.hide_time_of_newest_commit().unwrap();
        assert_eq!(
            git(dir.path(), &["log", "--format=%at %ct"]),
            "1699920000 1699920000"
        );
        assert_eq!(git(dir.path(), &["rev-parse", "main"]), main);
        assert_eq!(repo.parents().unwrap(), [""; 0]);
    }

    #[test]
    fn hiding_the_time_fails_without_a_commit() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert_fails(repo.hide_time_of_newest_commit(), "git says: ");
    }

    #[test]
    fn every_worktree_has_the_same_data_folder() {
        let dir = repo_with_history();
        // Git shows the real path.
        let expected = dir.path().canonicalize().unwrap().join(".git/gittorrent");
        let folder = tempfile::tempdir().unwrap();
        let worktree = folder.path().join("worktree");
        git(
            dir.path(),
            &["worktree", "add", worktree.to_str().unwrap(), "side"],
        );
        let subfolder = dir.path().join("sub");
        std::fs::create_dir(&subfolder).unwrap();
        for dir in [dir.path(), &worktree, &subfolder] {
            let repo = Repo::open(dir).unwrap();
            assert_eq!(repo.data_dir().unwrap(), expected, "{}", dir.display());
        }
    }

    #[test]
    fn a_setting_replaces_every_earlier_value() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        for value in ["one", "two"] {
            git(dir.path(), &["config", "--add", "user.name", value]);
        }
        repo.set("user.name", OsStr::new("three")).unwrap();
        let values = git(dir.path(), &["config", "--local", "--get-all", "user.name"]);
        assert_eq!(values, "three");
    }

    #[test]
    fn lists_what_can_be_pushed_and_nothing_twice() {
        let dir = repo_with_history();
        let dir = dir.path();
        let repo = Repo::open(dir).unwrap();
        git(
            dir,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );
        git(dir, &["update-ref", "refs/remotes/x/main", "main"]);
        git(dir, &["update-ref", "refs/notes/commits", "main"]);
        let branches = ["refs/heads/main", "refs/heads/side"];
        let tags = ["refs/tags/new", "refs/tags/old", "refs/tags/side-tag"];
        let refs = repo.local_refs().unwrap();
        let names: Vec<_> = refs.keys().map(String::as_str).collect();
        assert_eq!(names, [&branches[..], &tags].concat());
        for (name, hash) in &refs {
            assert_eq!(*hash, git(dir, &["rev-parse", name]));
        }

        git(dir, &["switch", "--detach", "side~"]);
        let refs = repo.local_refs().unwrap();
        assert_eq!(refs["HEAD"], git(dir, &["rev-parse", "side~"]));
        assert_eq!(refs.len(), 6);

        let empty = empty_repo();
        let repo = Repo::open(empty.path()).unwrap();
        assert_eq!(repo.local_refs().unwrap(), BTreeMap::new());
    }

    #[test]
    fn notices_a_rebase_in_any_worktree() {
        let dir = repo_with_history();
        let folder = tempfile::tempdir().unwrap();
        let worktree = folder.path().join("worktree");
        let add = ["worktree", "add", worktree.to_str().unwrap(), "side"];
        git(dir.path(), &add);
        let both = [dir.path(), &worktree].map(|dir| Repo::open(dir).unwrap());
        let is_rebasing = || both.each_ref().map(|repo| repo.is_rebasing().unwrap());
        for dir in [dir.path(), &worktree] {
            assert_eq!(is_rebasing(), [false; 2]);
            // This stops the rebase before its first commit.
            let edit = [
                "-c",
                "sequence.editor=echo break >",
                "rebase",
                "--interactive",
            ];
            git(dir, &[&edit[..], &["HEAD~"]].concat());
            assert_eq!(is_rebasing(), [true; 2]);
            git(dir, &["rebase", "--abort"]);
        }
        assert_eq!(is_rebasing(), [false; 2]);
    }

    /// The newest commit on `side` and the tag `new`, each with another message.
    fn changed(dir: &Path) -> Vec<Object> {
        let change = |name: &str, is_tag: bool| {
            let kind = if is_tag { "tag" } else { "commit" };
            let old = git(dir, &["cat-file", kind, name]);
            let content = format!("{old} changed\n").into_bytes();
            let hash = crate::count::hash_object(is_tag, &content, false);
            Object {
                hash,
                is_tag,
                content,
            }
        };
        vec![change("side", false), change("new", true)]
    }

    #[test]
    fn all_branches_and_tags_move_or_none() {
        let dir = repo_with_history();
        let dir = dir.path();
        let repo = Repo::open(dir).unwrap();
        git(dir, &["switch", "side"]);
        std::fs::write(dir.join("file"), "changed").unwrap();
        std::fs::write(dir.join("staged"), "x").unwrap();
        git(dir, &["add", "staged"]);
        let status = git(dir, &["status", "--porcelain"]);
        let objects = changed(dir);
        let new: Vec<_> = objects.iter().collect();
        let refs = repo.local_refs().unwrap();
        let (side, tag) = (&refs["refs/heads/side"], &refs["refs/tags/new"]);
        let (new_side, new_tag) = (&new[0].hash, &new[1].hash);

        // Something else has changed the second one.
        let moves: [(&str, &str, &str); 2] = [
            ("refs/heads/side", new_side, side),
            ("refs/tags/new", new_tag, side),
        ];
        repo.save(&new).unwrap();
        assert_fails(repo.move_refs(&moves, "why"), "git says: ");
        assert_eq!(repo.local_refs().unwrap(), refs);

        let moves: [(&str, &str, &str); 2] = [
            ("refs/heads/side", new_side, side),
            ("refs/tags/new", new_tag, tag),
        ];
        repo.move_refs(&moves, "why").unwrap();
        let mut expected = refs.clone();
        expected.insert("refs/heads/side".to_owned(), new_side.clone());
        expected.insert("refs/tags/new".to_owned(), new_tag.clone());
        assert_eq!(repo.local_refs().unwrap(), expected);
        assert_eq!(git(dir, &["log", "-1", "--format=%s"]), "three changed");
        assert_eq!(git(dir, &["status", "--porcelain"]), status);
        assert_eq!(git(dir, &["rev-parse", "side@{1}"]), *side);
        let reason = git(dir, &["reflog", "-1", "--format=%gs", "side"]);
        assert_eq!(reason, "why");
        git(dir, &["fsck", "--strict"]);
    }

    #[test]
    fn moving_works_without_a_branch() {
        let dir = repo_with_history();
        let dir = dir.path();
        git(dir, &["switch", "--detach", "side"]);
        let repo = Repo::open(dir).unwrap();
        let old = git(dir, &["rev-parse", "side"]);
        let objects = changed(dir);
        let new = &objects[0];
        repo.save(&[new]).unwrap();
        repo.move_refs(&[("HEAD", &new.hash, &old)], "why").unwrap();
        assert_eq!(git(dir, &["rev-parse", "HEAD"]), new.hash);
        assert_eq!(git(dir, &["rev-parse", "side"]), old);
    }

    #[test]
    fn moving_can_create_and_delete_names_but_never_replaces_one() {
        let dir = repo_with_history();
        let dir = dir.path();
        let repo = Repo::open(dir).unwrap();
        let refs = repo.local_refs().unwrap();
        let tag = &refs["refs/tags/new"];
        let nothing = "0".repeat(40);
        let moves: [(&str, &str, &str); 2] = [
            ("refs/x/new", tag, &nothing),
            ("refs/tags/new", &nothing, tag),
        ];
        git(dir, &["update-ref", "refs/x/new", "main"]);
        assert_fails(repo.move_refs(&moves, "why"), "git says: ");
        assert_eq!(repo.local_refs().unwrap(), refs);

        git(dir, &["update-ref", "-d", "refs/x/new"]);
        repo.move_refs(&moves, "why").unwrap();
        assert_eq!(git(dir, &["rev-parse", "refs/x/new"]), *tag);
        assert!(!repo.local_refs().unwrap().contains_key("refs/tags/new"));
    }

    #[test]
    fn a_new_remote_can_be_removed_again() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        git(dir.path(), &["remote", "add", "other", "https://a.example"]);
        let config = || std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
        let before = config();
        assert!(repo.add_remote("origin", "https://b.example").unwrap());
        repo.remove_new_remote("origin").unwrap();
        assert_eq!(config(), before);
    }

    #[test]
    fn git_refuses_to_save_a_damaged_commit() {
        let dir = repo_with_history();
        let repo = Repo::open(dir.path()).unwrap();
        let bad = Object {
            hash: "1".repeat(40),
            is_tag: false,
            content: b"no commit".to_vec(),
        };
        assert_fails(repo.save(&[&bad]), "git says: ");
    }
}
