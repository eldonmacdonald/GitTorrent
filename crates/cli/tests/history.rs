//! Shares repos that already have a history, on nodes with real daemons, the real `git` and
//! no Tor. `init` has to say whom that names, and let the user choose what to publish.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{
    Network, Node, PASSPHRASE, assert_times_are_hidden, create_signing_key, git_as, hash, url,
};

const QUESTION: &str = "Type squash, scrub or publish: ";
const REFUSED: &str = "error: nothing was shared, because you chose neither";
/// Everyone in `history`, as `init` lists them.
const PEOPLE: [&str; 6] = [
    "Author <author@example.com> (author)",
    "Committer <committer@example.com> (committer)",
    "First <first@example.com> (author, committer)",
    "Hidden <hidden@example.com> (tagger)",
    "Side <side@example.com> (author, committer)",
    "Tagger <tagger@example.com> (tagger)",
];

/// What makes git use one name for the author and another one for the committer or tagger.
fn by<'a>(author: [&'a str; 2], committer: [&'a str; 2]) -> [(&'a str, &'a str); 6] {
    [
        ("GIT_AUTHOR_NAME", author[0]),
        ("GIT_AUTHOR_EMAIL", author[1]),
        ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+0530"),
        ("GIT_COMMITTER_NAME", committer[0]),
        ("GIT_COMMITTER_EMAIL", committer[1]),
        ("GIT_COMMITTER_DATE", "2026-01-03T04:05:06-0800"),
    ]
}

/// Creates a repo with the branches `main` and `side`, and the tags `v1` on `main` and
/// `plain` on `side`. Its people are those above. `main` has a merge of a signed tag.
fn history(node: &Node, name: &str) -> PathBuf {
    create_signing_key_once(node);
    let repo = node.home.path().join(name);
    fs::create_dir(&repo).unwrap();
    node.git(&repo, &["init", "--quiet"]);
    let write = |name: &str, contents: &str| {
        fs::write(repo.join(name), contents).unwrap();
        node.git(&repo, &["add", name]);
    };
    let first = ["First", "first@example.com"];
    let first = by(first, first);
    write("file", "one\n");
    write("secret", "call real@example.org\n");
    git_as(
        node,
        &repo,
        &first,
        &["commit", "--quiet", "-S", "--message=one"],
    );
    node.git(&repo, &["rm", "--quiet", "secret"]);
    let two = by(
        ["Author", "author@example.com"],
        ["Committer", "committer@example.com"],
    );
    let message = "--message=two\n\nReviewed-by: Someone <someone@example.net>";
    git_as(node, &repo, &two, &["commit", "--quiet", message]);

    node.git(&repo, &["switch", "--quiet", "--create", "topic"]);
    write("topic", "topic\n");
    git_as(
        node,
        &repo,
        &first,
        &["commit", "--quiet", "--message=topic"],
    );
    let hidden = by(["", ""], ["Hidden", "hidden@example.com"]);
    git_as(
        node,
        &repo,
        &hidden,
        &["tag", "--sign", "gone", "--message=x"],
    );
    node.git(&repo, &["switch", "--quiet", "main"]);
    let merge = ["merge", "--quiet", "--no-ff", "--message=merged", "gone"];
    git_as(node, &repo, &first, &merge);
    node.git(&repo, &["tag", "--delete", "gone"]);
    node.git(&repo, &["branch", "--quiet", "--delete", "topic"]);
    let tagger = by(["", ""], ["Tagger", "tagger@example.com"]);
    git_as(
        node,
        &repo,
        &tagger,
        &["tag", "--annotate", "v1", "--message=v1"],
    );

    node.git(&repo, &["switch", "--quiet", "--create", "side"]);
    write("side", "side\n");
    let side = ["Side", "side@example.com"];
    git_as(
        node,
        &repo,
        &by(side, side),
        &["commit", "--quiet", "--message=side"],
    );
    node.git(&repo, &["tag", "plain"]);
    node.git(&repo, &["switch", "--quiet", "main"]);
    repo
}

fn create_signing_key_once(node: &Node) {
    if !node.home.path().join("key").exists() {
        create_signing_key(node);
    }
}

/// The branches and tags, each with its hash.
fn refs(node: &Node, repo: &Path) -> String {
    let format = "--format=%(objectname) %(refname)";
    node.git(repo, &["for-each-ref", format, "refs/heads", "refs/tags"])
}

