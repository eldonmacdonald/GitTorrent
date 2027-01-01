//! Submodules and Git LFS, which could make git connect to other servers without Tor.
//! Runs the real Git LFS, with a server that is only a folder. LFS files that arrive
//! there or come from there show that it was used.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{Network, Node, url};

/// The size of the LFS file. A pointer to it is smaller.
const SIZE: usize = 5000;

/// An LFS server, which is a git repo in this node's home folder.
fn lfs_server(node: &Node, name: &str) -> PathBuf {
    let dir = node.home.path().join(name);
    node.git(
        node.home.path(),
        &["init", "--quiet", "--bare", dir.to_str().unwrap()],
    );
    dir
}

fn stored_lfs_files(server: &Path) -> usize {
    let mut folders = vec![server.join("lfs/objects")];
    let mut count = 0;
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                count += 1;
            }
        }
    }
    count
}

/// Lets a node use Git LFS, as the Ubuntu package does for everyone on a computer.
fn install_lfs(node: &Node) {
    node.git(node.home.path(), &["lfs", "install", "--skip-repo"]);
}

/// Creates a repo with an LFS file, which it has uploaded to this server.
fn lfs_repo(node: &Node, server: &Path) -> PathBuf {
    let dir = node.repo("repo");
    let server_url = format!("file://{}", server.display());
    node.git(&dir, &["lfs", "track", "*.bin"]);
    fs::write(dir.join("large.bin"), vec![7; SIZE]).unwrap();
    let set = ["config", "--file", ".lfsconfig", "lfs.url", &server_url];
    node.git(&dir, &set);
    commit_all(node, &dir);
    node.git(&dir, &["push", "--quiet", &server_url, "main"]);
    dir
}

fn commit_all(node: &Node, dir: &Path) {
    node.git(dir, &["add", "--all"]);
    node.git(dir, &["commit", "--message=files"]);
}

/// Adds a submodule without fetching it. Its commit is the one with this hash.
fn add_submodule(node: &Node, dir: &Path, path: &str, url: &str, hash: &str) {
    let entry = format!("160000,{hash},{path}");
    node.git(dir, &["update-index", "--add", "--cacheinfo", &entry]);
    for (key, value) in [("path", path), ("url", url)] {
        let key = format!("submodule.{path}.{key}");
        node.git(dir, &["config", "--file", ".gitmodules", &key, value]);
    }
    node.git(dir, &["add", ".gitmodules"]);
    node.git(dir, &["commit", "--message=submodule"]);
}

fn main_of(node: &Node, dir: &Path) -> String {
    node.git(dir, &["rev-parse", "main"]).trim().to_owned()
}

/// The command that a message tells the user to run.
#[track_caller]
fn advised<'a>(message: &'a str, start: &str) -> &'a str {
    let mut commands = message.lines().filter_map(|line| line.split_once("run: "));
    let command = commands.find_map(|(_, command)| command.starts_with(start).then_some(command));
    command.expect(message)
}

/// Runs a command as the user would type it.
fn shell(node: &Node, dir: &Path, command: &str) -> (bool, String) {
    let mut shell = node.command("sh", dir);
    let output = shell.args(["-c", command]).output().unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    (output.status.success(), error)
}

fn try_clone(node: &Node, args: &[&str]) -> (PathBuf, bool, String) {
    let args = [&["clone"], args, &["copy"]].concat();
    let (ok, _, error) = node.try_git(node.home.path(), &args);
    (node.home.path().join("copy"), ok, error)
}

