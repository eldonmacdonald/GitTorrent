//! Moves the contents of repos out of git and into it, as packs. A pack is the
//! kind of file in which git itself stores and sends many objects.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use tempfile::TempDir;

use crate::repo::{Repo, Snapshot, command, output_of, succeeded};
use crate::sanitize::links;

impl Repo {
    /// Writes a pack with the whole history of what is in the snapshot, and with
    /// nothing else. Fails if git would refuse to import it.
    pub fn write_pack(&self, snapshot: &Snapshot, pack: &File) -> io::Result<()> {
        let wanted: Vec<_> = snapshot.refs.values().map(String::as_str).collect();
        self.write_objects(&wanted, &[], pack)
    }

    /// Writes a pack with what is in the history of the objects `wanted`, but not
    /// in that of the objects `published`. Whoever imports it needs to have those
    /// already. Returns false if there is nothing new. Fails if git would refuse
    /// to import it.
    pub fn write_new_pack(
        &self,
        wanted: &[&str],
        published: &[&str],
        pack: &File,
    ) -> io::Result<bool> {
        self.write_objects(wanted, published, pack)?;
        // After "PACK" and a version comes the number of objects.
        let mut count = [0; 4];
        pack.read_exact_at(&mut count, 8)?;
        Ok(count != [0; 4])
    }

