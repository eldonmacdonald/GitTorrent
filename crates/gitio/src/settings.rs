//! Keeps the user's name, signature and working hours out of the commits that
//! they make in repos that this node shared or cloned.
//!
//! Each of those repos includes one settings file of the node. A new identity is
//! therefore used in all of them at once, without a list of where they are. The
//! file also makes git use the node's folder of hooks.

use std::ffi::OsStr;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::{fmt, fs};

use gittorrent_core::files::{create_private_dir, describe, write_private, write_private_program};

use crate::repo::Repo;

/// Every hook that git looks for in its folder of hooks. That folder replaces the
/// user's own, so each of these has to run the user's hook.
const HOOKS: [&str; 27] = [
    "applypatch-msg",
    "commit-msg",
    "p4-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "p4-prepare-changelist",
    "post-applypatch",
    "post-checkout",
    "post-commit",
    "post-index-change",
    "post-merge",
    "post-receive",
    "post-rewrite",
    "post-update",
    "pre-applypatch",
    "pre-auto-gc",
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "pre-rebase",
    "pre-receive",
    "prepare-commit-msg",
    "proc-receive",
    "push-to-checkout",
    "reference-transaction",
    "sendemail-validate",
    "update",
];

const RUN_HOOK: &str = include_str!("run-hook.sh");

/// Who a commit says that it is by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    pub name: String,
    pub email: String,
}

impl Author {
    /// For everyone who has no identity.
    pub fn placeholder() -> Self {
        Self {
            name: "anonymous".to_owned(),
            email: "anonymous@gittorrent.invalid".to_owned(),
        }
    }
}

impl fmt::Display for Author {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} <{}>", self.name, self.email)
    }
}

/// The settings and hooks that this node's repos use.
pub struct Settings {
    dir: PathBuf,
}

impl Settings {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("git"),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("config")
    }

    fn hooks(&self) -> PathBuf {
        self.dir.join("hooks")
    }

    /// Creates or updates the files. The hooks run `program`, which is `gittorrent`.
    pub fn save(&self, author: &Author, program: &Path) -> io::Result<()> {
        self.save_hooks(program)
            .map_err(|e| describe(e, "can't write to", &self.hooks()))?;
        // Git should never find this file without the hooks.
        let file = self.file();
        replace(&file, &self.contents(author), write_private)
            .map_err(|e| describe(e, "can't write", &file))
    }

    fn save_hooks(&self, program: &Path) -> io::Result<()> {
        create_private_dir(&self.hooks())?;
        let program = quote_for_shell(program.as_os_str().as_bytes());
        let script = [b"#!/bin/sh\nprogram=", &program[..], RUN_HOOK.as_bytes()].concat();
        replace(&self.dir.join("run-hook"), &script, write_private_program)?;
        for hook in HOOKS {
            match symlink("../run-hook", self.hooks().join(hook)) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                result => result?,
            }
        }
        Ok(())
    }

    fn contents(&self, author: &Author) -> Vec<u8> {
        let mut contents =
            b"# GitTorrent made this file, and replaces it when needed. The git repos that\n\
              # it shared or cloned include it.\n[core]\n\thooksPath = "
                .to_vec();
        contents.extend(quote_for_git(self.hooks().as_os_str().as_bytes()));
        contents.push(b'\n');
        // Git prefers the last two, so global ones would win over a local `user`.
        for section in ["user", "author", "committer"] {
            contents.extend(format!("[{section}]\n\tname = ").bytes());
            contents.extend(quote_for_git(author.name.as_bytes()));
            contents.extend(b"\n\temail = ");
            contents.extend(quote_for_git(author.email.as_bytes()));
            contents.push(b'\n');
        }
        contents
    }

    /// Makes a repo use these settings. The global ones aren't changed.
    pub fn apply(&self, repo: &Repo, author: &Author) -> io::Result<()> {
        for key in ["commit.gpgSign", "tag.gpgSign", "tag.forceSignAnnotated"] {
            repo.set(key, OsStr::new("false"))?;
        }
        // Git ignores a missing file without a word. If this node's data is ever
        // deleted, these keep it from using the global name instead.
        for section in ["user", "author", "committer"] {
            repo.set(&format!("{section}.name"), OsStr::new(&author.name))?;
            repo.set(&format!("{section}.email"), OsStr::new(&author.email))?;
        }
        // This condition is always true. Unlike a plain `include`, it gets its own
        // place after what is set above, so the file wins.
        repo.set("includeIf.gitdir:/.path", self.file().as_os_str())
    }
}