#[test]
fn a_clone_warns_about_lfs_and_downloads_only_pointers() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    install_lfs(&alice);
    install_lfs(&bob);
    let server = lfs_server(&alice, "server");
    let repo = lfs_repo(&alice, &server);
    assert_eq!(stored_lfs_files(&server), 1);
    let shared = alice.share(&repo, &[]);
    let note = "The LFS files themselves are not shared";
    assert!(shared.contains(note), "{shared}");
    // It says so each time.
    assert!(alice.share(&repo, &[]).contains(note));

    // A user can't be meant to miss this.
    let (copy, ok, error) = try_clone(&bob, &["--quiet", url(&shared)]);
    assert!(ok, "{error}");
    let server_url = format!("  file://{}\n", server.display());
    assert!(error.contains(&server_url), "{error}");
    assert!(error.contains("shows your IP address"), "{error}");
    assert!(!error.contains("submodules"), "{error}");
    let size = |dir: &Path| fs::metadata(dir.join("large.bin")).unwrap().len();
    assert!(size(&copy) < 200);
    assert_eq!(bob.git(&copy, &["status", "--porcelain"]), "");
    bob.git(&copy, &["lfs", "pull"]);
    assert!(size(&copy) < 200);

    // The server does work, for those who want it.
    let (ok, error) = shell(&bob, &copy, advised(&error, "git lfs pull"));
    assert!(ok, "{error}");
    assert_eq!(size(&copy), SIZE as u64);
}

#[test]
fn a_push_stops_before_lfs_uploads_anything() {
    let network = Network::new();
    let alice = Node::new(&network);
    install_lfs(&alice);
    let server = lfs_server(&alice, "server");
    let repo = lfs_repo(&alice, &server);
    alice.share(&repo, &[]);
    fs::write(repo.join("new.bin"), vec![8; SIZE]).unwrap();
    commit_all(&alice, &repo);
    let hash = main_of(&alice, &repo);
    let published = || {
        let list = alice.git(&repo, &["ls-remote", "origin", "main"]);
        list.starts_with(&hash)
    };

    for push in [
        "git push origin main",
        "git push --dry-run origin main:main",
    ] {
        for skip in ["", "GIT_LFS_SKIP_PUSH=0 "] {
            let (ok, error) = shell(&alice, &repo, &format!("{skip}{push}"));
            assert!(!ok);
            assert!(error.contains("error: Git LFS is set up"), "{error}");
            let command = advised(&error, "GIT_LFS_SKIP_PUSH=1 ");
            assert_eq!(command, format!("GIT_LFS_SKIP_PUSH=1 {push}"));
        }
    }
    assert!(!published());
    assert_eq!(stored_lfs_files(&server), 1);

    let (ok, error) = shell(&alice, &repo, "GIT_LFS_SKIP_PUSH=1 git push origin main");
    assert!(ok, "{error}");
    assert!(published());
    assert_eq!(stored_lfs_files(&server), 1);

    // Without GitTorrent, LFS would have uploaded it.
    let server_url = format!("file://{}", server.display());
    alice.git(&repo, &["push", "--quiet", &server_url, "main"]);
    assert_eq!(stored_lfs_files(&server), 2);
}

#[test]
fn a_push_stops_if_only_the_hook_of_lfs_is_there() {
    let network = Network::new();
    let alice = Node::new(&network);
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    assert!(!shared.contains("LFS"), "{shared}");
    let push = |name: &str| {
        alice.git(&repo, &["commit", "--allow-empty", "--message=new"]);
        shell(&alice, &repo, &format!("git push origin main:{name}"))
    };
    // Git LFS is installed, but this repo doesn't use it.
    let (ok, error) = push("main");
    assert!(ok, "{error}");
    // LFS contacts a server even without any files.
    let hook = repo.join(".git/hooks/pre-push");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\ngit lfs pre-push \"$@\"\n").unwrap();
    let (ok, error) = push("main");
    assert!(!ok);
    assert!(error.contains("error: Git LFS is set up"), "{error}");
}

