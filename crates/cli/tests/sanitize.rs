//! Pushes commits and tags that show who made them or when, to nodes with real daemons,
//! the real `git` and no Tor. None of that may be published.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, PASSPHRASE, create_signing_key, git_as, hash, url};

const EXACT: &str = "2026-01-01T12:34:56Z";
const REAL: &str = "Real Name <real@example.com>";

/// The start of a hash that an error shows.
fn short(node: &Node, repo: &Path, name: &str) -> String {
    hash(node, repo, name)[..12].to_owned()
}

/// The title of a commit, the variables and options that git makes it with, and why it is
/// refused.
type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str], String);

/// Alice, and her shared repo. Its first commit has another name and an exact time.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    (alice, repo, url)
}

/// Checks that a push fails and changes nothing, neither here nor for others. Returns
/// what it printed.
#[track_caller]
fn rejected(node: &Node, repo: &Path, push: &[&str]) -> String {
    let look = || {
        [
            &["log", "--all", "--format=raw"][..],
            &["for-each-ref"],
            &["ls-remote", "origin"],
        ]
        .map(|args| node.git(repo, args))
    };
    let before = look();
    let (ok, output, error) = node.try_git(repo, &[&["push"], push].concat());
    assert!(!ok, "{push:?}: {output}{error}");
    assert_eq!(look(), before, "{push:?}");
    error
}

/// The lines of an error that name a commit or tag.
fn named(error: &str) -> Vec<&str> {
    let lines = error.lines();
    lines.filter_map(|line| line.strip_prefix("  ")).collect()
}

#[test]
fn a_push_names_each_revealing_commit_and_the_reason() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    create_signing_key(&alice);
    let name = |name| [("GIT_AUTHOR_NAME", name)];
    let both = [
        ("GIT_AUTHOR_NAME", "Real Name"),
        ("GIT_AUTHOR_EMAIL", "real@example.com"),
        ("GIT_COMMITTER_NAME", "Real Name"),
        ("GIT_COMMITTER_EMAIL", "real@example.com"),
        ("GIT_AUTHOR_DATE", "2026-01-01T12:34:56+0530"),
    ];
    let email = format!("{}@gittorrent.invalid", alice.fingerprint());
    let other = |name: &str| format!("another name or email: {name} <{email}>");
    let cases: [Case; 9] = [
        ("name", &name("Real"), &[], other("Real")),
        // Those of someone without an identity.
        ("placeholder", &name("anonymous"), &[], other("anonymous")),
        (
            "email",
            &[("GIT_COMMITTER_EMAIL", "real@example.com")],
            &[],
            "another name or email: alice <real@example.com>".to_owned(),
        ),
        (
            "author time",
            &[("GIT_AUTHOR_DATE", EXACT)],
            &[],
            "an exact time".to_owned(),
        ),
        (
            "committer time",
            &[("GIT_COMMITTER_DATE", EXACT)],
            &[],
            "an exact time".to_owned(),
        ),
        (
            "timezone",
            &[("GIT_AUTHOR_DATE", "2026-01-01T05:30:00+0530")],
            &[],
            "the timezone +0530".to_owned(),
        ),
        ("signature", &[], &["-S"], "a signature".to_owned()),
        (
            "all",
            &both,
            &["-S"],
            format!(
                "another name or email: {REAL}, an exact time, the timezone +0530, a signature"
            ),
        ),
        (
            "midnight elsewhere",
            &[("GIT_AUTHOR_DATE", "2026-01-01T00:00:00+0530")],
            &[],
            "an exact time, the timezone +0530".to_owned(),
        ),
    ];
    for (title, variables, options, reason) in &cases {
        let message = format!("--message={title}");
        let commit = ["commit", "--allow-empty", &message];
        git_as(&alice, &repo, variables, &[&commit, *options].concat());
        let error = rejected(&alice, &repo, &["origin", "main"]);
        let commit = short(&alice, &repo, "HEAD");
        let expected = format!("commit {commit} ({title}): {reason}");
        assert_eq!(named(&error), [expected], "{error}");
        assert!(error.contains("run: gittorrent scrub\n"), "{error}");
        assert!(!error.contains("git fetch"), "{error}");
        // A dry run says so too, and --force makes no difference.
        for option in ["--dry-run", "--force", "--atomic"] {
            let again = rejected(&alice, &repo, &[option, "origin", "main"]);
            assert_eq!(named(&again), named(&error));
        }
        alice.git(&repo, &["reset", "--quiet", "--hard", "HEAD~"]);
    }

    // All of them are named, the oldest first, also below a clean one.
    for (title, variables, options, _) in &cases {
        let message = format!("--message={title}");
        let commit = ["commit", "--allow-empty", &message];
        git_as(&alice, &repo, variables, &[&commit, *options].concat());
    }
    alice.git(&repo, &["commit", "--allow-empty", "--message=clean"]);
    let error = rejected(&alice, &repo, &["origin", "main"]);
    let lines = named(&error);
    assert_eq!(lines.len(), cases.len(), "{error}");
    for (line, (title, _, _, reason)) in lines.iter().zip(&cases) {
        assert!(line.ends_with(&format!(" ({title}): {reason}")), "{line}");
    }
}

