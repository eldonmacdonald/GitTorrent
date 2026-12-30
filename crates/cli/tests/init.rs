//! Runs the real program in real git repos, with a temporary folder as home.

mod common;

use std::fs;
use std::os::unix::net::UnixStream;

use common::{Network, Node, url};

/// The branches and tags that `init` listed.
fn listed(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .collect()
}

#[test]
fn init_prints_a_url_and_adds_it_as_origin() {
    let node = Node::new(&Network::new());
    let repo = node.repo("repo");
    let output = node.share(&repo, &[]);

    let url = url(&output);
    let address = url.strip_prefix("gittorrent://").unwrap();
    let (id, onion) = address.split_once("?peer=").unwrap();
    assert_eq!(id.len(), 64);
    assert!(id.bytes().all(|c| b"0123456789abcdef".contains(&c)), "{id}");
    assert_eq!(onion.len(), 56 + ".onion".len());
    assert!(onion.ends_with(".onion"), "{onion}");
    assert_eq!(
        node.git(&repo, &["remote", "--verbose"]),
        format!("origin\t{url} (fetch)\norigin\t{url} (push)\n")
    );
    assert!(output.contains("remote 'origin'"), "{output}");
}

#[test]
fn init_prints_a_clone_command_that_every_shell_understands() {
    let network = Network::new();
    let node = Node::new(&network);
    let output = node.share(&node.repo("a-telling-name"), &[]);

    let prefix = "To clone it, run: ";
    let clone = output.lines().find_map(|line| line.strip_prefix(prefix));
    let clone = clone.expect(&output);
    // Without the quotes, a shell could replace the URL with this file's name.
    let url = url(&output);
    let folder = network.dir.path().join("wildcard");
    fs::create_dir_all(folder.join("gittorrent:")).unwrap();
    let name = url.strip_prefix("gittorrent://").unwrap().replace('?', "x");
    fs::write(folder.join("gittorrent:").join(name), "").unwrap();
    let print_arguments = format!("set -- {clone}; printf '%s\\n' \"$@\"");
    let printed = node
        .command("sh", &folder)
        .args(["-c", &print_arguments])
        .output()
        .unwrap();
    let id = &url["gittorrent://".len()..][..8];
    assert_eq!(
        String::from_utf8(printed.stdout).unwrap(),
        format!("git\nclone\n{url}\nrepo-{id}\n")
    );
    // The founder's own folder stays private.
    assert!(!output.contains("a-telling-name"), "{output}");
}

#[test]
fn init_leaves_an_existing_origin_alone() {
    let node = Node::new(&Network::new());
    let repo = node.repo("repo");
    node.git(&repo, &["remote", "add", "origin", "https://a.example"]);
    let output = node.share(&repo, &[]);

    assert!(
        output.contains("'origin', which wasn't changed"),
        "{output}"
    );
    assert!(output.contains("remote 'gittorrent'"), "{output}");
    let get_url = |name| node.git(&repo, &["remote", "get-url", name]);
    assert_eq!(get_url("origin"), "https://a.example\n");
    assert_eq!(get_url("gittorrent"), format!("{}\n", url(&output)));
}

#[test]
fn init_adds_origin_when_only_global_settings_mention_it() {
    let node = Node::new(&Network::new());
    node.git(
        node.home.path(),
        &["config", "--global", "remote.origin.prune", "true"],
    );
    let output = node.share(&node.repo("repo"), &[]);
    assert!(output.contains("Added the URL as the remote 'origin'"));
    assert!(!output.contains("already"), "{output}");
}

#[test]
fn init_lists_the_current_branch_and_its_tags() {
    let node = Node::new(&Network::new());
    let output = node.share(&node.repo("repo"), &[]);
    assert_eq!(listed(&output), ["branch main", "tag    v1"]);
}

#[test]
fn init_all_lists_every_branch_and_tag() {
    let node = Node::new(&Network::new());
    let output = node.share(&node.repo("repo"), &["--all"]);
    assert_eq!(
        listed(&output),
        ["branch main", "branch side", "tag    v1", "tag    v2"]
    );
}

