//! Makes commits with the real `git` in repos that were shared or cloned, and
//! checks what they show about the user.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Network, Node, url};

const PLACEHOLDER: &str = "anonymous <anonymous@gittorrent.invalid>";

/// The name and address in commits of a node made by `Node::new`.
fn author(node: &Node) -> String {
    format!("alice <{}@gittorrent.invalid>", node.fingerprint())
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    node.home.path().join(folder)
}

/// A node with a repo that it shared, with all branches.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let node = Node::new(network);
    let repo = node.repo("repo");
    let url = url(&node.share(&repo, &["--all"])).to_owned();
    (node, repo, url)
}

fn hash(node: &Node, dir: &Path, name: &str) -> String {
    node.git(dir, &["rev-parse", name]).trim().to_owned()
}

fn add_file(node: &Node, dir: &Path, name: &str, contents: &str) {
    fs::write(dir.join(name), contents).unwrap();
    node.git(dir, &["add", name]);
}

/// Checks that the newest commit shows this author and committer, no exact time
/// and no signature.
fn assert_safe(node: &Node, dir: &Path, author: &str) {
    let commit = node.git(dir, &["cat-file", "-p", "HEAD"]);
    let (headers, _) = commit.split_once("\n\n").unwrap();
    for header in ["author", "committer"] {
        let prefix = format!("{header} {author} ");
        let date = headers.lines().find_map(|line| line.strip_prefix(&prefix));
        let seconds = date.expect(&commit).strip_suffix(" +0000").expect(&commit);
        assert_eq!(seconds.parse::<u64>().unwrap() % 86400, 0, "{commit}");
    }
    let names = headers.lines().filter_map(|line| line.split(' ').next());
    let names: Vec<_> = names.filter(|&name| name != "parent").collect();
    assert_eq!(names, ["tree", "author", "committer"], "{commit}");

    // This is what the user is told to look at.
    let log = node.git(dir, &["log", "-1", "--format=fuller"]);
    for date in ["AuthorDate: ", "CommitDate: "] {
        let date = log.lines().find_map(|line| line.strip_prefix(date));
        let date = date.expect(&log);
        assert!(date.contains(" 00:00:00 "), "{log}");
        assert!(date.ends_with(" +0000"), "{log}");
    }
}

/// Global settings with a real name, email and signing key, which sign all that
/// they can.
fn use_revealing_settings(node: &Node) -> Vec<u8> {
    let key = node.home.path().join("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "real-key", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    for (setting, value) in [
        ("user.name", "Real Name"),
        ("user.email", "real@example.com"),
        ("author.name", "Real Author"),
        ("author.email", "real-author@example.com"),
        ("committer.name", "Real Committer"),
        ("committer.email", "real-committer@example.com"),
        ("gpg.format", "ssh"),
        ("user.signingKey", key.to_str().unwrap()),
        ("commit.gpgSign", "true"),
        ("tag.gpgSign", "true"),
        ("tag.forceSignAnnotated", "true"),
    ] {
        node.git(
            node.home.path(),
            &["config", "--global", "--replace-all", setting, value],
        );
    }
    fs::read(node.home.path().join(".gitconfig")).unwrap()
}

/// Makes a commit and an annotated tag in each way, and returns all of them.
fn commit_and_tags(node: &Node, dir: &Path) -> String {
    node.git(dir, &["commit", "--allow-empty", "--message=new"]);
    node.git(dir, &["tag", "--annotate", "new-a", "--message=new"]);
    node.git(dir, &["tag", "new-m", "--message=new"]);
    ["HEAD", "new-a", "new-m"]
        .map(|name| node.git(dir, &["cat-file", "-p", name]))
        .concat()
}