#[test]
fn a_push_names_each_revealing_tag_and_the_reason() {
    let network = Network::new();
    let (alice, repo, url) = shared(&network);
    create_signing_key(&alice);
    // This one is new too, but clean.
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    let real = [
        ("GIT_COMMITTER_NAME", "Real Name"),
        ("GIT_COMMITTER_EMAIL", "real@example.com"),
    ];
    // An ordinary one always has an exact time.
    alice.git(&repo, &["tag", "--annotate", "now", "--message=now"]);
    let annotate = ["tag", "--message=m", "--annotate"];
    git_as(&alice, &repo, &real, &[&annotate[..], &["name"]].concat());
    let sign = ["tag", "--message=m", "--sign"];
    git_as(&alice, &repo, &[], &[&sign[..], &["signed"]].concat());
    // The tag inside of this one is published with it.
    git_as(
        &alice,
        &repo,
        &[],
        &[&annotate[..], &["outer", "name"]].concat(),
    );
    let name = format!(
        "tag name ({}): another name or email: {REAL}",
        short(&alice, &repo, "name")
    );
    for (tag, expected) in [
        (
            "now",
            format!(
                "tag now ({}): an exact time, the timezone +0530",
                short(&alice, &repo, "now")
            ),
        ),
        ("name", name.clone()),
        (
            "signed",
            format!(
                "tag signed ({}): a signature",
                short(&alice, &repo, "signed")
            ),
        ),
        ("outer", name),
    ] {
        // Nothing is published if only one of them is revealing.
        for push in [&["origin", tag][..], &["origin", "main", tag]] {
            let error = rejected(&alice, &repo, push);
            assert_eq!(named(&error), [expected.as_str()], "{error}");
        }
    }

    // A tag that shows nothing works, and one without a message has nothing to show.
    alice.git_cleanly(&repo, &["tag", "--annotate", "clean", "--message=clean"]);
    alice.git(&repo, &["tag", "plain"]);
    let push = ["push", "--quiet", "origin", "main", "clean", "plain"];
    alice.git(&repo, &push);
    let bob = Node::without_identity(&network);
    bob.git(bob.home.path(), &["clone", "--quiet", &url, "copy"]);
    let copy = bob.home.path().join("copy");
    assert_eq!(bob.git(&copy, &["tag"]), "clean\nplain\nv1\n");
}