    fn write_objects(&self, wanted: &[&str], published: &[&str], pack: &File) -> io::Result<()> {
        let borrowed = self.borrow_objects()?;
        let git = |args: &[&str]| borrowed.git(args);
        // This repo may not have all that others published. Git can't leave out the
        // history of something that it doesn't know.
        let known = borrowed.kinds(published)?;

        let mut hashes: String = wanted.iter().map(|hash| format!("{hash}\n")).collect();
        hashes.extend(known.iter().map(|(hash, _)| format!("^{hash}\n")));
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
            // Store a changed file as the difference to its published version.
            "--thin",
        ]);
        pack_objects.stdout(pack.try_clone()?);
        succeeded(output_of(pack_objects, hashes.as_bytes())?).map_err(|error| {
            io::Error::other(format!(
                "can't collect what to publish. Part of this repo's history may be missing or damaged, such as in a shallow clone. {error}"
            ))
        })?;

        // What `Import` does.
        let mut check;
        if published.is_empty() {
            // Nobody has any of this repo's objects yet, so the pack must have
            // everything. This doesn't save another copy.
            fs::remove_file(borrowed.alternates())?;
            let index = borrowed.dir.path().join("check.idx");
            check = git(&["index-pack", "--strict", "-o"]);
            check.args([index.as_os_str(), OsStr::new("/dev/stdin")]);
        } else {
            check = git(&["index-pack", "--strict", "--fix-thin", "--stdin"]);
        }
        (&*pack).rewind()?;
        check.stdin(pack.try_clone()?);
        succeeded(check.output()?).map_err(|error| {
            io::Error::other(format!(
                "git would refuse to clone this repo, because something in its history is damaged or breaks git's rules. To look for the problem, run: git fsck --strict. {error}"
            ))
        })?;
        Ok(())
    }

    /// Returns the commits and tags that are in the history of the objects `wanted`, but
    /// not in that of the objects `published`. Parents come before their children, and
    /// commits before tags. A pack made by
    /// `write_new_pack` has no others, whatever the user's settings hide from `git log`.
    pub fn new_commits_and_tags(
        &self,
        wanted: &[&str],
        published: &[&str],
    ) -> io::Result<Vec<Object>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let borrowed = self.borrow_objects()?;
        let mut hashes: String = wanted.iter().map(|hash| format!("{hash}\n")).collect();
        let known = borrowed.kinds(published)?;
        hashes.extend(known.iter().map(|(hash, _)| format!("^{hash}\n")));
        let list = borrowed.git(&[
            "rev-list",
            "--reverse",
            // Otherwise a wrong date could put a commit before its parents.
            "--topo-order",
            "--objects",
            "--no-object-names",
            // Leave out files and folders, but not tags.
            "--filter=tree:0",
            "--stdin",
        ]);
        let list = succeeded(output_of(list, hashes.as_bytes())?)?;
        let list = String::from_utf8_lossy(&list);
        // A tag can also be at a file or folder.
        let mut new = borrowed.kinds(&list.lines().collect::<Vec<_>>())?;
        new.retain(|(_, kind)| kind == "commit" || kind == "tag");

        let hashes: String = new.iter().map(|(hash, _)| format!("{hash}\n")).collect();
        let read = borrowed.git(&["cat-file", "--batch=%(objectsize)"]);
        let contents = succeeded(output_of(read, hashes.as_bytes())?)?;
        let mut rest = &contents[..];
        let mut objects = Vec::new();
        for (hash, kind) in new {
            let content = split_object(&mut rest)
                .ok_or_else(|| io::Error::other("git printed an object in an unknown format"))?;
            objects.push(Object {
                hash,
                is_tag: kind == "tag",
                content: content.to_owned(),
            });
        }
        Ok(objects)
    }

    /// Creates an empty repo that only borrows this one's objects. Git's settings, such
    /// as how much to compress, change what a pack looks like. This one has none of the
    /// user's settings, which could help to recognize them. It also sees the real
    /// history, whatever the user's repo shows instead.
    pub(crate) fn borrow_objects(&self) -> io::Result<Borrowed> {
        let objects = self.ask(&["--path-format=absolute", "--git-path", "objects"])?;
        let format = self.ask(&["--show-object-format"])?;
        let format = format!("--object-format={}", String::from_utf8_lossy(&format));
        let borrowed = Borrowed {
            dir: tempfile::tempdir()?,
        };
        let init = ["init", "--quiet", "--bare", "--template=", &format];
        succeeded(output_of(borrowed.git(&init), b"")?)?;
        fs::write(borrowed.alternates(), [&objects[..], b"\n"].concat())?;
        Ok(borrowed)
    }

    /// Whether this repo has everything in the history of these objects. Like git,
    /// this relies on what the repo's own branches and tags have.
    pub fn has_history(&self, hashes: &[&str]) -> io::Result<bool> {
        let list: String = hashes.iter().map(|hash| format!("{hash}\n")).collect();
        let args = "rev-list --objects --quiet --stdin --not --all";
        let args: Vec<_> = args.split(' ').collect();
        // Any other problem is one that git will report itself.
        Ok(self.run(&args, &list)?.status.success())
    }

    /// Asks `git rev-parse` for something that it prints on one line.
    pub(crate) fn ask(&self, args: &[&str]) -> io::Result<Vec<u8>> {
        let args = [&["rev-parse"], args].concat();
        let mut answer = succeeded(self.run(&args, "")?)?;
        answer.pop_if(|last| *last == b'\n');
        Ok(answer)
    }

    /// Starts to add a pack to this repo. Git prints what `show` says to stderr.
    pub fn import(&self, show: Show) -> io::Result<Import> {
        let folder = self.ask(&["--path-format=absolute", "--git-path", "objects/pack"])?;
        let folder = PathBuf::from(OsStr::from_bytes(&folder));
        Import::start(self.dir(), folder, show)
    }
}

/// A commit or an annotated tag.
#[derive(Debug, PartialEq, Eq)]
pub struct Object {
    pub hash: String,
    pub is_tag: bool,
    /// What `git cat-file commit` or `git cat-file tag` prints.
    pub content: Vec<u8>,
}

impl Object {
    /// The hashes of a commit's parents, or of what a tag is on.
    pub fn links(&self) -> impl Iterator<Item = &str> {
        links(&self.content)
    }
}

/// Takes the first object from what `git cat-file --batch=%(objectsize)` printed.
fn split_object<'a>(printed: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = printed.iter().position(|&byte| byte == b'\n')?;
    let size: usize = std::str::from_utf8(&printed[..end]).ok()?.parse().ok()?;
    let (content, rest) = printed[end + 1..].split_at_checked(size)?;
    *printed = rest.strip_prefix(b"\n")?;
    Some(content)
}

/// A temporary repo with the objects of another one.
pub(crate) struct Borrowed {
    dir: TempDir,
}