#[test]
fn global_settings_dont_reach_new_commits_and_tags() {
    let network = Network::new();
    let (alice, shared, url) = shared(&network);
    let copy = clone(&alice, &url, "copy");
    let bob = Node::without_identity(&network);
    let anonymous = clone(&bob, &url, "copy");

    let name = author(&alice);
    for (node, dirs, name) in [
        (&alice, vec![shared, copy], name.as_str()),
        (&bob, vec![anonymous], PLACEHOLDER),
    ] {
        let other = node.repo("other");
        let settings = use_revealing_settings(node);
        // In any other repo, they do reach them.
        let shown = commit_and_tags(node, &other);
        assert_eq!(shown.matches("Real ").count(), 4, "{shown}");
        assert_eq!(shown.matches("BEGIN SSH SIGNATURE").count(), 3, "{shown}");

        for dir in dirs {
            let shown = commit_and_tags(node, &dir);
            for secret in ["Real", "real", "SIGNATURE", "gpgsig"] {
                assert!(!shown.contains(secret), "{shown}");
            }
            assert_eq!(shown.matches(&format!(" {name} ")).count(), 4, "{shown}");
            assert_safe(node, &dir, name);
        }
        let now = fs::read(node.home.path().join(".gitconfig")).unwrap();
        assert_eq!(now, settings);
    }
}

#[test]
fn init_and_clone_dont_change_global_settings() {
    let network = Network::new();
    let node = Node::without_identity(&network);
    let repo = node.repo("repo");
    let settings = use_revealing_settings(&node);
    node.create_identity();
    node.unlock();
    let url = url(&node.share(&repo, &[])).to_owned();
    clone(&node, &url, "copy");
    let now = fs::read(node.home.path().join(".gitconfig")).unwrap();
    assert_eq!(now, settings);
}

#[test]
fn commits_have_the_same_name_in_every_repo_of_a_node() {
    let network = Network::new();
    let (alice, first, url) = shared(&network);
    let second = alice.repo("second");
    // The repo's own name is replaced too.
    alice.git(&second, &["config", "user.name", "Local"]);
    alice.git(&second, &["config", "author.email", "local@example.com"]);
    let output = alice.share(&second, &[]);
    let name = author(&alice);
    assert!(output.contains(&format!("New commits here are by {name}")));

    let copy = clone(&alice, &url, "copy");
    let other_copy = clone(&alice, &url, "with space");
    for dir in [first, second, copy, other_copy] {
        alice.git(&dir, &["commit", "--allow-empty", "--message=new"]);
        let format = "--format=%an <%ae>|%cn <%ce>";
        let shown = alice.git(&dir, &["log", "-1", format]);
        assert_eq!(shown, format!("{name}|{name}\n"));
    }
}

#[test]
fn a_commit_and_an_amend_change_only_the_dates() {
    let (alice, repo, _) = shared(&Network::new());
    let name = author(&alice);
    add_file(&alice, &repo, "file", "one\n");
    add_file(&alice, &repo, "staged", "not in this commit\n");
    fs::write(repo.join("untracked"), "x").unwrap();
    let before = hash(&alice, &repo, "HEAD");

    let message = "Subject\n\n  Indented\n\n\n# not a comment\n";
    // Returns the hash that git printed.
    let commit = |options: &[&str], message: &str| {
        let message = format!("--message={message}");
        let args = ["commit", "--cleanup=verbatim", &message, "--only", "file"];
        let printed = alice.git(&repo, &[&args[..], options].concat());
        assert_safe(&alice, &repo, &name);
        // The first line is like "[main 1234567] Subject".
        let printed = printed.split([' ', ']']).nth(1).unwrap().to_owned();
        assert_ne!(
            hash(&alice, &repo, &printed),
            hash(&alice, &repo, "HEAD"),
            "nothing was hidden"
        );
        printed
    };
    let assert_same = |printed: &str, message: &str, contents: &str| {
        let show = |name: &str| {
            let format = "--format=%T %P%n%B";
            alice.git(&repo, &["log", "-1", "--stat", "--patch", format, name])
        };
        assert_eq!(show("HEAD"), show(printed));
        let raw = alice.git(&repo, &["cat-file", "commit", "HEAD"]);
        assert_eq!(raw.split_once("\n\n").unwrap().1, message);
        assert_eq!(alice.git(&repo, &["show", "HEAD:file"]), contents);
        assert_eq!(hash(&alice, &repo, "HEAD~"), before);
        // What else was staged still is, and nothing more.
        assert_eq!(
            alice.git(&repo, &["status", "--porcelain"]),
            "A  staged\n?? untracked\n"
        );
        assert_eq!(fs::read_to_string(repo.join("file")).unwrap(), contents);
    };

    let printed = commit(&[], message);
    assert_same(&printed, message, "one\n");
    fs::write(repo.join("file"), "two\n").unwrap();
    let printed = commit(&["--amend"], "Better\n");
    assert_same(&printed, "Better\n", "two\n");
}

