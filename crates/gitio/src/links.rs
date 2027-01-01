//! Finds what makes git connect to other servers directly, without Tor: submodules
//! and Git LFS.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

use gittorrent_core::url::URL_SCHEME;

use crate::repo::{Repo, command, output_of, succeeded};

/// Where the submodules and LFS files of some commits are.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub submodules: BTreeSet<Submodule>,
    /// The URLs of LFS servers.
    pub lfs: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Submodule {
    pub url: String,
    /// Its folder in the repo.
    pub path: String,
}

impl Links {
    /// Leaves out what is also in `known`. A submodule that only moved to another folder
    /// isn't new.
    pub fn since(mut self, known: &Self) -> Self {
        let urls: BTreeSet<_> = known.submodules.iter().map(|known| &known.url).collect();
        self.submodules.retain(|new| !urls.contains(&new.url));
        self.lfs.retain(|url| !known.lfs.contains(url));
        self
    }

    fn add_submodules(&mut self, settings: &[(String, String)]) {
        for (key, url) in settings {
            let Some(name) = name_in(key, ".url") else {
                continue;
            };
            let is_path = |key: &str| name_in(key, ".path") == Some(name);
            let path = settings.iter().rev().find(|(key, _)| is_path(key));
            self.submodules.insert(Submodule {
                url: url.clone(),
                path: path.map_or(name, |(_, path)| path).to_owned(),
            });
        }
    }

    fn add_lfs(&mut self, settings: &[(String, String)]) {
        // Such as `lfs.url`, `lfs.pushurl` and `remote.origin.lfsurl`.
        let urls = settings.iter().filter(|(key, _)| {
            (key.starts_with("lfs.") || key.starts_with("remote.")) && key.ends_with("url")
        });
        self.lfs.extend(urls.map(|(_, url)| url.clone()));
    }
}

/// Finds the `a.b` in `submodule.a.b.url`.
fn name_in<'a>(key: &'a str, setting: &str) -> Option<&'a str> {
    key.strip_prefix("submodule.")?.strip_suffix(setting)
}

impl Repo {
    /// Finds the submodules and LFS servers in the files of these commits or tags.
    /// Those that this repo doesn't have are left out.
    pub fn links(&self, commits: &[&str]) -> io::Result<Links> {
        let mut links = Links::default();
        for contents in self.read(commits, ".gitmodules")? {
            links.add_submodules(&self.parse_settings(&contents)?);
        }
        for contents in self.read(commits, ".lfsconfig")? {
            links.add_lfs(&self.parse_settings(&contents)?);
        }
        Ok(links)
    }

    /// Whether these commits or tags have files that Git LFS keeps elsewhere.
    pub fn uses_lfs(&self, commits: &[&str]) -> io::Result<bool> {
        let names: String = commits.iter().map(|c| format!("{c}^{{tree}}\n")).collect();
        let check = ["cat-file", "--batch-check=%(objectname)"];
        let trees = succeeded(self.run(&check, &names)?)?;
        let trees = String::from_utf8_lossy(&trees);
        // For anything that isn't there, git prints more than a hash.
        let trees: BTreeSet<_> = trees.lines().filter(|line| !line.contains(' ')).collect();
        let empty = succeeded(self.run(&["hash-object", "-t", "tree", "--stdin"], "")?)?;
        let empty = String::from_utf8_lossy(&empty);

        // Every folder can have such a file. Compared to an empty tree, all are new.
        let pairs: String = trees
            .iter()
            .map(|tree| format!("{} {tree}\n", empty.trim_end()))
            .collect();
        let find = [
            "diff-tree",
            "--stdin",
            "-r",
            "--no-renames",
            "--no-abbrev",
            "--",
            ":(top,glob)**/.gitattributes",
        ];
        let found = succeeded(self.run(&find, &pairs)?)?;
        let found = String::from_utf8_lossy(&found);
        // Such as `:000000 100644 <no hash> <hash> A<tab><path>`.
        let files: BTreeSet<_> = found
            .lines()
            .filter(|line| line.starts_with(':'))
            .filter_map(|line| line.split(' ').nth(3))
            .collect();
        let files = self.read_all(files.into_iter().map(str::to_owned))?;
        Ok(files.iter().any(|contents| tracks_lfs_files(contents)))
    }