/// What `init` kept of the original history, each with its hash.
fn kept(node: &Node, repo: &Path) -> String {
    let format = "--format=%(objectname) %(refname)";
    node.git(repo, &["for-each-ref", format, "refs/gittorrent"])
}

/// Everything that could change by accident.
fn look(node: &Node, repo: &Path) -> [String; 3] {
    [
        &["for-each-ref"][..],
        &["status", "--porcelain=v2", "--branch"],
        &["config", "--local", "--list"],
    ]
    .map(|args| node.git(repo, args))
}

/// The people that `init` listed.
fn listed(asked: &str) -> Vec<&str> {
    let (_, list) = asked.split_once("committers and taggers:\n").expect(asked);
    list.lines()
        .map_while(|line| line.strip_prefix("  "))
        .collect()
}

/// Clones a repo on another node. Returns the clone, and the raw commits and tags in it.
fn clone(node: &Node, output: &str) -> (PathBuf, String) {
    let home = node.home.path();
    let name = format!("copy-{}", fs::read_dir(home).unwrap().count());
    node.git(home, &["clone", "--quiet", url(output), &name]);
    let dir = home.join(name);
    let all = "--batch-all-objects";
    let objects = node.git(
        &dir,
        &["cat-file", all, "--batch-check=%(objecttype) %(objectname)"],
    );
    let mut raw = String::new();
    for line in objects.lines() {
        let (kind, hash) = line.split_once(' ').unwrap();
        if kind == "commit" || kind == "tag" {
            raw += &node.git(&dir, &["cat-file", kind, hash]);
            raw.push('\n');
        }
    }
    (dir, raw)
}

/// Checks that these commits and tags name nobody but alice, and show no time.
#[track_caller]
fn assert_names_only(raw: &str, alice: &Node) {
    for person in PEOPLE {
        let (name, rest) = person.split_once(" <").unwrap();
        let (email, _) = rest.split_once('>').unwrap();
        assert!(!raw.contains(&format!(" {name} <")), "{name}: {raw}");
        assert!(!raw.contains(email), "{email}: {raw}");
    }
    let ours = format!("alice <{}@gittorrent.invalid>", alice.fingerprint());
    for line in raw.lines() {
        for role in ["author ", "committer ", "tagger "] {
            if let Some(person) = line.strip_prefix(role) {
                assert!(person.starts_with(&ours), "{line}");
            }
        }
    }
    for secret in ["gpgsig", "SIGNATURE", "mergetag"] {
        assert!(!raw.contains(secret), "{secret}: {raw}");
    }
    assert_times_are_hidden(raw);
}

/// Checks that the original history is still in alice's repo under the name that `init`
/// printed, that it can't be pushed, and that nobody else has it.
#[track_caller]
fn assert_kept(alice: &Node, repo: &Path, output: &str, before: &str, copy: (&Node, &Path)) {
    let (_, name) = output
        .split_once("What was refs/heads/main is now ")
        .expect(output);
    let (name, _) = name.split_once(". ").unwrap();
    let folder = name.strip_suffix("/heads/main").unwrap();
    assert!(folder.starts_with("refs/gittorrent/original-"), "{folder}");
    assert_eq!(kept(alice, repo).replace(folder, "refs"), before);
    // It is complete.
    alice.git(repo, &["rev-list", "--objects", "--quiet", name]);

    let official = alice.git(repo, &["ls-remote", "origin"]);
    let as_branch = format!("{name}:refs/heads/original");
    let forced = format!("+{name}:refs/heads/main");
    for refs in [name, &as_branch, &forced] {
        let (ok, _, error) = alice.try_git(repo, &["push", "origin", refs]);
        assert!(!ok, "{refs}");
        assert!(error.contains("this is the original history"), "{error}");
    }
    let (ok, _, error) = alice.try_git(repo, &["push", "--mirror", "origin"]);
    assert!(!ok);
    assert!(error.contains("this is the original history"), "{error}");
    assert_eq!(alice.git(repo, &["ls-remote", "origin"]), official);

    let (node, dir) = copy;
    node.git(dir, &["fetch", "--quiet"]);
    for line in before.lines() {
        let (old, _) = line.split_once(' ').unwrap();
        let (ok, _, _) = node.try_git(dir, &["cat-file", "-e", old]);
        assert!(!ok, "{line}");
    }
}