/// Makes `main` and `topic` differ from their last common commit in one file each.
fn diverge(node: &Node, repo: &Path, (ours, theirs): (&str, &str)) {
    node.git(repo, &["switch", "--quiet", "--create", "topic"]);
    add_file(node, repo, theirs, "theirs\n");
    node.git(repo, &["commit", "--message=theirs"]);
    node.git(repo, &["switch", "--quiet", "main"]);
    add_file(node, repo, ours, "ours\n");
    node.git(repo, &["commit", "--message=ours"]);
}

#[test]
fn a_merge_changes_only_the_dates() {
    let (alice, repo, _) = shared(&Network::new());
    let name = author(&alice);
    diverge(&alice, &repo, ("a", "b"));
    let parents = ["main", "topic"].map(|branch| hash(&alice, &repo, branch));
    fs::write(repo.join("a"), "not committed\n").unwrap();

    alice.git(&repo, &["merge", "topic", "--message=Merged\n\nBody"]);
    assert_safe(&alice, &repo, &name);
    let shown = alice.git(&repo, &["log", "-1", "--format=%P%n%B"]);
    assert_eq!(shown, format!("{}\nMerged\n\nBody\n\n", parents.join(" ")));
    let files = alice.git(&repo, &["ls-tree", "--name-only", "HEAD"]);
    assert_eq!(files, "a\nb\n");
    assert_eq!(alice.git(&repo, &["show", "HEAD:a"]), "ours\n");
    assert_eq!(alice.git(&repo, &["status", "--porcelain"]), " M a\n");
    // Those that were merged keep their hashes.
    assert_eq!(hash(&alice, &repo, "topic"), parents[1]);
}