    /// Whether one of these commits or tags has LFS files without a server that LFS could
    /// get them from. LFS then takes the host in the git remote's URL for one. For
    /// GitTorrent's URLs, that is `gittorrent`, which it looks up without Tor.
    pub fn has_lfs_without_server(&self, commits: &[&str]) -> io::Result<bool> {
        // The user's own setting counts more than what is in the repo.
        let own = self.run(&["config", "--get", "lfs.url"], "")?;
        let own = String::from_utf8_lossy(&own.stdout);
        if is_server(own.trim_end()) || !self.uses_lfs(commits)? {
            return Ok(false);
        }
        for commit in commits {
            if self.uses_lfs(&[commit])? && !self.names_lfs_server(commit)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn names_lfs_server(&self, commit: &str) -> io::Result<bool> {
        for contents in self.read(&[commit], ".lfsconfig")? {
            let settings = self.parse_settings(&contents)?;
            let mut urls = settings.iter().filter(|(key, _)| key == "lfs.url");
            // As usual in git's settings, the last one counts.
            if urls.next_back().is_some_and(|(_, url)| is_server(url)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a hook of the user runs Git LFS during `git push`. That connects to a
    /// server even if there are no LFS files.
    pub fn has_lfs_hook(&self) -> io::Result<bool> {
        let get = ["config", "--null", "--type=path", "--get-all"];
        let set = self.run(&[&get[..], &["core.hooksPath"]].concat(), "")?;
        // GitTorrent's own hooks run those in the folder that git would use without it.
        // This looks at every folder that it could be.
        let mut folders: Vec<_> = set
            .stdout
            .split(|&byte| byte == 0)
            .filter(|folder| !folder.is_empty())
            .map(|folder| self.dir().join(OsStr::from_bytes(folder)))
            .collect();
        folders.push(self.data_dir()?.with_file_name("hooks"));
        Ok(folders.iter().any(|folder| {
            let hook = fs::read(folder.join("pre-push")).unwrap_or_default();
            hook.windows(3).any(|part| part == b"lfs")
        }))
    }

    /// The newest commit of each local branch, and the one that is checked out.
    pub fn local_commits(&self) -> io::Result<Vec<String>> {
        self.hashes_of(&["refs/heads"])
    }

    /// Everything that any branch, tag or remote branch points to.
    pub fn all_tips(&self) -> io::Result<Vec<String>> {
        self.hashes_of(&[])
    }

    fn hashes_of(&self, refs: &[&str]) -> io::Result<Vec<String>> {
        let list = [&["for-each-ref", "--format=%(objectname)"], refs].concat();
        let mut hashes = succeeded(self.run(&list, "")?)?;
        // This fails if there is no commit yet.
        let head = self.run(&["rev-parse", "--verify", "--quiet", "HEAD"], "")?;
        if head.status.success() {
            hashes.extend(head.stdout);
        }
        let hashes = String::from_utf8_lossy(&hashes);
        let unique: BTreeSet<_> = hashes.lines().map(str::to_owned).collect();
        Ok(unique.into_iter().collect())
    }

    /// Keeps Git LFS from downloading files, which it otherwise does by itself whenever
    /// git writes them to the folder.
    pub fn turn_off_lfs_downloads(&self) -> io::Result<()> {
        // The repo's own .lfsconfig can't change this.
        self.set("lfs.fetchexclude", OsStr::new("*"))
    }

    pub fn are_lfs_downloads_off(&self) -> io::Result<bool> {
        let excluded = self.run(&["config", "--get", "lfs.fetchexclude"], "")?;
        Ok(excluded.stdout.trim_ascii_end() == b"*")
    }

    /// Whether `git clone --recurse-submodules` has just created this repo. Git then goes
    /// on to fetch the submodules by itself.
    pub fn will_fetch_submodules(&self) -> io::Result<bool> {
        let get = ["config", "--local", "--get-all", "submodule.active"];
        Ok(self.run(&get, "")?.status.success())
    }

    /// Reads the file with this name in each of the commits that has one. Files with the
    /// same contents are returned once.
    fn read(&self, commits: &[&str], name: &str) -> io::Result<Vec<Vec<u8>>> {
        self.read_all(commits.iter().map(|commit| format!("{commit}:{name}")))
    }

    fn read_all(&self, names: impl Iterator<Item = String>) -> io::Result<Vec<Vec<u8>>> {
        let names: String = names.map(|name| name + "\n").collect();
        // LFS follows a link to another file in the repo.
        let mut git = command(self.dir(), &["cat-file", "--batch", "--follow-symlinks"]);
        // In a partial clone, some can be missing.
        git.env("GIT_NO_LAZY_FETCH", "1");
        let output = succeeded(output_of(git, names.as_bytes())?)?;
        parse_files(&output).ok_or_else(|| io::Error::other("can't understand git cat-file"))
    }

    /// Reads settings in git's format, as names and values.
    fn parse_settings(&self, contents: &[u8]) -> io::Result<Vec<(String, String)>> {
        let list = ["config", "--null", "--file", "-", "--list"];
        // Git fails at the first mistake, but what comes before that still counts.
        let output = output_of(command(self.dir(), &list), contents)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .split_terminator('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect())
    }
}

/// Takes what `git cat-file --batch --follow-symlinks` printed. Returns the contents of
/// each file once.
fn parse_files(mut output: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut files = BTreeMap::new();
    while !output.is_empty() {
        let end = output.iter().position(|&byte| byte == b'\n')?;
        let header = String::from_utf8_lossy(&output[..end]);
        output = &output[end + 1..];
        // Such as `<name> missing`, which no contents follow.
        let Some(size) = header.rsplit(' ').next()?.parse::<usize>().ok() else {
            continue;
        };
        let contents = output.get(..size)?;
        output = output.get(size + 1..)?;
        // This can also be `symlink <size>`, for a link to somewhere outside the repo.
        if let [hash, "blob", _] = header.split(' ').collect::<Vec<_>>()[..] {
            files.insert(hash.to_owned(), contents.to_owned());
        }
    }
    Some(files.into_values().collect())
}

/// Whether LFS can use this URL. GitTorrent doesn't share LFS files.
fn is_server(url: &str) -> bool {
    !url.is_empty() && !url.starts_with(URL_SCHEME)
}

/// Whether a `.gitattributes` file has a line such as `*.png filter=lfs -text`.
fn tracks_lfs_files(attributes: &[u8]) -> bool {
    String::from_utf8_lossy(attributes)
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .any(|line| line.split_whitespace().any(|word| word == "filter=lfs"))
}

/// Whether git can run Git LFS here.
pub fn is_lfs_installed() -> bool {
    let output = Command::new("git").args(["lfs", "version"]).output();
    output.is_ok_and(|output| output.status.success())
}

/// Whether Git LFS leaves a push alone, given the value of `GIT_LFS_SKIP_PUSH`. It
/// ignores every other value.
pub fn skips_push(value: Option<&OsStr>) -> bool {
    let value = value.unwrap_or_default().to_ascii_lowercase();
    ["1", "true", "t", "yes", "on"]
        .iter()
        .any(|yes| value == *yes)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::repo::tests::{commit, empty_repo, git};

    /// Commits these files, and returns the hash of the commit.
    fn commit_files(dir: &Path, files: &[(&str, &str)]) -> String {
        for (name, contents) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        git(dir, &["add", "--all"]);
        git(dir, &["commit", "--message=files"]);
        git(dir, &["rev-parse", "HEAD"])
    }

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

    fn repo_with(files: &[(&str, &str)]) -> (TempDir, Repo, String) {
        let dir = empty_repo();
        let hash = commit_files(dir.path(), files);
        let repo = Repo::open(dir.path()).unwrap();
        (dir, repo, hash)
    }

    #[test]
    fn finds_the_urls_of_submodules_and_lfs() {
        let submodules = "[submodule \"a.b\"]\n\tpath = libs/a b\n\turl = https://a.example/x\n\
            [submodule \"c\"]\n\tURL = ../c\n\
            [submodule \"no url\"]\n\tpath = d\n[core]\n\turl = no\n";
        let lfs = "[lfs]\n\turl = https://lfs.example\n\tpushurl = ssh://push.example\n\
            \tfetchexclude = no\n[remote \"origin\"]\n\tlfsurl = https://origin.example\n\
            [other]\n\turl = no\n";
        let (_dir, repo, hash) = repo_with(&[
            (".gitmodules", submodules),
            (".lfsconfig", lfs),
            // Git only uses those in the top folder.
            ("folder/.gitmodules", "[submodule \"x\"]\n\turl = no\n"),
        ]);
        let expected = links(
            &[("https://a.example/x", "libs/a b"), ("../c", "c")],
            &[
                "https://lfs.example",
                "https://origin.example",
                "ssh://push.example",
            ],
        );
        assert_eq!(repo.links(&[&hash]).unwrap(), expected);
    }

    #[test]
    fn finds_links_in_every_commit_and_tag_and_skips_what_is_missing() {
        let module = |url: &str| format!("[submodule \"m\"]\n\tpath = m\n\turl = {url}\n");
        let (dir, repo, first) = repo_with(&[(".gitmodules", &module("one"))]);
        git(dir.path(), &["tag", "--annotate", "v1", "--message=v1"]);
        let tag = git(dir.path(), &["rev-parse", "v1"]);
        let second = commit_files(dir.path(), &[(".gitmodules", &module("two"))]);
        fs::remove_file(dir.path().join(".gitmodules")).unwrap();
        let third = commit_files(dir.path(), &[]);

        let find = |commits: &[&str]| repo.links(commits).unwrap();
        assert_ne!(tag, first);
        assert_eq!(find(&[&tag]), links(&[("one", "m")], &[]));
        let both = links(&[("one", "m"), ("two", "m")], &[]);
        assert_eq!(find(&[&first, &second, &tag, &third]), both);
        assert_eq!(find(&[&third, &"1".repeat(40)]), Links::default());
        assert_eq!(find(&[]), Links::default());
    }

    #[test]
    fn follows_links_to_files_in_the_repo() {
        let (dir, repo, _) = repo_with(&[("real", "[lfs]\n\turl = a\n")]);
        symlink("real", dir.path().join(".lfsconfig")).unwrap();
        let inside = commit_files(dir.path(), &[]);
        assert_eq!(repo.links(&[&inside]).unwrap(), links(&[], &["a"]));

        // This isn't in the repo, and what follows it is still found.
        fs::remove_file(dir.path().join(".lfsconfig")).unwrap();
        symlink("/etc/passwd", dir.path().join(".lfsconfig")).unwrap();
        let outside = commit_files(dir.path(), &[]);
        assert_eq!(repo.links(&[&outside]).unwrap(), Links::default());
        let both = repo.links(&[&outside, &inside]).unwrap();
        assert_eq!(both, links(&[], &["a"]));
    }

    #[test]
    fn a_mistake_in_a_file_doesnt_hide_the_urls_before_it() {
        let (_dir, repo, hash) = repo_with(&[(".lfsconfig", "[lfs]\n\turl = a\n[broken\n")]);
        assert_eq!(repo.links(&[&hash]).unwrap(), links(&[], &["a"]));
    }

    #[test]
    fn handles_more_than_fits_into_a_pipe() {
        let long = format!("[lfs]\n\turl = {}\n", "a".repeat(200_000));
        let (dir, repo, first) = repo_with(&[(".lfsconfig", &long)]);
        let second = commit_files(dir.path(), &[(".lfsconfig", &long.replace('a', "b"))]);
        // Git answers each line before it reads the rest.
        let mut commits = vec![first.as_str(); 5000];
        commits.push(&second);
        assert_eq!(repo.links(&commits).unwrap().lfs.len(), 2);
    }

    #[test]
    fn only_new_urls_are_left() {
        let old = links(&[("a", "x"), ("b", "y")], &["l"]);
        let new = links(&[("a", "moved"), ("b", "y"), ("c", "y")], &["l", "m"]);
        assert_eq!(new.since(&old), links(&[("c", "y")], &["m"]));
        assert_eq!(old.since(&Links::default()).submodules.len(), 2);
    }

    #[test]
    fn understands_only_complete_output() {
        let output =
            b"x:.lfsconfig missing\n1 blob 3\na\nb\nsymlink 2\n/x\n2 blob 0\n\n1 blob 3\na\nb\n";
        let files = parse_files(output).unwrap();
        assert_eq!(files, [b"a\nb".to_vec(), Vec::new()]);
        assert_eq!(parse_files(b"").unwrap(), [b""; 0]);
        for broken in [&b"1 blob 3\nab"[..], b"1 blob 3", b"1 blob 3\nabc"] {
            assert_eq!(parse_files(broken), None);
        }
    }

    #[test]
    fn knows_which_repos_use_lfs() {
        for (attributes, expected) in [
            ("*.bin filter=lfs diff=lfs merge=lfs -text\n", true),
            ("# comment\n[attr]big filter=lfs\n", true),
            ("# *.bin filter=lfs\n", false),
            ("*.bin filter=other diff=lfs\n*.x -filter\n", false),
        ] {
            assert_eq!(tracks_lfs_files(attributes.as_bytes()), expected);
        }

        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            git(dir.path(), &["init", &format!("--object-format={format}")]);
            let repo = Repo::open(dir.path()).unwrap();
            assert!(!repo.uses_lfs(&[]).unwrap());
            let plain = commit_files(dir.path(), &[(".gitattributes", "* text\n")]);
            assert!(!repo.uses_lfs(&[&plain]).unwrap());
            // The other file comes first and has the same contents.
            let line = "*.bin filter=lfs\n";
            let files = [("a/b/+same", line), ("a/b/.gitattributes", line)];
            let uses = commit_files(dir.path(), &files);
            assert!(repo.uses_lfs(&[&plain, &uses]).unwrap());
            assert!(!repo.uses_lfs(&[&plain, &"1".repeat(uses.len())]).unwrap());
            // This has to work in a subfolder too.
            let subfolder = Repo::open(&dir.path().join("a")).unwrap();
            assert!(subfolder.uses_lfs(&[&uses]).unwrap());
        }
    }

    #[test]
    fn knows_whether_lfs_has_a_server() {
        let attributes = (".gitattributes", "*.bin filter=lfs\n");
        let (dir, repo, without) = repo_with(&[attributes]);
        let lacks = |commits: &[&str]| repo.has_lfs_without_server(commits).unwrap();
        assert!(lacks(&[&without]));
        assert!(!lacks(&[]));

        let commit = |settings: &str| commit_files(dir.path(), &[(".lfsconfig", settings)]);
        let with = commit("[lfs]\n\turl = https://lfs.example\n");
        assert!(!lacks(&[&with]));
        assert!(lacks(&[&with, &without]));
        for settings in [
            // LFS downloads nothing from the first of these.
            "[lfs]\n\tpushurl = https://lfs.example\n",
            "[lfs]\n\turl = gittorrent://ab\n",
            "[lfs]\n\turl = https://lfs.example\n\turl =\n",
        ] {
            assert!(lacks(&[&commit(settings)]), "{settings}");
        }

        // Without LFS files, nothing needs a server.
        fs::remove_file(dir.path().join(".gitattributes")).unwrap();
        assert!(!lacks(&[&commit("")]));

        git(dir.path(), &["config", "lfs.url", "gittorrent://ab"]);
        assert!(lacks(&[&without]));
        git(dir.path(), &["config", "lfs.url", "https://own.example"]);
        assert!(!lacks(&[&without]));
    }

    #[test]
    fn knows_whether_lfs_downloads_are_off() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert!(!repo.are_lfs_downloads_off().unwrap());
        git(dir.path(), &["config", "lfs.fetchexclude", "*.bin"]);
        assert!(!repo.are_lfs_downloads_off().unwrap());
        repo.turn_off_lfs_downloads().unwrap();
        assert!(repo.are_lfs_downloads_off().unwrap());
    }

    #[test]
    fn finds_an_lfs_hook_in_every_folder_that_can_have_one() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert!(!repo.has_lfs_hook().unwrap());
        let hook = dir.path().join(".git/hooks/pre-push");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(!repo.has_lfs_hook().unwrap());
        fs::write(&hook, "#!/bin/sh\ngit lfs pre-push \"$@\"\n").unwrap();
        assert!(repo.has_lfs_hook().unwrap());

        // The user's folder is set before that of GitTorrent.
        fs::rename(hook.parent().unwrap(), dir.path().join("mine")).unwrap();
        assert!(!repo.has_lfs_hook().unwrap());
        let mine = dir.path().join("mine");
        for folder in [mine.to_str().unwrap(), "/nonexistent"] {
            git(dir.path(), &["config", "--add", "core.hooksPath", folder]);
        }
        assert!(repo.has_lfs_hook().unwrap());
    }

    #[test]
    fn lists_the_commits_that_a_push_can_contain() {
        let dir = empty_repo();
        let repo = Repo::open(dir.path()).unwrap();
        assert_eq!(repo.local_commits().unwrap(), [""; 0]);
        assert_eq!(repo.all_tips().unwrap(), [""; 0]);

        commit(dir.path(), "one");
        let one = git(dir.path(), &["rev-parse", "HEAD"]);
        git(dir.path(), &["update-ref", "refs/remotes/x/main", "main"]);
        git(dir.path(), &["switch", "--detach"]);
        commit(dir.path(), "two");
        let two = git(dir.path(), &["rev-parse", "HEAD"]);
        let mut both = [one, two];
        both.sort();
        assert_eq!(repo.local_commits().unwrap(), both);
        git(dir.path(), &["branch", "--delete", "--force", "main"]);
        assert_eq!(repo.local_commits().unwrap().len(), 1);
        assert_eq!(repo.all_tips().unwrap(), both);
    }

    #[test]
    fn lfs_leaves_a_push_alone_only_for_these_values() {
        for value in ["1", "true", "TRUE", "t", "yes", "On"] {
            assert!(skips_push(Some(OsStr::new(value))), "{value}");
        }
        for value in ["", "0", "false", "no", "2", "y", " 1"] {
            assert!(!skips_push(Some(OsStr::new(value))), "{value}");
        }
        assert!(!skips_push(None));
    }

    #[test]
    fn a_partial_clone_isnt_completed() {
        let module = "[submodule \"m\"]\n\turl = one\n";
        let (source, _, old) = repo_with(&[(".gitmodules", module)]);
        let new = commit_files(source.path(), &[(".gitmodules", "")]);
        git(source.path(), &["config", "uploadpack.allowFilter", "true"]);
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file://{}", source.path().display());
        git(dir.path(), &["clone", "--filter=blob:none", &url, "."]);
        let repo = Repo::open(dir.path()).unwrap();
        let objects = || git(dir.path(), &["count-objects", "--verbose"]);
        let before = objects();
        assert_eq!(repo.links(&[&old, &new]).unwrap(), Links::default());
        assert_eq!(objects(), before);
    }
}
