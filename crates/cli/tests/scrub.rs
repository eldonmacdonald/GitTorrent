//! Cleans commits and tags with `gittorrent scrub` after a push rejected them, on nodes
//! with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, PASSPHRASE, create_signing_key, git_as, hash, url};

const REAL: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Real Name"),
    ("GIT_AUTHOR_EMAIL", "real@example.com"),
    ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+0530"),
    ("GIT_COMMITTER_NAME", "Real Name"),
    ("GIT_COMMITTER_EMAIL", "real@example.com"),
    ("GIT_COMMITTER_DATE", "2026-01-03T04:05:06-0800"),
];
const NOTHING: &str = "There is nothing to scrub: no unpublished commit or tag here shows more about you than your GitTorrent name.\n";
/// What must not be left in anything that is new.
const SECRETS: [&str; 7] = [
    "Real",
    "real@",
    "+0530",
    "-0800",
    "gpgsig",
    "SIGNATURE",
    "mergetag",
];

/// Alice, and her shared repo. Its first commit has another name and an exact time, which
/// are published.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    create_signing_key(&alice);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    (alice, repo, url)
}

fn try_scrub(node: &Node, dir: &Path) -> (bool, String, String) {
    let program = env!("CARGO_BIN_EXE_gittorrent");
    let output = node.command(program, dir).arg("scrub").output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

#[track_caller]
fn scrub(node: &Node, dir: &Path) -> String {
    let (ok, output, error) = try_scrub(node, dir);
    assert!(ok, "{error}");
    assert_eq!(error, "");
    output
}

/// Everything that a scrub could change by accident.
fn look(node: &Node, repo: &Path) -> [String; 3] {
    [
        &["for-each-ref"][..],
        &["rev-parse", "HEAD"],
        &["status", "--porcelain=v2", "--branch"],
    ]
    .map(|args| node.git(repo, args))
}

/// Checks that a scrub fails with this reason and changes nothing.
#[track_caller]
fn assert_refuses(node: &Node, repo: &Path, reason: &str) {
    let before = look(node, repo);
    let (ok, output, error) = try_scrub(node, repo);
    assert!(!ok, "{output}");
    assert_eq!(output, "");
    assert!(error.contains(reason), "{error}");
    assert_eq!(look(node, repo), before);
}

/// The line that lists a commit.
fn commit_line(old: &str, new: &str, title: &str) -> String {
    format!("  commit {} -> {} ({title})", &old[..12], &new[..12])
}

/// The line that lists a tag.
fn tag_line(name: &str, old: &str, new: &str) -> String {
    format!("  tag {name} ({} -> {})", &old[..12], &new[..12])
}

fn listed(output: &str) -> Vec<&str> {
    output.lines().filter(|l| l.starts_with("  ")).collect()
}

/// Makes a commit that shows everything it can, with a file of the same name.
fn reveal(node: &Node, repo: &Path, title: &str) {
    fs::write(repo.join(title), title).unwrap();
    node.git(repo, &["add", title]);
    let message = format!("--message={title}\n\nMore about it\n\nKey: value");
    git_as(node, repo, &REAL, &["commit", "--quiet", "-S", &message]);
}

#[test]
fn a_rejected_push_works_after_a_scrub() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    let published = hash(&alice, &repo, "main");
    alice.git(&repo, &["switch", "--quiet", "--create", "topic"]);
    reveal(&alice, &repo, "topic");
    git_as(
        &alice,
        &repo,
        &REAL,
        &["tag", "--sign", "signed", "-mone\n\ntwo"],
    );
    // This one shows nothing, but builds on one that does.
    alice.git(&repo, &["commit", "--allow-empty", "--message=clean"]);
    alice.git(&repo, &["tag", "plain"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    reveal(&alice, &repo, "main");
    alice.git(&repo, &["merge", "--no-ff", "signed", "--message=merged"]);
    alice.git(&repo, &["tag", "--annotate", "now", "--message=now"]);
    let outer = ["tag", "--annotate", "outer", "--message=outer", "now"];
    alice.git(&repo, &outer);

    let push = ["push", "--quiet", "origin", "main", "topic", "--tags"];
    let (ok, _, error) = alice.try_git(&repo, &push);
    assert!(!ok);
    assert!(error.contains("run: gittorrent scrub\n"), "{error}");

    let names = [
        "topic~", "topic", "main^1", "main", "signed", "now", "outer", "plain",
    ];
    let hashes = || names.map(|name| hash(&alice, &repo, name));
    let old = hashes();
    let output = scrub(&alice, &repo);
    let new = hashes();
    let lines = listed(&output);
    let titles = ["topic", "clean", "main", "merged"];
    for (index, title) in titles.iter().enumerate() {
        let line = commit_line(&old[index], &new[index], title);
        assert!(lines.contains(&line.as_str()), "{line}: {output}");
    }
    for (index, name) in names.iter().enumerate().skip(titles.len()) {
        let line = tag_line(name, &old[index], &new[index]);
        assert!(lines.contains(&line.as_str()), "{line}: {output}");
    }
    assert_eq!(lines.len(), names.len(), "{output}");

    // Only what shows something about her has changed.
    let author = format!("alice <{}@gittorrent.invalid>", alice.fingerprint());
    for (old, new) in old.iter().zip(&new) {
        assert_ne!(old, new);
        assert_eq!(alice.git(&repo, &["diff", old, new]), "");
        let message = |hash: &str| {
            let raw = alice.git(&repo, &["cat-file", "-p", hash]);
            let (_, message) = raw.split_once("\n\n").unwrap();
            let end = message.find("-----BEGIN").unwrap_or(message.len());
            message[..end].to_owned()
        };
        assert_eq!(message(old), message(new));
        let raw = alice.git(&repo, &["cat-file", "-p", new]);
        for secret in SECRETS {
            assert!(!raw.contains(secret), "{secret}: {raw}");
        }
        assert!(raw.contains(&format!(" {author} ")), "{raw}");
    }
    // It is the midnight before, in UTC.
    let dates = alice.git(&repo, &["log", "-1", "--format=%ad, %cd", "topic~"]);
    let expected = "Thu Jan 1 00:00:00 2026 +0000, Sat Jan 3 00:00:00 2026 +0000\n";
    assert_eq!(dates, expected);
    // Each commit is still in the same place.
    assert_eq!(hash(&alice, &repo, "topic~2"), published);
    assert_eq!(hash(&alice, &repo, "main^2"), new[0]);
    assert_eq!(hash(&alice, &repo, "main~2"), published);
    assert_eq!(hash(&alice, &repo, "outer^{commit}"), new[3]);
    alice.git(&repo, &["fsck", "--strict"]);

    assert_eq!(scrub(&alice, &repo), NOTHING);
    assert_eq!(hashes(), new);
    alice.git(&repo, &push);
    assert_eq!(scrub(&alice, &repo), NOTHING);
    let bob = Node::without_identity(&network);
    bob.git(bob.home.path(), &["clone", "--quiet", &url, "copy"]);
    let copy = bob.home.path().join("copy");
    assert_eq!(hash(&bob, &copy, "main"), new[3]);
    assert_eq!(hash(&bob, &copy, "origin/topic"), new[1]);
    for (name, new) in names.iter().zip(&new).skip(4) {
        assert_eq!(hash(&bob, &copy, name), *new);
    }
}

#[test]
fn published_commits_and_tags_keep_their_hashes() {
    let network = Network::new();
    let alice = Node::new(&network);
    create_signing_key(&alice);
    let repo = alice.repo("repo");
    for branch in ["main", "side"] {
        alice.git(&repo, &["switch", "--quiet", branch]);
        reveal(&alice, &repo, branch);
    }
    git_as(&alice, &repo, &REAL, &["tag", "--sign", "old", "-mold"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    alice.share(&repo, &["--all"]);
    assert_eq!(scrub(&alice, &repo), NOTHING);

    // These were published once, but aren't in the official state any more.
    let delete = ["push", "--quiet", "origin", "--delete", "side", "old", "v2"];
    alice.git(&repo, &delete);
    let names = ["main", "side", "old", "v1", "v2"];
    let hashes = || names.map(|name| hash(&alice, &repo, name));
    let before = hashes();
    assert_eq!(scrub(&alice, &repo), NOTHING);
    assert_eq!(hashes(), before);

    // Only what is on top of them changes.
    alice.git(&repo, &["switch", "--quiet", "side"]);
    reveal(&alice, &repo, "new");
    git_as(
        &alice,
        &repo,
        &REAL,
        &["tag", "--annotate", "on-old", "-mm", "main"],
    );
    let old = ["side", "on-old"].map(|name| hash(&alice, &repo, name));
    let output = scrub(&alice, &repo);
    let new = ["side", "on-old"].map(|name| hash(&alice, &repo, name));
    let expected = [
        commit_line(&old[0], &new[0], "new"),
        tag_line("on-old", &old[1], &new[1]),
    ];
    assert_eq!(listed(&output), expected);
    assert_eq!(hash(&alice, &repo, "side~"), before[1]);
    assert_eq!(hash(&alice, &repo, "on-old^{commit}"), before[0]);
    alice.git(
        &repo,
        &["push", "--quiet", "origin", "side", "old", "on-old"],
    );

    // The clone doesn't have the newest commits, but its node does.
    let url = alice.git(&repo, &["remote", "get-url", "origin"]);
    let clone = ["clone", "--quiet", "--branch=side", url.trim(), "other"];
    alice.git(alice.home.path(), &clone);
    let other = alice.home.path().join("other");
    reveal(&alice, &other, "other");
    let old = hash(&alice, &other, "side");
    alice.git(&repo, &["commit", "--allow-empty", "--message=newer"]);
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    let output = scrub(&alice, &other);
    let line = commit_line(&old, &hash(&alice, &other, "side"), "other");
    assert_eq!(listed(&output), [line]);
}

#[test]
fn uncommitted_changes_stay_as_they_are() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    for file in ["staged", "unstaged", "both", "deleted"] {
        reveal(&alice, &repo, file);
    }
    fs::write(repo.join("stashed"), "stashed").unwrap();
    alice.git(&repo, &["add", "stashed"]);
    alice.git(&repo, &["stash", "--quiet"]);
    for (file, add) in [("staged", true), ("both", true), ("both", false)] {
        fs::write(repo.join(file), format!("changed {add}")).unwrap();
        if add {
            alice.git(&repo, &["add", file]);
        }
    }
    fs::write(repo.join("unstaged"), "changed").unwrap();
    fs::write(repo.join("untracked"), "new").unwrap();
    alice.git(&repo, &["rm", "--quiet", "deleted"]);

    let look = || {
        let show = [
            &["status", "--porcelain"][..],
            &["diff"],
            &["diff", "--cached"],
            &["ls-files", "--stage"],
            &["stash", "list"],
            &["branch", "--show-current"],
        ];
        let shown = show.map(|args| alice.git(&repo, args));
        let mut files: Vec<_> = fs::read_dir(&repo)
            .unwrap()
            .map(|file| file.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| {
                let changed = fs::metadata(&path).unwrap().modified().unwrap();
                (fs::read(&path).unwrap(), changed, path)
            })
            .collect();
        files.sort();
        (shown, files)
    };
    let before = look();
    assert_eq!(before.0[0].lines().count(), 5, "{}", before.0[0]);
    let old = hash(&alice, &repo, "main");
    assert_eq!(listed(&scrub(&alice, &repo)).len(), 4);
    assert_ne!(hash(&alice, &repo, "main"), old);
    assert!(look() == before);
    // The old one can still be found.
    assert_eq!(hash(&alice, &repo, "main@{1}"), old);

    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    alice.git(&repo, &["reset", "--quiet", "--hard"]);
    alice.git(&repo, &["stash", "pop", "--quiet"]);
    assert_eq!(fs::read(repo.join("stashed")).unwrap(), b"stashed");
}

#[test]
fn a_scrub_covers_every_branch_worktree_and_detached_head() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    // The commits on `side` are clean.
    alice.git(&repo, &["branch", "revealing"]);
    let worktree = alice.home.path().join("worktree");
    let add = ["worktree", "add", "--quiet", worktree.to_str().unwrap()];
    alice.git(&repo, &[&add[..], &["revealing"]].concat());
    reveal(&alice, &worktree, "file");
    alice.git(&repo, &["switch", "--quiet", "--detach"]);
    reveal(&alice, &repo, "detached");
    let side = hash(&alice, &repo, "side");
    let main = hash(&alice, &repo, "main");

    let subfolder = repo.join("folder");
    fs::create_dir(&subfolder).unwrap();
    let output = scrub(&alice, &subfolder);
    assert_eq!(listed(&output).len(), 2, "{output}");
    assert_eq!(hash(&alice, &repo, "side"), side);
    assert_eq!(hash(&alice, &repo, "main"), main);
    assert_eq!(alice.git(&repo, &["branch", "--show-current"]), "");
    for dir in [&repo, &worktree] {
        assert_eq!(alice.git(dir, &["status", "--porcelain"]), "");
        let commit = alice.git(dir, &["cat-file", "commit", "HEAD"]);
        assert!(!commit.contains("Real"), "{commit}");
    }
    let push = [
        "push",
        "--quiet",
        "origin",
        "revealing",
        "HEAD:refs/heads/x",
    ];
    alice.git(&repo, &push);
}

#[test]
fn commits_from_before_the_identity_can_be_scrubbed() {
    let network = Network::new();
    let alice = Node::without_identity(&network);
    alice.create_identity_as("Alice B");
    alice.unlock();
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    let url = url(&alice.share(&repo, &[])).to_owned();
    let laptop = Node::without_identity(&network);
    laptop.git(laptop.home.path(), &["clone", "--quiet", &url, "copy"]);
    let copy = laptop.home.path().join("copy");
    laptop.git(&copy, &["commit", "--allow-empty", "--message=new"]);
    assert_refuses(&laptop, &copy, "gittorrent identity create");

    let backup = laptop.home.path().join("backup");
    let backup = backup.to_str().unwrap();
    let (ok, _, error) = alice.gittorrent(&["identity", "export", backup], "");
    assert!(ok, "{error}");
    let input = format!("{PASSPHRASE}\n");
    let (ok, _, error) = laptop.gittorrent(&["identity", "import", backup], &input);
    assert!(ok, "{error}");
    // This needs no passphrase.
    let old = hash(&laptop, &copy, "main");
    let output = scrub(&laptop, &copy);
    let new = hash(&laptop, &copy, "main");
    assert_eq!(new.len(), 64);
    assert_eq!(listed(&output), [commit_line(&old, &new, "new")]);
    laptop.unlock();
    laptop.git(&copy, &["push", "--quiet", "origin", "main"]);
}

#[test]
fn a_scrub_refuses_when_it_could_do_harm() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    assert_refuses_outside_a_repo(&alice);
    // It could be the history of any other project.
    let other = alice.repo("other");
    assert_refuses(&alice, &other, "run: gittorrent init");
    alice.git(
        &other,
        &["remote", "add", "origin", "https://example.com/x"],
    );
    assert_refuses(&alice, &other, "run: gittorrent init");

    // Nobody knows yet what is published there.
    let bob = Node::new(&network);
    let copy = bob.repo("copy");
    bob.git(&copy, &["remote", "add", "there", &url]);
    assert_refuses(&bob, &copy, "run: git fetch there\n");

    // The rebase would go on from the old commits.
    reveal(&alice, &repo, "one");
    let stop = [
        "-c",
        "sequence.editor=echo break >",
        "rebase",
        "--interactive",
    ];
    alice.git(&repo, &[&stop[..], &["HEAD~"]].concat());
    assert_refuses(&alice, &repo, "git rebase or git am has stopped halfway");
    alice.git(&repo, &["rebase", "--abort"]);
    assert_eq!(listed(&scrub(&alice, &repo)).len(), 1);
}

fn assert_refuses_outside_a_repo(node: &Node) {
    let (ok, _, error) = try_scrub(node, node.home.path());
    assert!(!ok);
    assert!(error.contains("this folder isn't in a git repo"), "{error}");
}

#[test]
fn an_incomplete_node_changes_nothing_that_may_be_published() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    alice.git(&repo, &["switch", "--quiet", "side"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=exact"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    let url = url(&alice.share(&repo, &["--all"])).to_owned();
    let bob = Node::new(&network);
    bob.git(bob.home.path(), &["clone", "--quiet", &url, "copy"]);
    let copy = bob.home.path().join("copy");
    bob.git(&copy, &["branch", "old", "origin/side~"]);
    bob.git(&copy, &["branch", "side", "origin/side"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    alice.git(
        &repo,
        &["push", "--quiet", "origin", "--delete", "side", "v2"],
    );
    bob.git(&copy, &["fetch", "--quiet"]);
    let side = hash(&bob, &copy, "side");

    // As if the user had copied only the git repo to this computer.
    bob.stop_daemon();
    fs::remove_dir_all(bob.data_dir().join("repos")).unwrap();
    assert_refuses(&bob, &copy, "run: git fetch origin\n");
    bob.git(&copy, &["fetch", "--quiet"]);
    assert_eq!(scrub(&bob, &copy), NOTHING);
    assert_eq!(hash(&bob, &copy, "side"), side);
}
