//! Moves an identity to another computer through a backup, with the real programs
//! and no Tor.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{Network, Node, PASSPHRASE, url};

const ASKS_FOR_FILE: &str = "File for the backup, or just press Enter to skip this: ";
const NO_BACKUP: &str = "There is no backup yet. To make one, run: gittorrent identity export";

/// What `gittorrent identity show` prints, which must succeed.
fn show(node: &Node) -> String {
    let (ok, output, error) = node.gittorrent(&["identity", "show"], "");
    assert!(ok, "{error}");
    output
}

fn export(node: &Node, file: &Path) -> (bool, String, String) {
    node.gittorrent(&["identity", "export", file.to_str().unwrap()], "")
}

fn import(node: &Node, file: &Path, passphrase: &str) -> (bool, String, String) {
    let args = ["identity", "import", file.to_str().unwrap()];
    node.gittorrent(&args, &format!("{passphrase}\n"))
}

/// A backup of this node's identity.
fn backup(node: &Node) -> PathBuf {
    let file = node.home.path().join("backup");
    let (ok, _, error) = export(node, &file);
    assert!(ok, "{error}");
    file
}

/// Another computer with the identity of `node`. Its key is locked.
fn other_computer(network: &Network, node: &Node) -> Node {
    let other = Node::without_identity(network);
    let (ok, _, error) = import(&other, &backup(node), PASSPHRASE);
    assert!(ok, "{error}");
    other
}

fn saved(node: &Node) -> Option<Vec<u8>> {
    fs::read(node.data_dir().join("identity")).ok()
}

fn clone(node: &Node, url: &str, folder: &str) -> PathBuf {
    node.git(node.home.path(), &["clone", "--quiet", url, folder]);
    let copy = node.home.path().join(folder);
    node.git(&copy, &["fsck", "--full", "--strict"]);
    copy
}

fn commit(node: &Node, repo: &Path, contents: &str) {
    fs::write(repo.join("file"), contents).unwrap();
    node.git(repo, &["add", "file"]);
    node.git(repo, &["commit", "--quiet", "--message", contents]);
}

fn hash(node: &Node, repo: &Path, name: &str) -> String {
    node.git(repo, &["rev-parse", name]).trim().to_owned()
}

/// Alice, who shares a repo that consists of two packs, and its URL.
fn shared(network: &Network) -> (Node, PathBuf, String) {
    let alice = Node::new(network);
    let repo = alice.repo("repo");
    let url = url(&alice.share(&repo, &[])).to_owned();
    commit(&alice, &repo, "from the old computer");
    alice.git(&repo, &["push", "--quiet", "origin", "main"]);
    (alice, repo, url)
}

/// The URL in the only repo of `gittorrent status`.
fn status_url(node: &Node) -> String {
    let status = node.status(&[]);
    let url = status.lines().find_map(|line| line.strip_prefix("  URL: "));
    url.expect(&status).to_owned()
}

#[test]
fn create_asks_for_a_backup_until_one_is_saved() {
    let node = Node::without_identity(&Network::new());
    let home = node.home.path();
    let taken = home.join("taken");
    fs::write(&taken, "something else").unwrap();
    let answers = [
        ("Nickname: ", "alice"),
        ("Passphrase: ", PASSPHRASE),
        ("The same passphrase again: ", PASSPHRASE),
        (ASKS_FOR_FILE, "taken"),
        (ASKS_FOR_FILE, "missing/backup"),
        (ASKS_FOR_FILE, "~/my backup"),
    ];
    let (ok, shown) = node.in_terminal(home, "gittorrent identity create", &answers);
    assert!(ok, "{shown}");
    let warning = "your key can't be\r\nrecovered without one";
    assert!(shown.contains(warning), "{shown}");
    assert_eq!(shown.matches("That didn't work: ").count(), 2, "{shown}");
    let file = home.join("my backup");
    let expected = format!("Saved a backup in {}", file.display());
    assert!(shown.contains(&expected), "{shown}");
    assert!(!shown.contains(NO_BACKUP), "{shown}");
    assert_eq!(fs::read_to_string(taken).unwrap(), "something else");

    let other = Node::without_identity(&Network::new());
    let (ok, _, error) = import(&other, &file, PASSPHRASE);
    assert!(ok, "{error}");
    assert_eq!(show(&other), show(&node));
}

