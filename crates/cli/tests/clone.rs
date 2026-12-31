//! Clones repos between nodes with real daemons, the real `git` and no Tor.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Network, Node, url};

/// Like `Node::repo`, but with a merge, an annotated tag, and enough files that
/// don't compress to need several chunks.
fn filled_repo(node: &Node, name: &str) -> PathBuf {
    fill(node, node.repo(name))
}

fn fill(node: &Node, dir: PathBuf) -> PathBuf {
    let mut number = 1u64;
    let noise = std::iter::repeat_with(|| {
        number = number
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        number.to_be_bytes()[0]
    });
    fs::create_dir(dir.join("folder")).unwrap();
    fs::write(
        dir.join("folder/noise"),
        noise.take(700_000).collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(dir.join("read me"), "Hello\n").unwrap();
    node.git(&dir, &["switch", "--quiet", "--create", "merged"]);
    node.git(&dir, &["add", "."]);
    node.git(&dir, &["commit", "--message=files"]);
    node.git(&dir, &["switch", "main"]);
    node.git(&dir, &["commit", "--allow-empty", "--message=other"]);
    node.git(&dir, &["merge", "--no-ff", "merged"]);
    node.git(&dir, &["branch", "--delete", "merged"]);
    node.git(&dir, &["tag", "--annotate", "v3", "--message=third"]);
    dir
}

/// Clones into the folder `copy`, which must succeed. Returns that folder and
/// what git printed to stderr.
fn clone(node: &Node, url: &str, options: &[&str]) -> (PathBuf, String) {
    let args = [&["clone"], options, &[url, "copy"]].concat();
    let (ok, output, error) = node.try_git(node.home.path(), &args);
    assert!(ok, "{error}");
    assert_eq!(output, "");
    (node.home.path().join("copy"), error)
}

fn assert_cant_clone(node: &Node, url: &str, reason: &str) {
    let (ok, _, error) = node.try_git(node.home.path(), &["clone", url, "copy"]);
    assert!(!ok);
    assert!(error.contains(&format!("error: {reason}")), "{error}");
    assert!(!node.home.path().join("copy").exists());
}

/// Checks that a clone has these branches and tags, with the same history as in
/// the repo that it came from, and no problems.
fn assert_same(
    (alice, repo): (&Node, &Path),
    (bob, copy): (&Node, &Path),
    branches: &[&str],
    tags: &[&str],
) {
    let head = format!("  origin/HEAD -> origin/{}\n", branches[0]);
    let mut sorted = branches.to_owned();
    sorted.sort_unstable();
    let listed: String = sorted.iter().map(|b| format!("  origin/{b}\n")).collect();
    assert_eq!(bob.git(copy, &["branch", "--remotes"]), head + &listed);
    let listed: String = tags.iter().map(|tag| format!("{tag}\n")).collect();
    assert_eq!(bob.git(copy, &["tag"]), listed);
    let current = bob.git(copy, &["branch", "--show-current"]);
    assert_eq!(current.trim(), branches[0]);

    for branch in branches {
        let log =
            |node: &Node, dir, name: &str| node.git(dir, &["log", "--format=raw", "--stat", name]);
        let copied = log(bob, copy, &format!("origin/{branch}"));
        assert_eq!(copied, log(alice, repo, branch), "{branch}");
    }
    for tag in tags {
        let hash = |node: &Node, dir| node.git(dir, &["rev-parse", tag]);
        assert_eq!(hash(bob, copy), hash(alice, repo), "{tag}");
    }
    let (ok, output, error) = bob.try_git(copy, &["fsck", "--full", "--strict"]);
    assert!(ok, "{error}");
    assert_eq!((output.as_str(), error.as_str()), ("", ""));
    assert_eq!(bob.git(copy, &["status", "--porcelain"]), "");
}

#[test]
fn a_clone_has_exactly_what_was_shared() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = filled_repo(&alice, "repo");
    let output = alice.share(&repo, &[]);

    // Neither an identity nor a running daemon is needed.
    let bob = Node::without_identity(&network);
    assert!(bob.daemons().is_empty());
    let (copy, _) = clone(&bob, url(&output), &[]);
    assert_same((&alice, &repo), (&bob, &copy), &["main"], &["v1", "v3"]);
    assert_eq!(bob.daemons().len(), 1);
    let read = |dir: &Path| fs::read(dir.join("folder/noise")).unwrap();
    assert!(read(&copy) == read(&repo));
    let remote = bob.git(&copy, &["remote", "get-url", "origin"]);
    assert_eq!(remote.trim(), url(&output));

    // Nobody can find out what else is in the founder's repo.
    let unshared = alice.git(&repo, &["rev-parse", "side"]);
    let (has_it, _, _) = bob.try_git(&copy, &["cat-file", "-e", unshared.trim()]);
    assert!(!has_it);
    // Bob has nothing new to get.
    assert_eq!(bob.git(&copy, &["fetch"]), "");
}

#[test]
fn a_clone_has_every_branch_and_the_founders_current_one_is_checked_out() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let repo = filled_repo(&alice, "repo");
    alice.git(&repo, &["switch", "side"]);
    let output = alice.share(&repo, &["--all"]);
    // Only what was current then matters.
    alice.git(&repo, &["switch", "main"]);
    let (copy, _) = clone(&bob, url(&output), &[]);
    let tags = ["v1", "v2", "v3"];
    assert_same((&alice, &repo), (&bob, &copy), &["side", "main"], &tags);
}