#[test]
fn a_clone_warns_about_ordinary_submodules_and_fetches_the_others_on_request() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::without_identity(&network));
    let library = alice.repo("library");
    let library_url = url(&alice.share(&library, &[])).to_owned();
    let hash = main_of(&alice, &library);

    // Only GitTorrent submodules.
    let repo = alice.repo("repo");
    add_submodule(&alice, &repo, "it's a library", &library_url, &hash);
    let shared = alice.share(&repo, &[]);
    let (copy, ok, error) = try_clone(&bob, &[url(&shared)]);
    assert!(ok, "{error}");
    assert!(!error.contains("warning"), "{error}");
    let command = advised(&error, "git -c protocol.");
    assert!(command.ends_with("submodule update --init"), "{command}");
    let (ok, error) = shell(&bob, &copy, command);
    assert!(ok, "{error}");
    let fetched = |copy: &Path| bob.git(&copy.join("it's a library"), &["rev-parse", "HEAD"]);
    assert_eq!(fetched(&copy).trim(), hash);
    // Commits there are protected too.
    let author = bob.git(&copy.join("it's a library"), &["var", "GIT_AUTHOR_IDENT"]);
    assert!(author.starts_with("anonymous <"), "{author}");
    fs::remove_dir_all(copy).unwrap();

    // The other one would work if anything fetched it, because it is a folder.
    let ordinary = format!("file://{}", library.display());
    bob.git(
        bob.home.path(),
        &["config", "--global", "protocol.file.allow", "user"],
    );
    let mixed = alice.repo("mixed");
    add_submodule(&alice, &mixed, "it's a library", &library_url, &hash);
    add_submodule(&alice, &mixed, "ordinary", &ordinary, &hash);
    let shared = alice.share(&mixed, &[]);
    for option in [
        "--recurse-submodules",
        "--recursive",
        "--recurse-submodules=x",
    ] {
        let (copy, ok, error) = try_clone(&bob, &[option, url(&shared)]);
        assert!(!ok);
        let reason = "error: --recurse-submodules would fetch these submodules directly";
        assert!(error.contains(reason), "{error}");
        assert!(error.contains(&ordinary), "{error}");
        assert!(!copy.exists());
    }
    let (copy, ok, error) = try_clone(&bob, &[url(&shared)]);
    assert!(ok, "{error}");
    let line = format!("  {ordinary} (in ordinary)\n");
    assert!(error.contains(&line), "{error}");
    assert!(!error.contains(&format!("  {library_url}")), "{error}");
    let (ok, error) = shell(&bob, &copy, advised(&error, "git -c protocol."));
    assert!(ok, "{error}");
    assert_eq!(fetched(&copy).trim(), hash);
    assert!(!copy.join("ordinary/.git").exists());
}

#[test]
fn a_fetch_warns_only_about_new_urls() {
    let network = Network::new();
    let (alice, bob) = (Node::new(&network), Node::new(&network));
    install_lfs(&bob);
    let repo = alice.repo("repo");
    let hash = "1".repeat(40);
    add_submodule(&alice, &repo, "old", "https://old.example/x", &hash);
    let shared = alice.share(&repo, &["--all"]);
    // The branch `side` isn't fetched, but its URLs count as known too.
    let (copy, ok, error) = try_clone(&bob, &["--single-branch", url(&shared)]);
    assert!(ok, "{error}");
    assert!(error.contains("https://old.example/x"), "{error}");

    let fetch = |args: &[&str]| {
        let (ok, _, error) = bob.try_git(&copy, args);
        assert!(ok, "{args:?}: {error}");
        error
    };
    let push = |name: &str| {
        alice.git(&repo, &["push", "origin", name]);
    };
    assert!(!fetch(&["fetch"]).contains("warning"));
    alice.git(&repo, &["commit", "--allow-empty", "--message=other"]);
    push("main");
    assert!(!fetch(&["pull"]).contains("warning"));

    alice.git(&repo, &["switch", "side"]);
    add_submodule(&alice, &repo, "side", "ssh://side.example/x", &hash);
    push("side");
    // Git doesn't ask for anything, so that commit isn't in Bob's repo yet.
    assert!(!fetch(&["fetch"]).contains("warning"));
    alice.git(&repo, &["switch", "main"]);
    alice.git(&repo, &["commit", "--allow-empty", "--message=another"]);
    push("main");
    let error = fetch(&["fetch", "--quiet"]);
    let line = "  ssh://side.example/x (in side)\n";
    assert!(error.contains(line), "{error}");
    assert!(!error.contains("old.example"), "{error}");
    assert!(!fetch(&["fetch"]).contains("warning"));

    // Pointers stay as they are, even if the user has turned downloads on since.
    let server = lfs_server(&alice, "server");
    let server_url = format!("file://{}", server.display());
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 5000\n",
        "a".repeat(64)
    );
    fs::write(repo.join("large.bin"), &pointer).unwrap();
    fs::write(repo.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
    let set = ["config", "--file", ".lfsconfig", "lfs.url", &server_url];
    alice.git(&repo, &set);
    commit_all(&alice, &repo);
    // The server is in Alice's home folder, so the push asks whether to publish that.
    let push = "GIT_LFS_SKIP_PUSH=1 git push origin main";
    let (ok, shown) = alice.in_terminal(&repo, push, &[("type yes: ", "yes")]);
    assert!(ok, "{shown}");
    bob.git(&copy, &["config", "--unset", "lfs.fetchexclude"]);
    let error = fetch(&["pull"]);
    assert!(error.contains(&format!("  {server_url}\n")), "{error}");
    assert!(!error.contains("submodules"), "{error}");
    assert_eq!(fs::read_to_string(copy.join("large.bin")).unwrap(), pointer);
}