#[test]
fn a_merge_with_a_conflict_or_several_branches_hides_the_time() {
    let (alice, repo, _) = shared(&Network::new());
    let name = author(&alice);
    diverge(&alice, &repo, ("same", "same"));
    assert!(!alice.try_git(&repo, &["merge", "topic"]).0);
    add_file(&alice, &repo, "same", "both\n");
    alice.git(&repo, &["commit", "--no-edit"]);
    assert_safe(&alice, &repo, &name);
    assert_eq!(alice.git(&repo, &["show", "HEAD:same"]), "both\n");
    let parents = |name| alice.git(&repo, &["log", "-1", "--format=%P", name]);
    assert_eq!(parents("HEAD").split_whitespace().count(), 2);

    for branch in ["x", "y"] {
        alice.git(&repo, &["switch", "--create", branch, "main"]);
        add_file(&alice, &repo, branch, "new\n");
        alice.git(&repo, &["commit", "--message=new"]);
    }
    alice.git(&repo, &["switch", "main"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=ours"]);
    alice.git(&repo, &["merge", "x", "y"]);
    assert_safe(&alice, &repo, &name);
    assert_eq!(parents("HEAD").split_whitespace().count(), 3);
}

#[test]
fn a_fast_forward_keeps_the_hashes_of_commits() {
    let network = Network::new();
    // Bob gets alice's history, in which every commit has an exact time.
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    alice.git(&repo, &["commit", "--allow-empty", "--message=ours"]);
    alice.git(&repo, &["branch", "before"]);
    alice.git(&repo, &["merge", "side"]);
    let url = url(&alice.share(&repo, &["--all"])).to_owned();
    let bob = Node::new(&network);
    let copy = clone(&bob, &url, "copy");
    let merged = hash(&alice, &repo, "main");
    assert_eq!(hash(&bob, &copy, "origin/main"), merged);

    // The newest commit is a merge, and its first parent is where bob is now, just
    // as if he had made it. He refers to it by name, by hash, or by both parents.
    for args in [
        &["merge", "origin/main"][..],
        &["merge", &merged],
        &["merge", "origin/side", "origin/main"],
        &["merge", "--ff-only", "origin/main"],
        &["pull", "--ff-only", ".", "origin/main"],
        &["rebase", "origin/main"],
    ] {
        bob.git(&copy, &["reset", "--hard", "origin/before"]);
        bob.git(&copy, args);
        assert_eq!(hash(&bob, &copy, "HEAD"), merged, "{args:?}");
    }

    // Neither of these makes a commit, so the newest one is still alice's.
    bob.git(&copy, &["merge", "origin/side"]);
    assert_eq!(hash(&bob, &copy, "HEAD"), merged);
    bob.git(&copy, &["switch", "--create", "other", "origin/before"]);
    add_file(&bob, &copy, "file", "new\n");
    bob.git(&copy, &["commit", "--message=other"]);
    bob.git(&copy, &["switch", "main"]);
    bob.git(&copy, &["merge", "--squash", "other"]);
    assert_eq!(hash(&bob, &copy, "HEAD"), merged);
    assert_eq!(bob.git(&copy, &["status", "--porcelain"]), "A  file\n");

    // A new commit on top changes none of those below it.
    bob.git(&copy, &["commit", "--message=squashed"]);
    assert_safe(&bob, &copy, &author(&bob));
    assert_eq!(hash(&bob, &copy, "HEAD~"), merged);
    // Neither does a merge.
    bob.git(&copy, &["merge", "--no-ff", "--no-edit", "other"]);
    assert_safe(&bob, &copy, &author(&bob));
    assert_eq!(hash(&bob, &copy, "HEAD~2"), merged);
}

#[test]
fn published_commits_keep_their_hashes() {
    let (alice, repo, url) = shared(&Network::new());
    let published = hash(&alice, &repo, "main");
    let listed = alice.git(&repo, &["ls-remote", "origin"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    assert_eq!(hash(&alice, &repo, "HEAD~"), published);

    // Moving to them, in any way, isn't a new commit.
    alice.git(&repo, &["fetch"]);
    for args in [
        &["reset", "--hard", "HEAD~"][..],
        &["switch", "--detach", "origin/main"],
        &["switch", "main"],
    ] {
        alice.git(&repo, args);
        assert_eq!(hash(&alice, &repo, "HEAD"), published, "{args:?}");
    }
    // Sharing again doesn't either.
    alice.share(&repo, &[]);
    assert_eq!(alice.git(&repo, &["ls-remote", &url]), listed);
    assert_eq!(hash(&alice, &repo, "main"), published);
}

#[test]
fn a_new_identity_replaces_the_placeholder_in_existing_clones() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = Node::without_identity(&network);
    let args = ["clone", &url, "copy"];
    let (ok, _, notice) = bob.try_git(bob.home.path(), &args);
    assert!(ok, "{notice}");
    assert!(notice.contains(PLACEHOLDER), "{notice}");
    assert!(notice.contains("gittorrent identity create"), "{notice}");
    // The other one is moved, so that nothing can depend on where it was.
    clone(&bob, &url, "other");
    let (copy, moved) = (bob.home.path().join("copy"), bob.home.path().join("moved"));
    fs::rename(bob.home.path().join("other"), &moved).unwrap();

    for dir in [&copy, &moved] {
        bob.git(dir, &["commit", "--allow-empty", "--message=before"]);
        assert_safe(&bob, dir, PLACEHOLDER);
    }
    let before = hash(&bob, &copy, "HEAD");
    bob.create_identity();
    for dir in [&copy, &moved] {
        bob.git(dir, &["commit", "--allow-empty", "--message=after"]);
        assert_safe(&bob, dir, &author(&bob));
        bob.git(dir, &["tag", "--annotate", "new", "--message=new"]);
        let tag = bob.git(dir, &["cat-file", "-p", "new"]);
        assert!(tag.contains(&format!("tagger {} ", author(&bob))), "{tag}");
    }
    assert_eq!(hash(&bob, &copy, "HEAD~"), before);
}

/// Adds hooks that write down that they ran, and in which commit.
fn add_hooks(dir: &Path, label: &str) {
    fs::create_dir_all(dir).unwrap();
    for name in ["pre-commit", "commit-msg", "post-commit", "post-merge"] {
        let mut script =
            format!("#!/bin/sh\necho \"{label} {name} $(git rev-parse HEAD)\" >> \"$HOME/log\"\n");
        if name == "commit-msg" {
            script += "echo 'Added by a hook' >> \"$1\"\ngrep -q refuse \"$1\" && exit 1\nexit 0\n";
        }
        fs::write(dir.join(name), script).unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Checks that each of the user's hooks runs exactly once, when it should.
fn assert_hooks_run(node: &Node, dir: &Path, label: &str) {
    let log = node.home.path().join("log");
    let _ = fs::remove_file(&log);
    let before = hash(node, dir, "HEAD");
    node.git(dir, &["commit", "--allow-empty", "--message=new"]);
    assert_safe(node, dir, &author(node));
    let after = hash(node, dir, "HEAD");
    let message = node.git(dir, &["log", "-1", "--format=%B"]);
    assert_eq!(message, "new\nAdded by a hook\n\n");
    // The last one already sees the commit without its time.
    let expected = format!(
        "{label} pre-commit {before}\n{label} commit-msg {before}\n{label} post-commit {after}\n"
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), expected);

    let (ok, _, _) = node.try_git(dir, &["commit", "--allow-empty", "--message=refuse"]);
    assert!(!ok);
    assert_eq!(hash(node, dir, "HEAD"), after);

    fs::remove_file(&log).unwrap();
    node.git(dir, &["switch", "--quiet", "--detach", "HEAD~"]);
    node.git(dir, &["commit", "--allow-empty", "--message=beside"]);
    fs::remove_file(&log).unwrap();
    node.git(dir, &["merge", "--no-edit", &after]);
    assert_safe(node, dir, &author(node));
    let merged = hash(node, dir, "HEAD");
    let ran = fs::read_to_string(&log).unwrap();
    let expected = format!("{label} post-merge {merged}\n");
    assert!(ran.ends_with(&expected), "{ran}");
    assert_eq!(ran.matches("post-merge").count(), 1, "{ran}");
}

#[test]
fn hooks_in_the_repo_still_run() {
    let node = Node::new(&Network::new());
    let repo = node.repo("repo");
    add_hooks(&repo.join(".git/hooks"), "repo");
    let hooks = || {
        let mut hooks: Vec<_> = fs::read_dir(repo.join(".git/hooks"))
            .unwrap()
            .map(|hook| hook.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        hooks.sort();
        hooks
    };
    let before = hooks();
    let url = url(&node.share(&repo, &[])).to_owned();
    assert_hooks_run(&node, &repo, "repo");
    assert_eq!(hooks(), before);

    // Hooks can also be added later.
    let copy = clone(&node, &url, "copy");
    add_hooks(&copy.join(".git/hooks"), "later");
    assert_hooks_run(&node, &copy, "later");
}

#[test]
fn hooks_from_global_settings_still_run() {
    let node = Node::new(&Network::new());
    let repo = node.repo("repo");
    let url = url(&node.share(&repo, &[])).to_owned();
    let set = |name: &str, value: &str| {
        node.git(node.home.path(), &["config", "--global", name, value]);
    };

    // Git copies these into each new repo.
    add_hooks(&node.home.path().join("template/hooks"), "template");
    set("init.templateDir", "~/template");
    let copy = clone(&node, &url, "copy");
    assert_hooks_run(&node, &copy, "template");

    // This applies to every repo, instead of the repo's own ones.
    add_hooks(&node.home.path().join("my hooks"), "global");
    set("core.hooksPath", "~/my hooks");
    let second = clone(&node, &url, "second");
    for dir in [&repo, &copy, &second] {
        assert_hooks_run(&node, dir, "global");
    }

    // Some tools set this in the repo.
    add_hooks(&copy.join(".tool"), "tool");
    node.git(&copy, &["config", "core.hooksPath", ".tool"]);
    assert_hooks_run(&node, &copy, "tool");
}

#[test]
fn a_clone_runs_the_users_checkout_hook_once() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = Node::without_identity(&network);
    let hooks = bob.home.path().join("hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\necho ran >> \"$HOME/log\"\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let home = bob.home.path();
    bob.git(home, &["config", "--global", "core.hooksPath", "~/hooks"]);
    clone(&bob, &url, "copy");
    assert_eq!(fs::read_to_string(home.join("log")).unwrap(), "ran\n");
}

#[test]
fn every_other_command_that_makes_commits_hides_the_time() {
    let (alice, repo, _) = shared(&Network::new());
    let name = author(&alice);
    let git = |args: &[&str]| alice.git(&repo, args);
    // Checks all commits after the one with this name.
    let assert_all_safe = |after: &str, count: usize| {
        let commits = git(&["rev-list", &format!("{after}..HEAD")]);
        assert_eq!(commits.lines().count(), count);
        for commit in commits.lines() {
            let dates = git(&["log", "-1", "--format=%ad %cd", "--date=raw", commit]);
            let fields: Vec<_> = dates.split_whitespace().collect();
            for date in fields.chunks(2) {
                assert_eq!(date[0].parse::<u64>().unwrap() % 86400, 0, "{dates}");
                assert_eq!(date[1], "+0000", "{dates}");
            }
        }
    };

    git(&["switch", "--create", "topic"]);
    // These have an exact time, like those from before a repo was shared.
    for file in ["one", "two", "three"] {
        add_file(&alice, &repo, file, "new\n");
        let message = format!("--message={file}");
        git(&["-c", "core.hooksPath=/dev/null", "commit", &message]);
    }
    git(&["switch", "main"]);
    git(&["commit", "--allow-empty", "--message=ours"]);

    git(&["switch", "--create", "picked"]);
    git(&["cherry-pick", "main..topic"]);
    assert_all_safe("main", 3);
    git(&["revert", "--no-edit", "HEAD"]);
    assert_all_safe("main", 4);

    // A cherry-pick that is given up goes back to where it started.
    git(&["switch", "--create", "conflict", "main"]);
    add_file(&alice, &repo, "three", "other\n");
    git(&["commit", "--message=conflict"]);
    let before = hash(&alice, &repo, "HEAD");
    assert!(!alice.try_git(&repo, &["cherry-pick", "main..topic"]).0);
    assert_all_safe("main", 3);
    git(&["cherry-pick", "--abort"]);
    assert_eq!(hash(&alice, &repo, "HEAD"), before);

    git(&["switch", "--create", "rebased", "topic"]);
    git(&["rebase", "main"]);
    assert_all_safe("main", 3);
    assert_eq!(git(&["branch", "--show-current"]), "rebased\n");
    git(&["commit", "--allow-empty", "--fixup=HEAD~"]);
    git(&[
        "-c",
        "sequence.editor=true",
        "rebase",
        "--interactive",
        "--autosquash",
        "main",
    ]);
    assert_all_safe("main", 3);
    assert_eq!(git(&["log", "--format=%s", "main.."]), "three\ntwo\none\n");

    let patches = git(&["format-patch", "--stdout", "main..topic"]);
    fs::write(alice.home.path().join("patches"), patches).unwrap();
    git(&["switch", "--create", "mailed", "main"]);
    git(&["am", "../patches"]);
    assert_all_safe("main", 3);

    // Commits in other places.
    let assert_new_is_safe = |dir: &Path| {
        alice.git(dir, &["commit", "--allow-empty", "--message=new"]);
        assert_safe(&alice, dir, &name);
    };
    git(&["switch", "--detach"]);
    assert_new_is_safe(&repo);
    fs::create_dir(repo.join("folder")).unwrap();
    assert_new_is_safe(&repo.join("folder"));
    git(&["worktree", "add", "../worktree"]);
    assert_new_is_safe(&alice.home.path().join("worktree"));
}

#[test]
fn commits_in_repos_with_sha256_hashes_are_safe() {
    let node = Node::new(&Network::new());
    let repo = node.repo_with("repo", &["init", "--object-format=sha256"]);
    node.share(&repo, &[]);
    node.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    assert_safe(&node, &repo, &author(&node));
    node.git(&repo, &["merge", "side"]);
    assert_safe(&node, &repo, &author(&node));
}

#[test]
fn a_signature_that_is_asked_for_is_removed_with_a_note() {
    let (alice, repo, _) = shared(&Network::new());
    use_revealing_settings(&alice);
    let args = ["commit", "--gpg-sign", "--allow-empty", "--message=new"];
    let (ok, _, note) = alice.try_git(&repo, &args);
    assert!(ok);
    assert!(note.contains("removed the signature"), "{note}");
    assert_safe(&alice, &repo, &author(&alice));
}

#[test]
fn a_time_that_cant_be_hidden_is_reported() {
    let (alice, repo, _) = shared(&Network::new());
    // Something else is changing the branch at that moment.
    let hook = repo.join(".git/hooks/reference-transaction");
    let script =
        "#!/bin/sh\n[ \"$1\" = committed ] && [ -e ../lock ] && touch .git/HEAD.lock\nexit 0\n";
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(alice.home.path().join("lock"), "").unwrap();
    let commit = ["commit", "--allow-empty", "--message=new"];
    let (ok, _, error) = alice.try_git(&repo, &commit);
    assert!(ok, "{error}");
    assert!(
        error.contains("the time of this commit isn't hidden"),
        "{error}"
    );
    // Following the advice works.
    assert!(error.contains("git commit --amend --no-edit"), "{error}");
    fs::remove_file(alice.home.path().join("lock")).unwrap();
    fs::remove_file(repo.join(".git/HEAD.lock")).unwrap();
    let amend = ["commit", "--amend", "--no-edit", "--allow-empty"];
    alice.git(&repo, &amend);
    assert_safe(&alice, &repo, &author(&alice));
}

#[test]
fn a_clone_that_cant_be_protected_is_deleted() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = Node::without_identity(&network);
    fs::create_dir_all(bob.data_dir()).unwrap();
    fs::write(bob.data_dir().join("git"), "in the way").unwrap();
    let args = ["clone", &url, "copy"];
    let (ok, _, error) = bob.try_git(bob.home.path(), &args);
    assert!(!ok);
    assert!(error.contains("error: can't write to "), "{error}");
    assert!(!bob.home.path().join("copy").exists());
}

#[test]
fn listing_or_fetching_doesnt_change_other_repos() {
    let network = Network::new();
    let (_alice, _, url) = shared(&network);
    let bob = Node::new(&network);
    let repo = bob.repo("repo");
    let settings = || fs::read(repo.join(".git/config")).unwrap();
    let before = settings();
    bob.git(&repo, &["ls-remote", &url]);
    bob.git(&repo, &["fetch", &url, "main"]);
    assert_eq!(settings(), before);
}
