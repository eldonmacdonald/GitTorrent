//! Moves the contents of repos out of git and into it, as packs. A pack is the
//! kind of file in which git itself stores and sends many objects.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};

use crate::repo::{Repo, Snapshot, command, output_of, succeeded};

impl Repo {
    /// Writes a pack with the whole history of what is in the snapshot, and with
    /// nothing else. Fails if git would refuse to import it.
    pub fn write_pack(&self, snapshot: &Snapshot, pack: &File) -> io::Result<()> {
        let objects = self.ask(&["--path-format=absolute", "--git-path", "objects"])?;
        let format = self.ask(&["--show-object-format"])?;
        let format = format!("--object-format={}", String::from_utf8_lossy(&format));

        // Git's settings, such as how much to compress, change what a pack looks
        // like. An empty repo that only borrows this one's objects has none of
        // the user's settings, which could help to recognize them.
        let temp = tempfile::tempdir()?;
        let git = |args: &[&str]| {
            let mut git = command(temp.path(), args);
            git.env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            for (name, _) in std::env::vars_os() {
                let ours = git.get_envs().any(|(ours, _)| ours == name);
                if name.as_bytes().starts_with(b"GIT_") && !ours {
                    git.env_remove(name);
                }
            }
            git
        };
        let init = ["init", "--quiet", "--bare", "--template=", &format];
        succeeded(output_of(git(&init), "")?)?;
        let alternates = temp.path().join("objects/info/alternates");
        fs::write(&alternates, [&objects[..], b"\n"].concat())?;

        let hashes: String = snapshot.refs.values().map(|h| format!("{h}\n")).collect();
        let mut pack_objects = git(&[
            "pack-objects",
            "--quiet",
            "--revs",
            "--stdout",
            // Compress everything again, because how it is compressed now can
            // also depend on the user's settings.
            "--no-reuse-object",
            "--no-use-bitmap-index",
            // Otherwise the number of processor cores would make a difference.
            "--threads=1",
        ]);
        pack_objects.stdout(pack.try_clone()?);
        succeeded(output_of(pack_objects, &hashes)?)?;

        // What `Import` does, apart from saving another copy.
        fs::remove_file(alternates)?;
        let index = temp.path().join("check.idx");
        let mut check = git(&["index-pack", "--strict", "-o"]);
        check
            .args([index.as_os_str(), OsStr::new("/dev/stdin")])
            .stdin(pack.try_clone()?);
        succeeded(check.output()?).map_err(|error| {
            io::Error::other(format!(
                "git would refuse to clone this repo, because something in its history is damaged or breaks git's rules. To look for the problem, run: git fsck --strict. {error}"
            ))
        })?;
        Ok(())
    }

    /// Asks `git rev-parse` for something that it prints on one line.
    fn ask(&self, args: &[&str]) -> io::Result<Vec<u8>> {
        let args = [&["rev-parse"], args].concat();
        let mut answer = succeeded(self.run(&args, "")?)?;
        answer.pop_if(|last| *last == b'\n');
        Ok(answer)
    }

    /// Starts to add a pack to this repo. Git prints any problem to stderr, and
    /// its progress too if `show_progress` is set.
    pub fn import(&self, show_progress: bool) -> io::Result<Import> {
        Import::start(self.dir(), show_progress)
    }
}

/// A pack that is being added to a repo. Dropping it before the end cancels it.
pub struct Import {
    git: Child,
    /// `None` once everything was written.
    input: Option<ChildStdin>,
}

impl Import {
    fn start(dir: &Path, show_progress: bool) -> io::Result<Self> {
        let args = ["index-pack", "--stdin", "--strict", "--fix-thin"];
        let mut git: Command = command(dir, &args);
        if show_progress {
            git.arg("-v");
        }
        let mut git = git
            .stdin(Stdio::piped())
            // It prints the pack's name, which nobody needs.
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("can't run git: {e}")))?;
        let input = git.stdin.take();
        Ok(Self { git, input })
    }

    /// Adds the next part of the pack.
    pub fn write(&mut self, part: &[u8]) -> io::Result<()> {
        let input = self.input.as_mut().expect("it isn't finished yet");
        // This fails if git stops early, and then it has said why.
        input.write_all(part).map_err(|_| refused())
    }

    /// Waits until git has checked and saved everything.
    pub fn finish(mut self) -> io::Result<()> {
        drop(self.input.take());
        if self.git.wait()?.success() {
            Ok(())
        } else {
            Err(refused())
        }
    }
}

impl Drop for Import {
    fn drop(&mut self) {
        // Before its input ends, or git would complain that the rest is missing.
        // This does nothing if git has already finished.
        let _ = self.git.kill();
        let _ = self.git.wait();
    }
}