#[test]
fn a_skipped_backup_can_be_made_later() {
    // Pressing Enter, and the end of the input.
    for last in ["\n", ""] {
        let node = Node::without_identity(&Network::new());
        let input = format!("alice\n{PASSPHRASE}\n{PASSPHRASE}\n{last}");
        let (ok, output, error) = node.gittorrent(&["identity", "create"], &input);
        assert!(ok, "{error}");
        assert!(output.contains(ASKS_FOR_FILE), "{output}");
        assert!(output.contains("recovered without one"), "{output}");
        assert!(output.contains(NO_BACKUP), "{output}");
        assert!(output.contains(&show(&node)), "{output}");
        backup(&node);
    }
}

#[test]
fn a_backup_is_private_and_never_replaces_a_file() {
    let network = Network::new();
    let node = Node::without_identity(&network);
    let file = node.home.path().join("backup");
    let (ok, _, error) = export(&node, &file);
    assert!(!ok);
    assert!(error.contains("gittorrent identity create"), "{error}");
    assert!(!file.exists());

    node.create_identity();
    // Relative to the folder where the command runs, which is the home folder.
    let (ok, output, error) = export(&node, Path::new("backup"));
    assert!(ok, "{error}");
    assert!(output.contains(file.to_str().unwrap()), "{output}");
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // Unit tests check that the key in it is encrypted.
    let contents = fs::read_to_string(&file).unwrap();
    assert!(!contents.contains(PASSPHRASE), "{contents}");

    let bob = Node::without_identity(&network);
    bob.create_identity();
    let (ok, _, error) = export(&bob, &file);
    assert!(!ok);
    assert!(error.contains("File exists"), "{error}");
    assert_eq!(fs::read_to_string(&file).unwrap(), contents);
}

#[test]
fn import_asks_for_the_passphrase_and_restores_the_same_identity() {
    let network = Network::new();
    let alice = Node::new(&network);
    let file = backup(&alice);
    let node = Node::without_identity(&network);
    // Cloned while the node had no identity.
    let alices = alice.repo("repo");
    let shared = alice.share(&alices, &[]);
    let copy = clone(&node, url(&shared), "copy");

    let command = format!("gittorrent identity import {}", file.display());
    let answers = [("Passphrase of the backup: ", PASSPHRASE)];
    let (ok, shown) = node.in_terminal(node.home.path(), &command, &answers);
    assert!(ok, "{shown}");
    assert!(shown.contains("Imported your identity."), "{shown}");
    assert!(!shown.contains(PASSPHRASE), "{shown}");
    assert_eq!(show(&node), show(&alice));
    assert!(show(&node).starts_with("Nickname:    alice\nFingerprint: "));

    // The passphrase stays the same, and existing repos use the identity.
    let (ok, _, _) = node.gittorrent(&["identity", "unlock"], "wrong\n");
    assert!(!ok);
    node.unlock();
    commit(&node, &copy, "new");
    let author = node.git(&copy, &["log", "-1", "--format=%an <%ae>"]);
    let expected = format!("alice <{}@gittorrent.invalid>\n", alice.fingerprint());
    assert_eq!(author, expected);
}