#[test]
fn what_a_merge_of_a_signed_tag_hides_is_found() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    create_signing_key(&alice);
    alice.git(&repo, &["switch", "--quiet", "--create", "topic"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=topic"]);
    let real = [
        ("GIT_COMMITTER_NAME", "Real Name"),
        ("GIT_COMMITTER_EMAIL", "real@example.com"),
        ("GIT_COMMITTER_DATE", EXACT),
    ];
    git_as(&alice, &repo, &real, &["tag", "--sign", "signed", "-mm"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    alice.git(&repo, &["merge", "--no-ff", "signed", "--message=Merged"]);

    // An ordinary log doesn't show it.
    let log = alice.git(&repo, &["log", "-1", "--format=fuller"]);
    assert!(!log.contains("Real Name"), "{log}");
    let raw = alice.git(&repo, &["cat-file", "commit", "HEAD"]);
    assert!(raw.contains(&format!("\n tagger {REAL} ")), "{raw}");
    let error = rejected(&alice, &repo, &["origin", "main"]);
    let merge = short(&alice, &repo, "HEAD");
    let expected = format!("commit {merge} (Merged): the signed tag that was merged");
    assert_eq!(named(&error), [expected], "{error}");

    // Merging the branch instead of the tag works.
    alice.git(&repo, &["reset", "--quiet", "--hard", "HEAD~"]);
    alice.git(&repo, &["merge", "--no-ff", "topic", "--message=Merged"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
}

/// A repo that was shared as it is, with exact times and other names in everything but
/// the commit on `side`, which has none.
fn shared_with_history(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    alice.git(&repo, &["switch", "--quiet", "side"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=exact"]);
    alice.git(&repo, &["tag", "--annotate", "old", "--message=old"]);
    alice.git(&repo, &["switch", "--quiet", "main"]);
    let url = url(&alice.share(&repo, &["--all"])).to_owned();
    (alice, repo, url)
}

#[test]
fn what_is_already_published_is_exempt() {
    let network = Network::new();
    let (alice, repo, url) = shared_with_history(&network);
    let before = hash(&alice, &repo, "main");
    alice.git(&repo, &["commit", "--allow-empty", "--message=clean"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    assert_eq!(hash(&alice, &repo, "main~"), before);
    // A merge brings the history of `side` to `main`.
    alice.git(&repo, &["merge", "--quiet", "--no-edit", "side"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    // New names for what is there already.
    let names = ["side:refs/heads/again", "old:refs/tags/again"];
    alice.git(
        &repo,
        &[&["push", "--quiet", "origin"], &names[..]].concat(),
    );

    // Something can also come back after it was deleted or replaced.
    alice.git(&repo, &["switch", "--quiet", "--orphan", "new"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
    let replace = ["push", "--quiet", "--force", "origin", "new:main"];
    alice.git(&repo, &replace);
    let delete = ["push", "--quiet", "origin", "--delete"];
    // Both a branch and a tag have this name.
    alice.git(&repo, &["push", "--quiet", "origin", ":refs/tags/again"]);
    alice.git(
        &repo,
        &[
            &delete[..],
            &["refs/heads/again", "side", "old", "v2", "v1"],
        ]
        .concat(),
    );
    let listed = alice.git(&repo, &["ls-remote", "origin", "refs/*"]);
    assert_eq!(listed.lines().count(), 1, "{listed}");
    alice.git(&repo, &["push", "--quiet", "origin", "side", "old", "v1"]);

    // A clone that doesn't have the newest commits doesn't know what was published.
    alice.git(alice.home.path(), &["clone", "--quiet", &url, "other"]);
    let other = alice.home.path().join("other");
    alice.git(&other, &["switch", "--quiet", "side"]);
    alice.git(&other, &["commit", "--allow-empty", "--message=other"]);
    alice.git(&repo, &["switch", "--quiet", "side"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=newer"]);
    alice.git(&repo, &["push", "--quiet", "origin", "side"]);
    alice.git(
        &repo,
        &["push", "--quiet", "origin", "--delete", "old", "v1"],
    );
    alice.git(&other, &["push", "--quiet", "origin", "side:third"]);

    // But a new one on top of all that is not.
    let commit = ["commit", "--allow-empty", "--message=revealing"];
    git_as(&alice, &repo, &[("GIT_AUTHOR_NAME", "Real")], &commit);
    let error = rejected(&alice, &repo, &["origin", "side"]);
    assert_eq!(named(&error).len(), 1, "{error}");
    assert!(error.contains("(revealing): another name"), "{error}");
}

#[test]
fn an_incomplete_node_says_that_a_commit_may_be_published_already() {
    let network = Network::new();
    let (alice, repo, url) = shared_with_history(&network);
    let laptop = Node::without_identity(&network);
    let backup = laptop.home.path().join("backup");
    let backup = backup.to_str().unwrap();
    let export = ["identity", "export", backup];
    let (ok, _, error) = alice.gittorrent(&export, "");
    assert!(ok, "{error}");
    let import = ["identity", "import", backup];
    let (ok, _, error) = laptop.gittorrent(&import, &format!("{PASSPHRASE}\n"));
    assert!(ok, "{error}");
    laptop.unlock();
    laptop.git(laptop.home.path(), &["clone", "--quiet", &url, "copy"]);
    let copy = laptop.home.path().join("copy");
    let delete = ["push", "--quiet", "origin", "--delete", "side", "old", "v2"];
    alice.git(&repo, &delete);

    // As if the user had copied only the git repo to this computer.
    laptop.stop_daemon();
    fs::remove_dir_all(laptop.data_dir().join("repos")).unwrap();
    laptop.unlock();
    let push = ["origin", "origin/side:refs/heads/side"];
    let error = rejected(&laptop, &copy, &push);
    assert_eq!(named(&error).len(), 1, "{error}");
    let advice = "may already be published. To find out, run: git fetch\n";
    assert!(error.contains(advice), "{error}");
    laptop.git(&copy, &["fetch", "--quiet"]);
    laptop.git(&copy, &[&["push", "--quiet"], &push[..]].concat());
}

#[test]
fn only_branches_and_tags_are_published() {
    let network = Network::new();
    let (alice, repo, _) = shared(&network);
    fs::write(repo.join("file"), "secret").unwrap();
    alice.git(&repo, &["add", "file"]);
    alice.git(&repo, &["stash"]);
    alice.git(&repo, &["notes", "add", "--message=note"]);
    alice.git(&repo, &["update-ref", "refs/original/main", "main"]);
    let reason = "(only branches and tags can be published)";
    for name in [
        "refs/stash",
        "refs/notes/commits",
        "refs/original/main",
        "main:refs/other/main",
    ] {
        for option in ["--quiet", "--force"] {
            let error = rejected(&alice, &repo, &[option, "origin", name]);
            assert!(error.contains(reason), "{name}: {error}");
        }
    }
    let error = rejected(&alice, &repo, &["--dry-run", "--mirror", "origin"]);
    for name in ["refs/notes/commits", "refs/original/main"] {
        let line = error.lines().find(|line| line.contains(name));
        assert!(line.expect(&error).contains(reason), "{error}");
    }
    // Under the name of a branch, it is a commit like any other.
    let error = rejected(&alice, &repo, &["origin", "stash@{0}:refs/heads/x"]);
    assert!(error.contains("(WIP on main: "), "{error}");
    assert!(error.contains("an exact time"), "{error}");
}