#[test]
fn init_lists_everyone_in_the_history_that_it_would_share() {
    let node = Node::new(&Network::new());
    let repo = history(&node, "repo");
    let (_, _, asked) = node.init_with(&repo, &["--all"], "");
    assert_eq!(listed(&asked), PEOPLE);
    // Without `--all`, `side` isn't shared.
    let (_, _, asked) = node.init_with(&repo, &[], "");
    let without_side: Vec<_> = PEOPLE
        .into_iter()
        .filter(|p| !p.starts_with("Side"))
        .collect();
    assert_eq!(listed(&asked), without_side);

    // The user's own name is marked, because it stays.
    let own = node.home.path().join("own");
    fs::create_dir(&own).unwrap();
    node.git(&own, &["init", "--quiet"]);
    node.git_cleanly(&own, &["commit", "--allow-empty", "--message=clean"]);
    let (ok, _, asked) = node.init_with(&own, &[], "");
    assert!(!ok);
    let ours = format!(
        "alice <{}@gittorrent.invalid> (author, committer), which is your GitTorrent name",
        node.fingerprint()
    );
    assert_eq!(listed(&asked), [ours]);
}

#[test]
fn nothing_is_published_until_the_user_chooses() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = history(&node, "repo");
    let before = look(&node, &repo);
    let addresses = || fs::read_dir(network.dir.path()).unwrap().count();
    // No answer, only Enter, and answers that aren't one of the words.
    for (answers, asked) in [("", 1), ("\n", 2), ("\n\n\n", 4), ("yes\ny\nall\n", 4)] {
        let (ok, output, error) = node.init_with(&repo, &["--all"], answers);
        assert!(!ok, "{answers:?}");
        assert_eq!(output, "");
        assert_eq!(error.matches(QUESTION).count(), asked, "{error}");
        assert!(error.contains(REFUSED), "{error}");
        assert_eq!(node.stored_repos(), 0);
        assert_eq!(addresses(), 0);
        assert_eq!(look(&node, &repo), before);
    }

    // In a terminal, Enter asks again, and the passphrase comes only after the choice.
    node.stop_daemon();
    let answers = [
        (QUESTION, ""),
        (QUESTION, ""),
        (QUESTION, "publish"),
        ("Passphrase of your GitTorrent identity: ", PASSPHRASE),
    ];
    let (ok, shown) = node.in_terminal(&repo, "gittorrent init", &answers);
    assert!(ok, "{shown}");
    assert_eq!(node.stored_repos(), 1);
    // It is shared now, so there is nothing left to choose.
    let (ok, output, error) = node.init_with(&repo, &[], "");
    assert!(ok, "{error}");
    assert!(output.contains("already shared"), "{output}");
    assert!(!error.contains(QUESTION), "{error}");
}

#[test]
fn a_squash_publishes_one_commit_for_each_branch() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = history(&alice, "repo");
    fs::write(repo.join("file"), "uncommitted\n").unwrap();
    fs::write(repo.join("staged"), "staged\n").unwrap();
    alice.git(&repo, &["add", "staged"]);
    let files = || alice.git(&repo, &["status", "--porcelain"]);
    let (before, files_before) = (refs(&alice, &repo), files());

    let (ok, output, error) = alice.init_with(&repo, &["--all"], "squash\n");
    assert!(ok, "{error}");
    let shared: Vec<_> = output
        .lines()
        .filter(|line| line.starts_with("  "))
        .collect();
    assert_eq!(shared, ["  branch main", "  branch side"]);
    assert_eq!(files(), files_before);

    let (copy, raw) = clone(&bob, &output);
    assert_names_only(&raw, &alice);
    assert_eq!(raw.matches("tree ").count(), 2, "{raw}");
    for name in ["origin/main", "origin/side"] {
        assert_eq!(bob.git(&copy, &["rev-list", "--count", name]), "1\n");
    }
    assert_eq!(bob.git(&copy, &["tag"]), "");
    assert_eq!(alice.git(&repo, &["tag"]), "");
    // The files are those of the newest commits. What was deleted before isn't there.
    for name in ["main", "side"] {
        let old = format!("{}^{{tree}}", find(&before, &format!("refs/heads/{name}")));
        let new = format!("origin/{name}^{{tree}}");
        assert_eq!(hash(&bob, &copy, &new), hash(&alice, &repo, &old));
    }
    let secret = hash(
        &alice,
        &repo,
        &format!("{}~2:secret", find(&before, "refs/heads/main")),
    );
    assert!(!bob.try_git(&copy, &["cat-file", "-e", &secret]).0);
    assert_kept(&alice, &repo, &output, &before, (&bob, &copy));

    // Work goes on from there.
    alice.git(&repo, &["commit", "--quiet", "--message=next"]);
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    bob.git(&copy, &["pull", "--quiet"]);
    assert_eq!(
        bob.git(&copy, &["log", "--format=%s"]),
        "next\nInitial commit\n"
    );
}