/// Writes a file, unless it already has these contents.
fn replace(
    path: &Path,
    contents: &[u8],
    write: fn(&Path, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == contents) {
        return Ok(());
    }
    write(path, contents)
}

/// Quotes a value for a git settings file.
fn quote_for_git(value: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'"'];
    for &byte in value {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            b'\n' => quoted.extend(b"\\n"),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

pub fn quote_for_shell(value: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for &byte in value {
        match byte {
            b'\'' => quoted.extend(br"'\''"),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output};

    use tempfile::TempDir;

    use super::*;
    use crate::repo::output_of;

    /// Contains characters that need quotes in some places.
    const DATA_DIR: &str = "it's \"my\" $HOME\\data # 1";

    /// A user with global settings and a repo that uses this node's settings.
    struct User {
        dir: TempDir,
        repo: PathBuf,
        settings: Settings,
    }

    fn alice() -> Author {
        Author {
            name: "a  b.c".to_owned(),
            email: "key@gittorrent.invalid".to_owned(),
        }
    }

    impl User {
        fn new() -> Self {
            let user = Self::without_settings();
            user.save(&alice());
            let repo = Repo::open(&user.repo).unwrap();
            user.settings.apply(&repo, &alice()).unwrap();
            user
        }

        fn without_settings() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let user = Self {
                repo: dir.path().join("repo"),
                settings: Settings::new(&dir.path().join(DATA_DIR)),
                dir,
            };
            fs::create_dir(&user.repo).unwrap();
            user.git(&["init", "--initial-branch=main"]);
            for key in ["user", "author", "committer"] {
                user.git(&["config", "--global", &format!("{key}.name"), "Real"]);
                user.git(&["config", "--global", &format!("{key}.email"), "real@x"]);
            }
            user
        }

        /// In place of `gittorrent`, the hooks run a program that says so.
        fn save(&self, author: &Author) {
            let program = self.dir.path().join("it's a program");
            add_hook(&program, "echo \"program: $*\"");
            self.settings.save(author, &program).unwrap();
        }

        fn run(&self, args: &[&str], input: &str) -> Output {
            let mut git = Command::new("git");
            git.args(args)
                .current_dir(&self.repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.dir.path().join("global"))
                .stdout(std::process::Stdio::piped());
            output_of(git, input.as_bytes()).unwrap()
        }

        fn git(&self, args: &[&str]) -> String {
            let output = self.run(args, "");
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        }

        /// Runs a hook as git would, and returns what it printed.
        fn hook(&self, name: &str) -> String {
            let output = self.run(&["hook", "run", name, "--", "1st", "2nd arg"], "");
            assert!(output.status.success(), "{name}: {output:?}");
            // Git shows all that hooks print on stderr.
            String::from_utf8(output.stderr).unwrap()
        }

        fn author(&self) -> String {
            let author = self.git(&["var", "GIT_AUTHOR_IDENT"]);
            let committer = self.git(&["var", "GIT_COMMITTER_IDENT"]);
            let person = |ident: &str| ident.rsplitn(3, ' ').last().unwrap().to_owned();
            assert_eq!(person(&author), person(&committer));
            person(&author)
        }
    }

    fn add_hook(path: &Path, commands: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{commands}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_repo_uses_the_authors_name_instead_of_the_global_one() {
        let user = User::without_settings();
        assert_eq!(user.author(), "Real <real@x>");
        let global = || fs::read(user.dir.path().join("global")).unwrap();
        let before = global();
        user.git(&["config", "user.name", "Local"]);

        user.save(&alice());
        let repo = Repo::open(&user.repo).unwrap();
        user.settings.apply(&repo, &alice()).unwrap();
        assert_eq!(user.author(), alice().to_string());
        assert_eq!(global(), before);

        // Another identity needs no change to the repo.
        let settings = fs::read(user.repo.join(".git/config")).unwrap();
        let bob = Author {
            name: "bob".to_owned(),
            email: "other@gittorrent.invalid".to_owned(),
        };
        user.save(&bob);
        assert_eq!(user.author(), bob.to_string());
        // Applying them again changes nothing.
        user.settings.apply(&repo, &alice()).unwrap();
        assert_eq!(fs::read(user.repo.join(".git/config")).unwrap(), settings);
        assert_eq!(user.author(), bob.to_string());
    }

    #[test]
    fn a_repo_doesnt_sign_commits_or_tags() {
        let user = User::new();
        for key in ["commit.gpgSign", "tag.gpgSign", "tag.forceSignAnnotated"] {
            user.git(&["config", "--global", key, "true"]);
            assert_eq!(user.git(&["config", key]), "false\n", "{key}");
        }
    }

    #[test]
    fn the_global_name_stays_hidden_without_the_nodes_data() {
        let user = User::new();
        fs::remove_dir_all(&user.settings.dir).unwrap();
        assert_eq!(user.author(), alice().to_string());
        // The user's own hooks still run.
        add_hook(&user.repo.join(".git/hooks/pre-commit"), "echo mine");
        assert_eq!(user.hook("pre-commit"), "mine\n");
    }

    #[test]
    fn only_the_owner_can_read_the_files() {
        let user = User::new();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = &user.settings.dir;
        assert_eq!(mode(dir), 0o700);
        assert_eq!(mode(&dir.join("hooks")), 0o700);
        assert_eq!(mode(&dir.join("run-hook")), 0o700);
        assert_eq!(mode(&dir.join("config")), 0o600);
    }

    #[test]
    fn saving_again_repairs_the_files() {
        let user = User::new();
        fs::remove_file(user.settings.dir.join("hooks/post-commit")).unwrap();
        fs::write(user.settings.dir.join("run-hook"), "old version").unwrap();
        fs::write(user.settings.file(), "").unwrap();
        user.save(&alice());
        assert_eq!(user.author(), alice().to_string());
        assert_eq!(
            user.hook("post-commit"),
            "program: hook post-commit 1st 2nd arg\n"
        );
    }

    #[test]
    fn every_hook_that_the_user_has_still_runs() {
        let user = User::new();
        for name in HOOKS {
            let program = match name {
                "post-commit" | "post-merge" | "post-applypatch" => {
                    format!("program: hook {name} 1st 2nd arg\n")
                }
                _ => String::new(),
            };
            if name != "push-to-checkout" {
                assert_eq!(user.hook(name), program);
            }
            // It gets the same arguments, and the time is hidden before it runs.
            let hook = user.repo.join(".git/hooks").join(name);
            add_hook(&hook, "echo \"mine: $# $2\"");
            assert_eq!(user.hook(name), format!("{program}mine: 2 2nd arg\n"));
            // Git ignores hooks that can't be run.
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
            if name != "push-to-checkout" {
                assert_eq!(user.hook(name), program);
            }
        }
    }

    #[test]
    fn hooks_come_from_the_same_folder_as_without_gittorrent() {
        let user = User::new();
        let expect = |folder: &str| {
            assert_eq!(user.hook("pre-commit"), format!("{folder}\n"));
            assert_eq!(user.hook("commit-msg"), "", "{folder}");
        };
        // Each of these has priority over the ones before.
        add_hook(&user.repo.join(".git/hooks/pre-commit"), "echo repo");
        expect("repo");
        let global = user.dir.path().join("global hooks");
        add_hook(&global.join("pre-commit"), "echo global");
        add_hook(&user.repo.join(".git/hooks/commit-msg"), "echo unused");
        let global = global.to_str().unwrap();
        user.git(&["config", "--global", "core.hooksPath", global]);
        expect("global");
        // Hooks run in the repo's top folder.
        add_hook(&user.repo.join(".local/pre-commit"), "echo local");
        user.git(&["config", "core.hooksPath", ".local"]);
        expect("local");
        // Some people turn their hooks off like this.
        user.git(&["config", "core.hooksPath", "/dev/null"]);
        assert_eq!(user.hook("pre-commit"), "");
        let hidden = "program: hook post-commit 1st 2nd arg\n";
        assert_eq!(user.hook("post-commit"), hidden);
    }

    #[test]
    fn hooks_get_their_input_and_can_refuse() {
        let user = User::new();
        user.git(&["commit", "--allow-empty", "--message=one"]);
        let hook = user.repo.join(".git/hooks/reference-transaction");
        add_hook(
            &hook,
            "while read -r line; do echo \"$1 $line\"; done >&2; exit 1",
        );
        let output = user.run(&["branch", "new"], "");
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(" refs/heads/new\n"), "{error}");
        assert_eq!(user.git(&["branch", "--list", "new"]), "");
    }

    #[test]
    fn hooks_work_in_other_worktrees() {
        let user = User::new();
        user.git(&["commit", "--allow-empty", "--message=one"]);
        user.git(&["worktree", "add", "../other"]);
        add_hook(&user.repo.join(".git/hooks/pre-commit"), "echo mine");
        let other = User {
            repo: user.dir.path().join("other"),
            ..user
        };
        assert_eq!(other.hook("pre-commit"), "mine\n");
        assert_eq!(other.author(), alice().to_string());
    }

    #[test]
    fn a_push_still_updates_the_files() {
        let user = User::new();
        user.git(&["config", "receive.denyCurrentBranch", "updateInstead"]);
        fs::write(user.repo.join("file"), "one").unwrap();
        user.git(&["add", "file"]);
        user.git(&["commit", "--message=one"]);
        let source = User {
            repo: user.dir.path().join("source"),
            dir: tempfile::tempdir().unwrap(),
            settings: Settings::new(user.dir.path()),
        };
        user.git(&["clone", ".", "../source"]);
        let push = |contents: &str| {
            fs::write(source.repo.join("file"), contents).unwrap();
            source.git(&[
                "-c",
                "user.name=B",
                "-c",
                "user.email=b@x",
                "commit",
                "-am",
                "x",
            ]);
            source.run(&["push"], "").status.success()
        };
        assert!(push("two"));
        assert_eq!(fs::read(user.repo.join("file")).unwrap(), b"two");
        assert_eq!(user.git(&["status", "--porcelain"]), "");

        // Changes that aren't committed are safe.
        fs::write(user.repo.join("file"), "mine").unwrap();
        assert!(!push("three"));
        assert_eq!(fs::read(user.repo.join("file")).unwrap(), b"mine");
    }

    #[test]
    fn a_hook_says_when_gittorrent_is_gone() {
        let user = User::new();
        let program = user.dir.path().join("it's a program");
        fs::remove_file(program).unwrap();
        add_hook(&user.repo.join(".git/hooks/post-commit"), "echo mine");
        // Leaves out folders where the real program could be.
        let output = Command::new("git")
            .args(["hook", "run", "post-commit"])
            .current_dir(&user.repo)
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("the time of this commit isn't hidden"),
            "{error}"
        );
        assert!(error.ends_with("mine\n"), "{error}");
    }
}