#[test]
fn repos_with_sha256_hashes_can_be_cloned() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let repo = alice.repo_with("repo", &["init", "--object-format=sha256"]);
    let repo = fill(&alice, repo);
    let output = alice.share(&repo, &[]);
    let (copy, _) = clone(&bob, url(&output), &[]);
    assert_same((&alice, &repo), (&bob, &copy), &["main"], &["v1", "v3"]);
}

#[test]
fn a_clone_shows_progress_and_then_how_much_was_downloaded() {
    let network = Network::new();
    let alice = Node::new(&network);
    let output = alice.share(&filled_repo(&alice, "repo"), &[]);
    let url = url(&output);
    let reader = || Node::without_identity(&network);

    let bob = reader();
    let (copy, error) = clone(&bob, url, &["--progress"]);
    let last = "Downloading: 100% (3/3 chunks), 70";
    assert!(error.contains(last), "{error}");
    assert!(error.contains(" kB, done."), "{error}");
    // Git would only repeat that.
    assert!(!error.contains("Receiving"), "{error}");
    let summary = |error: &str| {
        let line = error.lines().find(|line| line.starts_with("Downloaded "));
        line.expect(error).to_owned()
    };
    // The files that don't compress are 700 kB.
    let expected = "Downloaded 70";
    assert!(summary(&error).starts_with(expected), "{error}");
    assert!(summary(&error).ends_with(" kB from 1 peer."), "{error}");
    let shares = "This computer now shares the repo too";
    assert!(error.contains(shares), "{error}");

    let (_, error) = clone(&reader(), url, &[]);
    assert!(!error.contains("Downloading"), "{error}");
    assert!(summary(&error).starts_with(expected), "{error}");
    let (_, error) = clone(&reader(), url, &["--quiet"]);
    assert_eq!(error, "");

    // Bob's node still has all of it.
    fs::remove_dir_all(copy).unwrap();
    let (_, error) = clone(&bob, url, &["--progress"]);
    assert!(summary(&error).starts_with("Downloaded nothing"), "{error}");
    assert!(error.contains("Receiving objects: 100%"), "{error}");
    assert!(!error.contains("Downloading"), "{error}");
    assert!(!error.contains(shares), "{error}");

    // The founder's node doesn't need to download anything.
    network.take_down();
    let (_, error) = clone(&alice, url, &[]);
    assert!(summary(&error).starts_with("Downloaded nothing"), "{error}");
}

#[test]
fn a_clone_that_cant_be_made_leaves_no_folder_behind() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let output = alice.share(&filled_repo(&alice, "repo"), &[]);
    let url = url(&output);
    let (bare, _) = url.split_once('?').unwrap();

    let last = &bare[bare.len() - 1..];
    let other = if last == "0" { "1" } else { "0" };
    let changed = url.replacen(&format!("{last}?"), &format!("{other}?"), 1);
    let reason = "couldn't get this repo from a peer: it doesn't have this repo";
    assert_cant_clone(&bob, &changed, reason);
    assert_cant_clone(&bob, bare, "the URL doesn't say where to find this repo");

    alice.stop_daemon();
    assert_cant_clone(&bob, url, "couldn't reach anyone who shares this repo");
    network.take_down();
    assert_cant_clone(&bob, url, "can't connect to the test network");
}

/// The only file of this kind that a node stores.
fn stored_file(node: &Node, extension: &str) -> PathBuf {
    let mut files = Vec::new();
    for repo in fs::read_dir(node.data_dir().join("repos")).unwrap() {
        for file in fs::read_dir(repo.unwrap().path().join("packs")).unwrap() {
            files.push(file.unwrap().path());
        }
    }
    files.retain(|file| file.extension().is_some_and(|found| found == extension));
    assert_eq!(files.len(), 1);
    files.remove(0)
}

#[test]
fn a_damaged_download_is_refused() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let output = alice.share(&filled_repo(&alice, "repo"), &[]);
    let url = url(&output);

    // The first chunk is fine, so git has already begun when this turns up.
    let file = stored_file(&alice, "pack");
    let good = fs::read(&file).unwrap();
    let mut bad = good.clone();
    bad[300_000] ^= 1;
    fs::write(&file, bad).unwrap();
    let reason = "couldn't get this repo from a peer: a chunk doesn't match its manifest";
    assert_cant_clone(&bob, url, reason);
    let damaged = format!("{}", alice.data_dir().join("repos").display());
    assert_cant_clone(&alice, url, &damaged);

    // Part of it is missing.
    fs::write(&file, &good[..300_000]).unwrap();
    assert_cant_clone(&bob, url, "couldn't get this repo from a peer: ");
    fs::write(&file, good).unwrap();
    clone(&bob, url, &[]);
}

#[test]
fn a_repo_that_git_wouldnt_clone_isnt_shared() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = node.repo("repo");
    // An email without its closing bracket.
    let tree = node.git(&repo, &["rev-parse", "main^{tree}"]);
    let commit = format!(
        "tree {}\nauthor A <a@example.com 0 +0000\ncommitter A <a@example.com> 0 +0000\n\nx\n",
        tree.trim()
    );
    fs::write(repo.join("commit"), commit).unwrap();
    let write = ["hash-object", "-t", "commit", "-w", "--literally", "commit"];
    let commit = node.git(&repo, &write);
    node.git(&repo, &["update-ref", "refs/heads/main", commit.trim()]);
    node.assert_refuses(&repo, "git would refuse to clone this repo");
    assert_eq!(node.git(&repo, &["remote"]), "");
}