#[test]
fn a_push_from_another_computer_is_accepted_as_the_same_maintainer() {
    let network = Network::new();
    let (alice, _, old_url) = shared(&network);
    let laptop = other_computer(&network, &alice);
    laptop.unlock();
    let copy = clone(&laptop, &old_url, "copy");
    commit(&laptop, &copy, "from the new computer");
    laptop.git(&copy, &["push", "--dry-run", "origin", "main"]);
    let signer = format!("signed by {}", alice.fingerprint());
    let unchanged = format!("number 2, {signer}");
    assert!(laptop.status(&[]).contains(&unchanged));

    let (ok, _, error) = laptop.try_git(&copy, &["push", "origin", "main"]);
    assert!(ok, "{error}");
    let published = "Published the official state number 3.";
    assert!(error.contains(published), "{error}");
    let new_url = status_url(&laptop);
    assert_ne!(new_url, old_url);
    assert!(
        error.contains(&format!("a new URL: {new_url}\n")),
        "{error}"
    );

    // The old computer is lost, and others still get everything.
    alice.stop_daemon();
    let bob = Node::without_identity(&network);
    let bobs = clone(&bob, &new_url, "copy");
    let signed = |number| {
        let signer = alice.fingerprint();
        format!("  Official state:  number {number}, signed by {signer}\n")
    };
    let status = bob.status(&[]);
    assert!(status.contains(&signed(3)), "{status}");
    let founder = format!("  Founder:         {}\n", alice.fingerprint());
    assert!(status.contains(&founder), "{status}");
    let main = || hash(&laptop, &copy, "main");
    assert_eq!(hash(&bob, &bobs, "HEAD"), main());
    let log = bob.git(&bobs, &["log", "--format=%s"]);
    assert_eq!(log, "from the new computer\nfrom the old computer\none\n");
    assert_eq!(hash(&bob, &bobs, "v1"), hash(&laptop, &copy, "v1"));

    // From then on it is like any other push, also after a restart.
    laptop.stop_daemon();
    laptop.unlock();
    commit(&laptop, &copy, "again");
    let (ok, _, error) = laptop.try_git(&copy, &["push", "origin", "main"]);
    assert!(ok, "{error}");
    assert!(!error.contains("new URL"), "{error}");
    assert_eq!(status_url(&laptop), new_url);
    bob.git(&bobs, &["pull", "--quiet"]);
    assert_eq!(hash(&bob, &bobs, "HEAD"), main());
    assert!(bob.status(&[]).contains(&signed(4)));
}

#[test]
fn a_first_push_that_fails_publishes_nothing() {
    let network = Network::new();
    let (alice, _, url) = shared(&network);
    let laptop = other_computer(&network, &alice);
    let copy = clone(&laptop, &url, "copy");
    commit(&laptop, &copy, "new");
    // As if the user had copied only the git repo to this computer.
    laptop.stop_daemon();
    fs::remove_dir_all(laptop.data_dir().join("repos")).unwrap();
    let push = || laptop.try_git(&copy, &["push", "origin", "main"]);
    let (ok, _, error) = push();
    assert!(!ok);
    assert!(error.contains("your key is locked"), "{error}");
    assert_eq!(laptop.stored_repos(), 0);

    laptop.unlock();
    alice.stop_daemon();
    let (ok, _, error) = push();
    assert!(!ok);
    assert!(error.contains("couldn't reach anyone"), "{error}");
    assert_eq!(laptop.stored_repos(), 0);

    // The state still arrives, but the packs are damaged.
    let repo = fs::read_dir(alice.data_dir().join("repos")).unwrap();
    let repo = repo.map(|repo| repo.unwrap().path()).next().unwrap();
    let packs = fs::read_dir(repo.join("packs")).unwrap();
    let packs = packs.map(|file| file.unwrap().path());
    let packs: Vec<_> = packs
        .filter(|path| path.extension().unwrap() == "pack")
        .map(|path| (fs::read(&path).unwrap(), path))
        .collect();
    assert_eq!(packs.len(), 2);
    for (contents, path) in &packs {
        let mut bad = contents.clone();
        bad[20] ^= 1;
        fs::write(path, bad).unwrap();
    }
    alice.unlock();
    let (ok, _, error) = push();
    assert!(!ok, "{error}");
    assert_eq!(laptop.stored_repos(), 0);

    for (contents, path) in packs {
        fs::write(path, contents).unwrap();
    }
    let (ok, _, error) = push();
    assert!(ok, "{error}");
    assert_eq!(laptop.stored_repos(), 1);
}