fn refused() -> io::Error {
    io::Error::other("git refused what was downloaded, for the reason above")
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};

    use tempfile::TempDir;

    use super::*;
    use crate::repo::tests::{commit, empty_repo, git, repo_with_history};

    fn pack(dir: &Path, all: bool) -> io::Result<(Snapshot, Vec<u8>)> {
        let repo = Repo::open(dir)?;
        let snapshot = repo.snapshot(all)?;
        let mut file = tempfile::tempfile()?;
        repo.write_pack(&snapshot, &file)?;
        file.rewind()?;
        let mut pack = Vec::new();
        file.read_to_end(&mut pack)?;
        Ok((snapshot, pack))
    }

    /// Imports a pack in small parts.
    fn import(dir: &Path, pack: &[u8]) -> io::Result<()> {
        let mut import = Repo::open(dir)?.import(false)?;
        for part in pack.chunks(100) {
            import.write(part)?;
        }
        import.finish()
    }

    /// Every object in the repo, whether or not something refers to it.
    fn objects(dir: &Path) -> Vec<String> {
        let list = ["cat-file", "--batch-all-objects", "--batch-check"];
        git(dir, &list).lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_pack_has_everything_in_the_snapshot_and_nothing_else() {
        let source = repo_with_history();
        // Someone could have forgotten about these.
        std::fs::write(source.path().join("secret"), "secret").unwrap();
        git(source.path(), &["add", "secret"]);
        git(source.path(), &["stash"]);

        for (all, history) in [
            (false, "main old new"),
            (true, "main side old new side-tag"),
        ] {
            let (snapshot, pack) = pack(source.path(), all).unwrap();
            let copy = empty_repo();
            import(copy.path(), &pack).unwrap();
            for (name, hash) in &snapshot.refs {
                git(copy.path(), &["update-ref", name, hash]);
            }
            git(copy.path(), &["fsck", "--strict", "--no-dangling"]);

            let mut list = vec!["rev-list", "--objects", "--no-object-names"];
            list.extend(history.split(' '));
            let listed = git(source.path(), &list);
            assert_eq!(objects(copy.path()).len(), listed.lines().count());
        }
    }

    #[test]
    fn a_tag_can_be_on_something_other_than_a_commit() {
        let source = repo_with_history();
        git(source.path(), &["tag", "files", "main^{tree}"]);
        let (snapshot, pack) = pack(source.path(), true).unwrap();
        let copy = empty_repo();
        import(copy.path(), &pack).unwrap();
        let tree = &snapshot.refs["refs/tags/files"];
        assert_eq!(git(copy.path(), &["cat-file", "-t", tree]), "tree");
    }

    /// Two versions of a file that git stores as a difference.
    fn repo_with_similar_files() -> TempDir {
        let dir = empty_repo();
        let lines: String = (0..5000).map(|i| format!("{}\n", i * i)).collect();
        commit(dir.path(), &lines);
        commit(dir.path(), &format!("{lines}one more"));
        dir
    }

    #[test]
    fn a_pack_doesnt_depend_on_the_users_settings() {
        let dir = repo_with_similar_files();
        let (_, before) = pack(dir.path(), false).unwrap();
        for (setting, value) in [
            ("core.compression", "0"),
            ("pack.compression", "0"),
            ("pack.window", "0"),
            ("pack.threads", "3"),
            ("core.bigFileThreshold", "1"),
            ("repack.writeBitmaps", "true"),
        ] {
            git(dir.path(), &["config", setting, value]);
        }
        // This also stores the existing objects in the way that these say.
        git(dir.path(), &["repack", "-a", "-d", "-F"]);
        let (_, after) = pack(dir.path(), false).unwrap();
        assert!(before == after);
    }

    #[test]
    fn a_repo_can_borrow_objects_from_another_one() {
        let source = repo_with_history();
        let dir = tempfile::tempdir().unwrap();
        let path = source.path().to_str().unwrap();
        git(dir.path(), &["clone", "--shared", path, "."]);
        commit(dir.path(), "four");
        let (snapshot, pack) = pack(dir.path(), false).unwrap();
        let copy = empty_repo();
        import(copy.path(), &pack).unwrap();
        let main = &snapshot.refs["refs/heads/main"];
        assert_eq!(git(copy.path(), &["rev-list", "--count", main]), "3");
    }

    #[test]
    fn refuses_history_that_git_wouldnt_import() {
        let dir = repo_with_history();
        // Git once wrote such modes, and still reads them.
        let hash = git(dir.path(), &["rev-parse", "main:file"]);
        let hash = (0..20).map(|i| u8::from_str_radix(&hash[2 * i..][..2], 16).unwrap());
        let tree: Vec<u8> = b"0100644 file\0".iter().copied().chain(hash).collect();
        std::fs::write(dir.path().join("tree"), tree).unwrap();
        let write = ["hash-object", "-t", "tree", "-w", "--literally", "tree"];
        let tree = git(dir.path(), &write);
        let bad = git(dir.path(), &["commit-tree", &tree, "-m", "bad"]);
        git(dir.path(), &["reset", "--hard", &bad]);

        let error = pack(dir.path(), false).unwrap_err().to_string();
        assert!(error.contains("git would refuse to clone"), "{error}");
        assert!(error.contains("zero-padded"), "{error}");
        // Following the advice shows the problem.
        let fsck = command(dir.path(), &["fsck", "--strict"]).output().unwrap();
        let output = [fsck.stdout, fsck.stderr].concat();
        assert!(String::from_utf8_lossy(&output).contains("zero-padded"));
    }

    #[test]
    fn refuses_a_pack_that_isnt_complete_or_valid() {
        let source = repo_with_history();
        let (_, good) = pack(source.path(), false).unwrap();
        let mut changed = good.clone();
        *changed.last_mut().unwrap() ^= 1;
        for bad in [&[][..], b"not a pack", &good[..good.len() - 1], &changed] {
            let copy = empty_repo();
            let error = import(copy.path(), bad).unwrap_err().to_string();
            assert!(error.contains("git refused"), "{error}");
            assert_eq!(objects(copy.path()), [""; 0]);
        }
    }

    #[test]
    fn dropping_an_import_adds_nothing() {
        let source = repo_with_history();
        let (_, pack) = pack(source.path(), false).unwrap();
        let copy = empty_repo();
        let mut import = Repo::open(copy.path()).unwrap().import(false).unwrap();
        import.write(&pack).unwrap();
        drop(import);
        assert_eq!(objects(copy.path()), [""; 0]);
    }
}