/// Without a server of its own, LFS would run `ssh gittorrent`, which looks up that name.
#[test]
fn a_pull_never_makes_lfs_look_up_gittorrent() {
    let network = Network::new();
    let alice = Node::new(&network);
    install_lfs(&alice);
    let home = alice.home.path();
    let (ssh, looked_up) = (home.join("ssh"), home.join("looked-up"));
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n",
        looked_up.display()
    );
    fs::write(&ssh, script).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let set = [
        "config",
        "--global",
        "core.sshCommand",
        ssh.to_str().unwrap(),
    ];
    alice.git(home, &set);

    // A clone never downloads LFS files, but this repo wasn't cloned.
    let repo = alice.repo("repo");
    let shared = alice.share(&repo, &[]);
    let (copy, ok, error) = try_clone(&alice, &[url(&shared)]);
    assert!(ok, "{error}");
    let push = |name: &str| {
        fs::write(copy.join(name), vec![7; SIZE]).unwrap();
        commit_all(&alice, &copy);
        let (ok, error) = shell(&alice, &copy, "GIT_LFS_SKIP_PUSH=1 git push origin main");
        assert!(ok, "{error}");
    };
    let pull = || {
        let (ok, _, error) = alice.try_git(&repo, &["pull", "origin", "main"]);
        assert!(ok, "{error}");
        error
    };
    let size = |name: &str| fs::metadata(repo.join(name)).unwrap().len();
    alice.git(&copy, &["lfs", "track", "*.bin"]);
    push("large.bin");
    let warned = pull();
    let warning = "warning: this repo has Git LFS files, but doesn't say which server";
    assert!(warned.contains(warning), "{warned}");
    assert!(size("large.bin") < 200);
    // It is off from now on, so there is nothing more to say.
    push("other.bin");
    let error = pull();
    assert!(!error.contains("warning"), "{error}");
    assert!(size("other.bin") < 200);

    // The user can still get what is on this computer.
    let checkout = advised(&warned, "git lfs checkout");
    let (ok, error) = shell(&alice, &repo, checkout);
    assert!(ok, "{error}");
    assert!(size("large.bin") < 200);
    let objects = copy.join(".git/lfs/objects");
    let bring = format!("cp -r '{}' .git/lfs/ && {checkout}", objects.display());
    let (ok, error) = shell(&alice, &repo, &bring);
    assert!(ok, "{error}");
    assert_eq!((size("large.bin"), size("other.bin")), (5000, 5000));
    assert_eq!(alice.git(&repo, &["status", "--porcelain"]), "");
    assert!(!looked_up.exists());

    // This shows that an attempt would have been noticed.
    fs::remove_dir_all(repo.join(".git/lfs/objects")).unwrap();
    alice.try_git(&repo, &["lfs", "fetch", "--exclude="]);
    let attempts = fs::read_to_string(&looked_up).unwrap();
    assert!(attempts.contains("gittorrent git-lfs-"), "{attempts}");
}