#[test]
fn first_pushes_at_the_same_time_dont_undo_each_other() {
    let network = Network::new();
    let (alice, _, url) = shared(&network);
    let laptop = other_computer(&network, &alice);
    laptop.unlock();
    let names = ["a", "b", "c"];
    let copies = names.map(|name| {
        let copy = clone(&laptop, &url, name);
        commit(&laptop, &copy, name);
        copy
    });
    let results: Vec<_> = std::thread::scope(|scope| {
        let laptop = &laptop;
        let pushes = names.iter().zip(&copies).map(|(name, copy)| {
            let to = format!("HEAD:refs/heads/{name}");
            scope.spawn(move || laptop.try_git(copy, &["push", "origin", &to]))
        });
        let pushes: Vec<_> = pushes.collect();
        pushes
            .into_iter()
            .map(|push| push.join().unwrap())
            .collect()
    });
    let listed = laptop.git(&copies[0], &["ls-remote", "origin"]);
    let mut published = 0;
    for ((name, copy), (ok, _, error)) in names.iter().zip(&copies).zip(results) {
        let line = format!("{}\trefs/heads/{name}\n", hash(&laptop, copy, "HEAD"));
        assert_eq!(listed.contains(&line), ok, "{listed}{error}");
        if ok {
            published += 1;
        } else {
            assert!(error.contains("Run git fetch, then push again"), "{error}");
        }
    }
    assert!(published > 0);
    let bob = Node::without_identity(&network);
    clone(&bob, &status_url(&laptop), "copy");
    let number = format!("number {}, ", published + 2);
    assert!(bob.status(&[]).contains(&number));
}

#[test]
fn a_wrong_passphrase_or_a_damaged_file_changes_nothing() {
    let network = Network::new();
    let alice = Node::without_identity(&network);
    alice.create_identity();
    let good = backup(&alice);
    let contents = fs::read_to_string(&good).unwrap();
    let before = saved(&alice);
    assert!(before.is_some());

    let fingerprint = alice.fingerprint();
    let last = contents.trim_end().chars().last().unwrap();
    let other = if last == '0' { "1\n" } else { "0\n" };
    let damaged = [
        ("", "is damaged"),
        ("not a backup\n", "is damaged"),
        (&contents[..contents.len() / 2], "is damaged"),
        (&contents.replace("identity 1", "identity 2"), "is damaged"),
        (&contents.replace(&fingerprint, "abc"), "is damaged"),
        // Only the encryption shows that these were changed.
        (
            &contents.replace("\nalice\n", "\nmallory\n"),
            "or the backup is damaged",
        ),
        (
            &(contents[..contents.len() - 2].to_owned() + other),
            "or the backup is damaged",
        ),
    ];
    let bad = alice.home.path().join("bad");
    let empty = Node::without_identity(&network);
    // One has the same identity, the other has none.
    for (node, before) in [(&alice, &before), (&empty, &None)] {
        for passphrase in ["wrong", "", "correct horse "] {
            let (ok, _, error) = import(node, &good, passphrase);
            assert!(!ok, "{passphrase:?}");
            assert!(error.contains("passphrase"), "{error}");
            assert_eq!(&saved(node), before);
        }
        for (contents, reason) in &damaged {
            fs::write(&bad, contents).unwrap();
            let (ok, output, error) = import(node, &bad, PASSPHRASE);
            assert!(!ok, "{contents}: {output}");
            assert!(error.contains(reason), "{error}");
            assert_eq!(&saved(node), before);
        }
        let (ok, _, error) = import(node, &bad.with_file_name("missing"), PASSPHRASE);
        assert!(!ok);
        assert!(error.contains("can't read"), "{error}");
        assert_eq!(&saved(node), before);
    }
    assert!(!empty.gittorrent(&["identity", "show"], "").0);

    // The good one works on both.
    let (ok, output, error) = import(&alice, &good, PASSPHRASE);
    assert!(ok, "{error}");
    assert!(output.contains("nothing was changed"), "{output}");
    assert_eq!(saved(&alice), before);
    assert!(import(&empty, &good, PASSPHRASE).0);
    assert_eq!(saved(&empty), before);
}

#[test]
fn importing_over_a_different_identity_is_refused() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let file = backup(&alice);
    let (before, shown) = (saved(&bob), show(&bob));
    // Even with the right passphrase, for which it doesn't need to ask.
    let (ok, output, error) = import(&bob, &file, PASSPHRASE);
    assert!(!ok);
    assert!(error.contains("a different one"), "{error}");
    assert_eq!(output, shown);
    assert_eq!(saved(&bob), before);
    assert_eq!(show(&bob), shown);
    // Bob's key is still the one that signs.
    bob.share(&bob.repo("repo"), &[]);
    let signer = format!("signed by {}", bob.fingerprint());
    assert!(bob.status(&[]).contains(&signer));
}