#[test]
fn init_again_changes_nothing_and_prints_the_same_url() {
    let node = Node::new(&Network::new());
    let repo = node.repo("repo");
    let first = node.share(&repo, &[]);
    let settings = fs::read(repo.join(".git/config")).unwrap();

    // Even when there is something new to share, or the remote has a new name.
    node.git(&repo, &["tag", "v3"]);
    let again = node.share(&repo, &["--all"]);
    assert!(again.contains("already shared"), "{again}");
    assert_eq!(url(&again), url(&first));
    assert_eq!(listed(&again), listed(&first));
    assert_eq!(fs::read(repo.join(".git/config")).unwrap(), settings);

    node.git(&repo, &["remote", "rename", "origin", "renamed"]);
    assert_eq!(node.share(&repo, &[]), again);
    assert_eq!(node.stored_repos(), 1);
}

#[test]
fn a_second_repo_has_another_id() {
    let node = Node::new(&Network::new());
    let (a, b) = (node.repo("a"), node.repo("b"));
    assert_ne!(url(&node.share(&a, &[])), url(&node.share(&b, &[])));
}

#[test]
fn init_doesnt_replace_a_url_of_a_repo_that_this_node_doesnt_have() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    let repo = alice.repo("repo");
    let output = alice.share(&repo, &[]);

    bob.assert_refuses(&repo, "git remote remove origin");
    // Following the advice works.
    alice.git(&repo, &["remote", "remove", "origin"]);
    assert_ne!(url(&bob.share(&repo, &[])), url(&output));
}

#[test]
fn init_needs_an_identity() {
    let node = Node::without_identity(&Network::new());
    let repo = node.repo("repo");
    node.assert_refuses(&repo, "gittorrent identity create");
    assert_eq!(node.git(&repo, &["remote"]), "");

    node.create_identity();
    node.unlock();
    node.share(&repo, &[]);
}

#[test]
fn init_refuses_a_folder_that_cant_be_shared_and_says_what_to_do() {
    let node = Node::new(&Network::new());
    let empty = node.home.path().join("empty");
    fs::create_dir(&empty).unwrap();
    node.assert_refuses(&empty, "git init");

    node.git(&empty, &["init"]);
    node.assert_refuses(&empty, "Make a commit first");

    let repo = node.repo("repo");
    node.git(&repo, &["switch", "--detach"]);
    node.assert_refuses(&repo, "git switch main");

    let source = format!("file://{}", repo.display());
    node.git(
        node.home.path(),
        &["clone", "--depth=1", "--branch=side", &source, "shallow"],
    );
    let shallow = node.home.path().join("shallow");
    node.assert_refuses(&shallow, "git fetch --unshallow");
    // Following the advice works.
    node.git(&shallow, &["fetch", "--unshallow"]);
    node.share(&shallow, &[]);
}

#[test]
fn init_stores_nothing_if_it_cant_add_the_remote() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = node.repo("repo");
    // Git makes this file while it changes the settings, and won't replace it.
    let lock = repo.join(".git/config.lock");
    fs::write(&lock, "").unwrap();
    node.assert_refuses(&repo, "git says: ");
    fs::remove_file(lock).unwrap();

    node.git(&repo, &["remote", "add", "origin", "https://a.example"]);
    node.git(&repo, &["remote", "add", "gittorrent", "https://b.example"]);
    node.assert_refuses(&repo, "git remote rename gittorrent");

    // The daemon opened an address both times, but serves neither any more.
    let addresses: Vec<_> = fs::read_dir(network.dir.path()).unwrap().collect();
    assert_eq!(addresses.len(), 2);
    for address in addresses {
        assert!(UnixStream::connect(address.unwrap().path()).is_err());
    }
}

#[test]
fn init_stores_nothing_if_the_daemon_cant_start() {
    let node = Node::without_identity(&Network::new());
    node.create_identity();
    let repo = node.repo("repo");
    let daemon = node.data_dir().join("daemon");
    fs::write(&daemon, "in the way").unwrap();
    node.assert_refuses(&repo, "daemon");
    assert_eq!(node.git(&repo, &["remote"]), "");

    fs::remove_file(daemon).unwrap();
    node.unlock();
    node.share(&repo, &[]);
}

#[test]
fn init_without_a_network_fails_but_can_be_finished_later() {
    let network = Network::new();
    let node = Node::new(&network);
    let repo = node.repo("repo");
    network.take_down();
    let (ok, output, error) = node.init(&repo, &[]);
    assert!(!ok);
    assert!(error.contains("nobody can reach this repo yet"), "{error}");
    assert!(error.contains("can't connect to"), "{error}");
    let first = url(&output);

    network.bring_back();
    // Unlike Tor, the test network needs this to notice that it is back.
    node.stop_daemon();
    assert_eq!(url(&node.share(&repo, &[])), first);
}