/// The hash of this branch or tag in what `refs` returned.
fn find<'a>(refs: &'a str, name: &str) -> &'a str {
    let mut lines = refs.lines().filter_map(|line| line.split_once(' '));
    lines.find(|(_, other)| *other == name).expect(refs).0
}

#[test]
fn a_scrub_publishes_the_same_history_without_the_people() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = history(&alice, "repo");
    let before = refs(&alice, &repo);
    let log = |node: &Node, dir: &Path, name: &str| {
        // Everything but the hashes, people and dates.
        node.git(dir, &["log", "--topo-order", "--format=%T %B", name])
    };
    let logs = ["main", "side", "v1", "plain"].map(|name| log(&alice, &repo, name));

    let (ok, output, error) = alice.init_with(&repo, &["--all"], "scrub\n");
    assert!(ok, "{error}");
    let (copy, raw) = clone(&bob, &output);
    assert_names_only(&raw, &alice);
    let after = ["origin/main", "origin/side", "v1", "plain"].map(|name| log(&bob, &copy, name));
    assert_eq!(after, logs);
    assert_eq!(bob.git(&copy, &["tag"]), "plain\nv1\n");
    assert_eq!(hash(&bob, &copy, "v1"), hash(&alice, &repo, "v1"));
    assert_kept(&alice, &repo, &output, &before, (&bob, &copy));
}

#[test]
fn publishing_as_is_keeps_every_hash() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let repo = history(&alice, "repo");
    let before = refs(&alice, &repo);
    let (ok, output, error) = alice.init_with(&repo, &["--all"], "publish\n");
    assert!(ok, "{error}");
    assert!(!output.contains("original"), "{output}");
    assert_eq!(refs(&alice, &repo), before);
    assert_eq!(kept(&alice, &repo), "");
    let (copy, _) = clone(&bob, &output);
    let official = bob.git(
        &copy,
        &["ls-remote", "origin", "refs/heads/*", "refs/tags/*"],
    );
    let official: Vec<_> = official
        .lines()
        .filter(|line| !line.ends_with("^{}"))
        .collect();
    assert_eq!(official.join("\n").replace('\t', " "), before.trim_end());
    let all = ["rev-list", "--all", "--topo-order"];
    let commits = |node: &Node, dir: &Path| {
        let list = node.git(dir, &all);
        let mut list: Vec<_> = list.lines().map(str::to_owned).collect();
        list.sort();
        list
    };
    assert_eq!(commits(&bob, &copy), commits(&alice, &repo));
}

#[test]
fn init_warns_about_identifying_text_in_the_history() {
    let node = Node::new(&Network::new());
    let repo = history(&node, "repo");
    let (_, _, asked) = node.init_with(&repo, &[], "");
    let main = |name: &str| hash(&node, &repo, name)[..12].to_owned();
    let expected = format!(
        "warning: these commits and tags contain text that can show who you are:
  commit {} (one):
    added line secret:1: the email address real@example.org
  commit {} (two):
    message, line 3: the identity trailer Reviewed-by: Someone <someone@example.net>
Choose how to share",
        main("main~2"),
        main("main~1")
    );
    assert!(asked.contains(&expected), "{asked}");

    // Without anything like that, there is no warning.
    let (_, _, asked) = node.init_with(&node.repo("plain"), &[], "");
    assert!(asked.contains(QUESTION), "{asked}");
    assert!(!asked.contains("warning:"), "{asked}");
}

#[test]
fn branches_that_arent_shared_stay_as_they_are() {
    let network = Network::new();
    let node = Node::new(&network);
    for choice in ["squash\n", "scrub\n"] {
        let repo = history(&node, choice.trim_end());
        let before = refs(&node, &repo);
        let (ok, _, error) = node.init_with(&repo, &[], choice);
        assert!(ok, "{error}");
        let after = refs(&node, &repo);
        for name in ["refs/heads/side", "refs/tags/plain"] {
            assert_eq!(find(&after, name), find(&before, name));
        }
        assert_ne!(
            find(&after, "refs/heads/main"),
            find(&before, "refs/heads/main")
        );
        // Pushing one would publish its people after all.
        let (ok, _, error) = node.try_git(&repo, &["push", "origin", "side"]);
        assert!(!ok);
        assert!(error.contains("Side <side@example.com>"), "{error}");
    }
}