impl Borrowed {
    /// Prepares to run git there, without the user's settings.
    pub(crate) fn git(&self, args: &[&str]) -> Command {
        let mut git = command(self.dir.path(), args);
        git.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for (name, _) in std::env::vars_os() {
            let ours = git.get_envs().any(|(ours, _)| ours == name);
            if name.as_bytes().starts_with(b"GIT_") && !ours {
                git.env_remove(name);
            }
        }
        git
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The file that says whose objects it borrows.
    fn alternates(&self) -> PathBuf {
        self.dir.path().join("objects/info/alternates")
    }

    /// Returns those of these hashes that it has, each with the kind of object.
    fn kinds(&self, hashes: &[&str]) -> io::Result<Vec<(String, String)>> {
        let list: String = hashes.iter().map(|hash| format!("{hash}\n")).collect();
        let check = self.git(&["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
        let found = succeeded(output_of(check, list.as_bytes())?)?;
        let found = String::from_utf8_lossy(&found);
        let found = found.lines().filter_map(|line| line.split_once(' '));
        let found = found.filter(|(_, kind)| *kind != "missing");
        Ok(found
            .map(|(hash, kind)| (hash.to_owned(), kind.to_owned()))
            .collect())
    }
}

impl Repo {
    /// Adds a hard link to the pack in the file `stored`, and returns where it is. If
    /// this repo already has a file with that pack, it returns that one instead. Fails
    /// and adds nothing if the pack builds on objects that aren't in it, or if the
    /// file is on another drive.
    pub fn link_pack(&self, stored: &Path) -> io::Result<PathBuf> {
        let objects = self.ask(&["--path-format=absolute", "--git-path", "objects"])?;
        let objects = Path::new(OsStr::from_bytes(&objects));
        // Git ignores such a folder, and deletes it later if a crash leaves it behind.
        let temp = tempfile::Builder::new()
            .prefix("tmp_objdir-gittorrent-")
            .tempdir_in(objects)?;
        let file = |ending: &str| temp.path().join("new").with_extension(ending);
        fs::hard_link(stored, file("pack"))?;
        let mut index = command(self.dir(), &["index-pack", "-o"]);
        index.args([file("idx"), file("pack")]);
        let hash = succeeded(output_of(index, b"")?)?;
        let hash = String::from_utf8_lossy(&hash);
        let pack = objects.join(format!("pack/pack-{}.pack", hash.trim_end()));
        if pack.try_exists()? {
            return Ok(pack);
        }
        // Git has given the index the permissions that all of its files need.
        fs::set_permissions(file("pack"), fs::metadata(file("idx"))?.permissions())?;
        // Git looks for the index, so that comes last.
        for ending in ["pack", "rev", "idx"] {
            // Only newer versions of git write a reverse index.
            if ending != "rev" || file(ending).try_exists()? {
                fs::rename(file(ending), pack.with_extension(ending))?;
            }
        }
        Ok(pack)
    }
}

/// Runs `replace`, which replaces a repo's pack with a file that others use too and
/// returns whether it did. If so, git won't write what is in that pack to a new one,
/// which it otherwise does when it cleans up.
pub fn keep_pack(pack: &Path, replace: impl FnOnce() -> io::Result<bool>) -> io::Result<bool> {
    let note = pack.with_extension("keep");
    // The user can have such a file for their own reasons.
    let is_ours = match File::create_new(&note) {
        Ok(mut note) => {
            // Only its name matters to git.
            let _ = note.write_all(b"GitTorrent shares this pack with others\n");
            true
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    let replaced = replace();
    if is_ours && !matches!(replaced, Ok(true)) {
        fs::remove_file(note)?;
    }
    replaced
}

/// What git prints while it adds a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    Problems,
    /// Also how far it is after everything has arrived.
    Resolving,
    /// Also how much has arrived.
    Everything,
}

/// A pack that is being added to a repo. Dropping it before the end cancels it.
pub struct Import {
    git: Child,
    /// Where git saves packs.
    folder: PathBuf,
    /// `None` once everything was written.
    input: Option<ChildStdin>,
}

impl Import {
    fn start(dir: &Path, folder: PathBuf, show: Show) -> io::Result<Self> {
        let args = ["index-pack", "--stdin", "--strict", "--fix-thin"];
        let mut git: Command = command(dir, &args);
        match show {
            Show::Problems => {}
            // Git uses this itself, but doesn't document it.
            Show::Resolving => _ = git.arg("--show-resolving-progress"),
            Show::Everything => _ = git.arg("-v"),
        }
        let mut git = git
            .stdin(Stdio::piped())
            // It prints the pack's name.
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("can't run git: {e}")))?;
        let input = git.stdin.take();
        Ok(Self { git, folder, input })
    }

    /// Adds the next part of the pack.
    pub fn write(&mut self, part: &[u8]) -> io::Result<()> {
        let input = self.input.as_mut().expect("it isn't finished yet");
        // This fails if git stops early, and then it has said why.
        input.write_all(part).map_err(|_| refused())
    }

    /// Waits until git has checked and saved everything. Returns the file that has
    /// the pack now. If it built on objects that aren't in it, git has added those.
    pub fn finish(mut self) -> io::Result<PathBuf> {
        drop(self.input.take());
        let mut output = String::new();
        if let Some(mut stdout) = self.git.stdout.take() {
            stdout.read_to_string(&mut output)?;
        }
        if !self.git.wait()?.success() {
            return Err(refused());
        }
        // Such as "pack", a tab and the hash.
        let hash = output.trim_end().rsplit('\t').next().unwrap_or_default();
        Ok(self.folder.join(format!("pack-{hash}.pack")))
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
    use std::os::unix::fs::MetadataExt;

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
    fn import(dir: &Path, pack: &[u8]) -> io::Result<PathBuf> {
        let mut import = Repo::open(dir)?.import(Show::Problems)?;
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

    /// Like `pack`, but with only what is new since `published`.
    fn new_pack(dir: &Path, wanted: &[&str], published: &[&str]) -> io::Result<Option<Vec<u8>>> {
        let hashes = |names: &[&str]| -> Vec<String> {
            let hash = |name: &&str| match name.len() {
                40 => (*name).to_owned(),
                _ => git(dir, &["rev-parse", name]),
            };
            names.iter().map(hash).collect()
        };
        let (wanted, published) = (hashes(wanted), hashes(published));
        let wanted: Vec<_> = wanted.iter().map(String::as_str).collect();
        let published: Vec<_> = published.iter().map(String::as_str).collect();
        let mut file = tempfile::tempfile()?;
        if !Repo::open(dir)?.write_new_pack(&wanted, &published, &file)? {
            return Ok(None);
        }
        file.rewind()?;
        let mut pack = Vec::new();
        file.read_to_end(&mut pack)?;
        Ok(Some(pack))
    }

    #[test]
    fn a_new_pack_has_only_what_isnt_published() {
        let source = repo_with_history();
        let (_, first) = pack(source.path(), false).unwrap();
        let copy = empty_repo();
        import(copy.path(), &first).unwrap();
        let before = objects(copy.path()).len();

        let wanted = ["side", "side-tag", "main"];
        let second = new_pack(source.path(), &wanted, &["main", "new"]).unwrap();
        import(copy.path(), &second.unwrap()).unwrap();
        // A commit, its folder and its file.
        assert_eq!(objects(copy.path()).len(), before + 3);
        let side = git(source.path(), &["rev-parse", "side"]);
        git(copy.path(), &["update-ref", "refs/heads/side", &side]);
        git(copy.path(), &["fsck", "--strict", "--no-dangling"]);

        // What was published can be unknown here, and is left alone.
        let unknown = "1".repeat(40);
        let again = new_pack(source.path(), &["side"], &["main", &unknown]).unwrap();
        assert_eq!(again.unwrap()[8..12], 3u32.to_be_bytes());
    }

    #[test]
    fn a_repo_has_a_history_only_if_nothing_is_missing() {
        let source = repo_with_history();
        let hash = |name: &str| git(source.path(), &["rev-parse", name]);
        let (main, side, tag) = (hash("main"), hash("side"), hash("new"));
        let has = |dir: &Path, hashes: &[&str]| Repo::open(dir).unwrap().has_history(hashes);
        assert!(has(source.path(), &[&main, &side, &tag]).unwrap());
        assert!(!has(source.path(), &[&main, &"1".repeat(40)]).unwrap());

        // No branch or tag has to refer to it.
        let copy = empty_repo();
        assert!(!has(copy.path(), &[&main]).unwrap());
        let (_, pack) = pack(source.path(), false).unwrap();
        import(copy.path(), &pack).unwrap();
        assert!(has(copy.path(), &[&main, &tag]).unwrap());
        assert!(!has(copy.path(), &[&main, &side]).unwrap());

        // The newest commit is there, but not the file in the one before it.
        let file = hash("main~1:file");
        let objects = copy.path().join(".git/objects");
        let packs = copy.path().join("packs");
        fs::rename(objects.join("pack"), &packs).unwrap();
        for entry in fs::read_dir(packs).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "pack")
            {
                let mut unpack = command(copy.path(), &["unpack-objects", "-q"]);
                unpack.stdin(File::open(path).unwrap());
                assert!(unpack.status().unwrap().success());
            }
        }
        assert!(has(copy.path(), &[&main]).unwrap());
        fs::remove_file(objects.join(&file[..2]).join(&file[2..])).unwrap();
        assert!(!has(copy.path(), &[&main]).unwrap());
    }

    #[test]
    fn there_is_no_new_pack_without_anything_new() {
        let source = repo_with_history();
        for wanted in [&["old", "main"][..], &["main~1"], &[]] {
            let pack = new_pack(source.path(), wanted, &["main"]).unwrap();
            assert_eq!(pack, None, "{wanted:?}");
        }
    }

    #[test]
    fn a_small_change_to_a_large_file_makes_a_small_pack() {
        let source = repo_with_similar_files();
        // The message of the newest commit there is as long as the file.
        let short = ["commit", "--amend", "--message=short"];
        git(source.path(), &short);
        let new = new_pack(source.path(), &["main"], &["main~1"]).unwrap();
        let new = new.unwrap();
        assert!(new.len() < 1000, "{}", new.len());
        // It needs the earlier version.
        let first = new_pack(source.path(), &["main~1"], &[]).unwrap().unwrap();
        let copy = empty_repo();
        assert!(import(copy.path(), &new).is_err());
        import(copy.path(), &first).unwrap();
        import(copy.path(), &new).unwrap();
        let file = |dir: &Path| {
            let main = git(source.path(), &["rev-parse", "main:file"]);
            git(dir, &["cat-file", "blob", &main])
        };
        assert!(file(copy.path()) == file(source.path()));
    }

    #[test]
    fn a_new_pack_needs_the_history_since_what_is_published() {
        let source = repo_with_history();
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file://{}", source.path().display());
        git(dir.path(), &["clone", "--depth=1", &url, "."]);
        commit(dir.path(), "four");
        // The commit that the clone begins with is published, so nothing is missing.
        assert!(new_pack(dir.path(), &["main"], &["main~1"]).is_ok());
        let error = new_pack(dir.path(), &["main"], &["1".repeat(40).as_str()]);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("shallow clone"), "{error}");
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

        let first = pack(dir.path(), false).unwrap_err();
        let later = new_pack(dir.path(), &["main"], &["side"]).unwrap_err();
        for error in [first.to_string(), later.to_string()] {
            assert!(error.contains("git would refuse to clone"), "{error}");
            assert!(error.contains("zero-padded"), "{error}");
        }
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
    fn an_import_says_where_the_pack_is() {
        for format in ["sha1", "sha256"] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("source");
            let copy = temp.path().join("copy");
            for dir in [&source, &copy] {
                let init = ["init", "--object-format", format, dir.to_str().unwrap()];
                git(temp.path(), &init);
                commit(dir, "one");
            }
            commit(&source, "two");
            git(&copy, &["worktree", "add", "../tree"]);
            let (_, pack) = pack(&source, false).unwrap();
            let packs = copy.join(".git/objects/pack").canonicalize().unwrap();
            for dir in [copy, temp.path().join("tree")] {
                let path = import(&dir, &pack).unwrap();
                assert_eq!(path.parent().unwrap(), packs);
                assert!(fs::read(path).unwrap() == pack, "{format}");
            }
        }
    }

    #[test]
    fn a_complete_pack_can_be_linked_and_git_then_drops_its_own_objects() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            let init = ["init", "--object-format", format, source.to_str().unwrap()];
            git(dir.path(), &init);
            commit(&source, "one");
            git(&source, &["switch", "--create", "private"]);
            commit(&source, "secret");
            git(&source, &["switch", "main"]);
            let (_, pack) = pack(&source, false).unwrap();
            let stored = dir.path().join("stored");
            fs::write(&stored, &pack).unwrap();

            let before = objects(&source);
            let repo = Repo::open(&source).unwrap();
            let linked = repo.link_pack(&stored).unwrap();
            let inode = |path: &Path| fs::metadata(path).unwrap().ino();
            assert_eq!(inode(&linked), inode(&stored));
            assert_eq!(repo.link_pack(&stored).unwrap(), linked);
            assert_eq!(objects(&source), before);
            keep_pack(&linked, || Ok(true)).unwrap();

            git(&source, &["gc", "--quiet", "--prune=now"]);
            assert_eq!(inode(&linked), inode(&stored));
            assert_eq!(objects(&source), before);
            git(&source, &["fsck", "--full", "--strict"]);
            // Only what isn't in the linked pack is in another one.
            let private = git(&source, &["rev-parse", "private"]);
            let folder = linked.parent().unwrap();
            let indexes = fs::read_dir(folder)
                .unwrap()
                .map(|file| file.unwrap().path());
            let indexes = indexes.filter(|file| {
                file.extension().unwrap() == "idx" && *file != linked.with_extension("idx")
            });
            let [other] = &indexes.collect::<Vec<_>>()[..] else {
                panic!("{format}")
            };
            let listed = git(&source, &["verify-pack", "-v", other.to_str().unwrap()]);
            assert!(listed.contains(&private), "{listed}");
            let main = git(&source, &["rev-parse", "main"]);
            assert!(!listed.contains(&format!("{main} commit")), "{listed}");
        }
    }

    #[test]
    fn a_pack_that_cant_be_linked_leaves_nothing_behind() {
        let source = repo_with_similar_files();
        let short = ["commit", "--amend", "--message=short"];
        git(source.path(), &short);
        let thin = new_pack(source.path(), &["main"], &["main~1"]).unwrap();
        let stored = source.path().join("stored");
        let repo = Repo::open(source.path()).unwrap();
        let folder = source.path().join(".git/objects");
        let list = || {
            let files = [&folder, &folder.join("pack")].map(|folder| {
                fs::read_dir(folder)
                    .unwrap()
                    .map(|file| file.unwrap().path())
            });
            let mut files: Vec<_> = files.into_iter().flatten().collect();
            files.sort();
            files
        };
        let before = list();
        for contents in [&thin.unwrap()[..], b"not a pack"] {
            fs::write(&stored, contents).unwrap();
            assert!(repo.link_pack(&stored).is_err());
            assert_eq!(list(), before);
            assert!(fs::read(&stored).unwrap() == contents);
        }
        assert!(repo.link_pack(&source.path().join("missing")).is_err());
        assert_eq!(list(), before);
    }

    #[test]
    fn only_a_pack_that_was_replaced_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack-1.pack");
        let note = dir.path().join("pack-1.keep");
        assert!(!keep_pack(&pack, || Ok(false)).unwrap());
        assert!(!note.exists());
        assert!(keep_pack(&pack, || Err(refused())).is_err());
        assert!(!note.exists());
        let has_note = || Ok(note.exists());
        assert!(keep_pack(&pack, has_note).unwrap());
        assert!(note.exists());

        // The user's own one stays as it is.
        fs::write(&note, "mine").unwrap();
        for replaced in [false, true] {
            assert_eq!(keep_pack(&pack, || Ok(replaced)).unwrap(), replaced);
            assert_eq!(fs::read(&note).unwrap(), b"mine");
        }
    }

    #[test]
    fn dropping_an_import_adds_nothing() {
        let source = repo_with_history();
        let (_, pack) = pack(source.path(), false).unwrap();
        let copy = empty_repo();
        let mut import = Repo::open(copy.path())
            .unwrap()
            .import(Show::Problems)
            .unwrap();
        import.write(&pack).unwrap();
        drop(import);
        assert_eq!(objects(copy.path()), [""; 0]);
    }

    /// Returns the last line of each commit and tag that is listed.
    fn new_names(dir: &Path, wanted: &[&str], published: &[&str]) -> Vec<String> {
        let hash = |name: &&str| git(dir, &["rev-parse", name]);
        let wanted: Vec<_> = wanted.iter().map(hash).collect();
        let published: Vec<_> = published.iter().map(hash).collect();
        let wanted: Vec<_> = wanted.iter().map(String::as_str).collect();
        let published: Vec<_> = published.iter().map(String::as_str).collect();
        let objects = Repo::open(dir).unwrap();
        let objects = objects.new_commits_and_tags(&wanted, &published).unwrap();
        let describe = |object: Object| {
            let kind = if object.is_tag { "tag" } else { "commit" };
            let show = ["--no-replace-objects", "cat-file", kind, &object.hash];
            let printed = git(dir, &show);
            let content = String::from_utf8(object.content).unwrap();
            assert_eq!(content.trim(), printed);
            content.trim().lines().last().unwrap().to_owned()
        };
        objects.into_iter().map(describe).collect()
    }

    #[test]
    fn lists_the_commits_and_tags_that_nobody_has_yet() {
        let dir = repo_with_history();
        let dir = dir.path();
        git(
            dir,
            &["tag", "--annotate", "outer", "--message=outer", "new"],
        );
        git(dir, &["tag", "files", "side^{tree}"]);
        git(
            dir,
            &["tag", "--annotate", "tree", "--message=tree", "side:"],
        );

        assert_eq!(new_names(dir, &["side"], &[]), ["one", "two", "three"]);
        assert_eq!(new_names(dir, &["side"], &["old"]), ["two", "three"]);
        assert_eq!(new_names(dir, &["side"], &["side"]), [""; 0]);
        assert_eq!(new_names(dir, &["old"], &["side"]), [""; 0]);
        assert_eq!(new_names(dir, &["files"], &[]), [""; 0]);
        assert_eq!(new_names(dir, &["tree"], &[]), ["tree"]);
        // A tag can be at another one.
        let mut nested = new_names(dir, &["outer"], &["main"]);
        nested.sort();
        assert_eq!(nested, ["new", "outer"]);
        assert_eq!(new_names(dir, &["outer"], &["new"]), ["outer"]);

        // A repo may not have all that others published.
        let repo = Repo::open(dir).unwrap();
        let main = git(dir, &["rev-parse", "main"]);
        let unknown = "1".repeat(40);
        let new = repo.new_commits_and_tags(&[&main], &[&unknown]).unwrap();
        assert_eq!(new.len(), 2);
        assert!(repo.new_commits_and_tags(&[&unknown], &[]).is_err());
        assert_eq!(repo.new_commits_and_tags(&[], &[&unknown]).unwrap(), []);
    }

    #[test]
    fn nothing_can_hide_a_new_commit() {
        let dir = repo_with_history();
        let dir = dir.path();
        let [main, side] = ["main", "side"].map(|name| git(dir, &["rev-parse", name]));
        git(dir, &["replace", "--graft", "side"]);
        // Git still reads this old file, which gives commits other parents.
        std::fs::write(dir.join(".git/info/grafts"), format!("{main}\n")).unwrap();
        std::fs::write(dir.join(".git/shallow"), format!("{side}\n")).unwrap();
        assert_eq!(git(dir, &["rev-list", "--count", "side"]), "1");
        assert_eq!(new_names(dir, &["side"], &[]), ["one", "two", "three"]);
    }

    #[test]
    fn lists_new_commits_in_a_repo_with_sha256_hashes() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--object-format=sha256"]);
        commit(dir.path(), "one");
        git(dir.path(), &["tag", "old"]);
        commit(dir.path(), "two");
        assert_eq!(new_names(dir.path(), &["main"], &["old"]), ["two"]);
    }

    #[test]
    fn parents_come_first_even_with_wrong_dates() {
        let dir = empty_repo();
        let dir = dir.path();
        // Each is older than its parent.
        for (title, year) in [("one", 2030), ("two", 2020), ("three", 2010)] {
            let date = format!("{year}-01-01T00:00:00Z");
            let mut commit = std::process::Command::new("git");
            commit
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["commit", "--allow-empty", "--message", title])
                .current_dir(dir)
                .env("GIT_COMMITTER_DATE", &date);
            assert!(commit.output().unwrap().status.success());
            git(dir, &["tag", title]);
        }
        // Git would otherwise go through these by date.
        let wanted = ["one", "two", "three"];
        assert_eq!(new_names(dir, &wanted, &[]), wanted);
    }
}