#[test]
fn a_clean_history_needs_no_scrub() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = node.home.path().join("repo");
    fs::create_dir(&repo).unwrap();
    node.git(&repo, &["init", "--quiet"]);
    node.git_cleanly(&repo, &["commit", "--allow-empty", "--message=clean"]);
    let before = refs(&node, &repo);
    let (ok, output, error) = node.init_with(&repo, &[], "scrub\n");
    assert!(ok, "{error}");
    assert!(!output.contains("original"), "{output}");
    assert_eq!(refs(&node, &repo), before);
    assert_eq!(kept(&node, &repo), "");
}

#[test]
fn a_failure_after_the_choice_changes_nothing() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = history(&node, "repo");
    let before = look(&node, &repo);
    let assert_fails = |answers: &str, reason: &str| {
        let (ok, output, error) = node.init_with(&repo, &["--all"], answers);
        assert!(!ok);
        assert_eq!(output, "");
        assert!(error.contains(reason), "{error}");
        assert_eq!(node.stored_repos(), 0);
    };
    for choice in ["squash\n", "scrub\n"] {
        // Git makes such a file while it changes a branch, and won't replace it.
        let lock = repo.join(".git/refs/heads/side.lock");
        fs::write(&lock, "").unwrap();
        assert_fails(
            choice,
            "error: nothing was shared, because this repo's branches",
        );
        fs::remove_file(lock).unwrap();
        assert_eq!(look(&node, &repo), before);
    }

    // A rebase would bring the old commits back.
    let edit = [
        "-c",
        "sequence.editor=echo break >",
        "rebase",
        "--interactive",
    ];
    let worktree = node.home.path().join("worktree");
    node.git(
        &repo,
        &[
            "worktree",
            "add",
            "--quiet",
            worktree.to_str().unwrap(),
            "side",
        ],
    );
    node.git(&worktree, &[&edit[..], &["HEAD~"]].concat());
    assert_fails("scrub\n", "git rebase or git am has stopped halfway");
    node.git(&worktree, &["rebase", "--abort"]);
    let (ok, _, error) = node.init_with(&repo, &["--all"], "scrub\n");
    assert!(ok, "{error}");
}

#[test]
fn a_repo_can_be_shared_again_after_a_squash() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = history(&node, "repo");
    let before = refs(&node, &repo);
    let (ok, first, error) = node.init_with(&repo, &["--all"], "squash\n");
    assert!(ok, "{error}");
    let original = kept(&node, &repo);
    node.git(&repo, &["remote", "remove", "origin"]);
    let name = [("GIT_AUTHOR_NAME", "Real")];
    git_as(
        &node,
        &repo,
        &name,
        &["commit", "--allow-empty", "--quiet", "--message=x"],
    );
    // What was kept the first time isn't replaced, or listed as part of the history.
    let (ok, second, asked) = node.init_with(&repo, &["--all"], "squash\n");
    assert!(ok, "{asked}");
    assert!(!asked.contains("first@example.com"), "{asked}");
    assert_ne!(url(&first), url(&second));
    let all = kept(&node, &repo);
    assert!(original.lines().all(|line| all.contains(line)), "{all}");
    assert_eq!(original.lines().count(), before.lines().count());
    assert!(all.lines().count() > original.lines().count(), "{all}");
}

#[test]
fn works_with_longer_hashes() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    for choice in ["squash", "scrub"] {
        let repo = alice.repo_with(choice, &["init", "--object-format=sha256"]);
        let before = refs(&alice, &repo);
        let (ok, output, error) = alice.init_with(&repo, &["--all"], &format!("{choice}\n"));
        assert!(ok, "{error}");
        let (copy, raw) = clone(&bob, &output);
        assert!(!raw.contains("test@example.com"), "{raw}");
        assert_eq!(hash(&bob, &copy, "origin/main").len(), 64);
        let kept = kept(&alice, &repo);
        assert!(kept.contains(find(&before, "refs/heads/main")), "{kept}");
    }
}
