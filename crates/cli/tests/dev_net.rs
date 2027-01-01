//! Runs scripts/dev-net.sh with a temporary folder for the nodes' files.
//!
//! Many of the tests start real nodes, which needs pasta, nftables, tcpdump,
//! curl, Git LFS and the internet. Those that use Tor take a few minutes.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use common::{MADE_UP, Watched, assert_times_are_hidden, git_objects, shares};
use tempfile::TempDir;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/dev-net.sh");

/// The address of a Tor directory authority. These rarely change.
const RELAY: (&str, u16) = ("217.196.147.77", 443);

struct DevNet {
    dir: TempDir,
}

impl DevNet {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn started() -> Self {
        Self::started_with(&["start"]).0
    }

    /// Also returns what the command printed.
    fn started_with(args: &[&str]) -> (Self, String) {
        let net = Self::new();
        let (ok, output, error) = net.run(args, "");
        assert!(ok, "{error}");
        for (node, address) in [
            ("alice", "10.77.0.11"),
            ("bob", "10.77.0.12"),
            ("carol", "10.77.0.13"),
        ] {
            let started = format!("{node} started, with the IP address {address}");
            assert!(output.contains(&started), "{output}");
        }
        (net, output)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(SCRIPT);
        command
            .args(args)
            .env("GITTORRENT_DEV_NET", self.dir.path())
            .env("TZ", "UTC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Returns whether it succeeded, then what it printed to stdout and stderr.
    fn run(&self, args: &[&str], input: &str) -> (bool, String, String) {
        run(self.command(args), input)
    }

    /// Runs commands in a node's terminal and returns what they printed.
    fn shell(&self, node: &str, commands: &str) -> String {
        let (_, output, error) = self.run(&["shell", node], commands);
        assert_eq!(error, "", "{commands}");
        output
    }

    /// Creates an identity whose passphrase is `secret`, and unlocks its key. The
    /// nickname isn't the node's name, which others must not see. Returns the
    /// fingerprint.
    fn create_identity(&self, node: &str) -> String {
        let create = r"printf 'Nickname\nsecret\nsecret\n' | gittorrent identity create &&
            echo secret | gittorrent identity unlock";
        let output = self.shell(node, create);
        assert!(output.contains("Unlocked your key"), "{output}");
        let mut lines = output.lines();
        let fingerprint = lines.find_map(|line| line.strip_prefix("Fingerprint: "));
        fingerprint.expect(&output).to_owned()
    }

    fn succeed(&self, args: &[&str]) {
        let (ok, _, error) = self.run(args, "");
        assert!(ok, "{args:?}: {error}");
    }

    fn assert_fails(&self, args: &[&str], reason: &str) {
        let (ok, output, error) = self.run(args, "");
        assert!(!ok, "{args:?}: {output}");
        assert_eq!(output, "", "{args:?}");
        assert!(error.contains(reason), "{args:?}: {error}");
    }

    /// Starts the test peer, and waits until it can be reached.
    fn test_peer(&self, args: &[&str]) -> TestPeer {
        let args = [&["testpeer"], args].concat();
        let mut command = self.command(&args).spawn().unwrap();
        let output = BufReader::new(command.stdout.take().unwrap());
        let mut peer = TestPeer {
            command,
            output,
            printed: String::new(),
            url: String::new(),
        };
        while peer.url.is_empty() {
            let start = peer.printed.len();
            if peer.output.read_line(&mut peer.printed).unwrap() == 0 {
                let error = peer.command.wait_with_output().unwrap().stderr;
                panic!("{}{}", peer.printed, String::from_utf8_lossy(&error));
            }
            if let Some(url) = peer.printed[start..].strip_prefix("URL: ") {
                peer.url = url.trim().to_owned();
            }
        }
        peer
    }

    /// Lists a node's traffic, without the times.
    fn traffic(&self, node: &str) -> Vec<String> {
        let (ok, output, error) = self.run(&["traffic", node], "");
        assert!(ok, "{error}");
        output
            .lines()
            .skip(1)
            .map(|line| {
                let words: Vec<_> = line.split_whitespace().skip(2).collect();
                words.join(" ")
            })
            .collect()
    }

    /// Saves packets as the record of what bob sent.
    fn record(&self, packets: &[(u32, Vec<u8>)]) {
        // A pcap file whose packets start with their IP header.
        let mut file = Vec::new();
        for field in [0xa1b2_c3d4, 0x0004_0002, 0, 0, 65535, 101] {
            file.extend(u32::to_le_bytes(field));
        }
        for (time, packet) in packets {
            let length = u32::try_from(packet.len()).unwrap();
            for field in [*time, 0, length, length] {
                file.extend(field.to_le_bytes());
            }
            file.extend(packet);
        }
        fs::create_dir_all(self.dir.path().join("bob")).unwrap();
        fs::write(self.dir.path().join("bob/traffic.pcap"), file).unwrap();
    }

    /// Runs `traffic bob` with a program in place of curl.
    fn traffic_with_curl(&self, script: &str) -> (bool, String, String) {
        let bin = self.dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let curl = bin.join("curl");
        fs::write(&curl, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let mut command = self.command(&["traffic", "bob"]);
        command.env("PATH", format!("{}:{path}", bin.display()));
        run(command, "")
    }
}

/// The command that runs the test peer. It also ends with its `DevNet`.
struct TestPeer {
    command: Child,
    output: BufReader<ChildStdout>,
    /// What it has printed.
    printed: String,
    url: String,
}

impl TestPeer {
    /// Waits until it says whether the other node refused something oversized. It takes a
    /// moment to hear of that through Tor, and gives up after 30 seconds.
    fn assert_refused(&mut self) {
        while !self.printed.contains("efused: the other node") {
            let count = self.output.read_line(&mut self.printed).unwrap();
            assert!(count > 0, "{}", self.printed);
        }
        let refused = "Refused: the other node closed the connection after it got the length. It downloaded 0 of the ";
        assert!(self.printed.contains(refused), "{}", self.printed);
    }

    /// Returns everything that it printed.
    fn stop(mut self, net: &DevNet) -> String {
        net.succeed(&["stop", "testpeer"]);
        self.output.read_to_string(&mut self.printed).unwrap();
        self.command.wait().unwrap();
        self.printed
    }
}

impl Drop for DevNet {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

fn run(mut command: Command, input: &str) -> (bool, String, String) {
    let mut child = command.spawn().unwrap();
    // Writing fails if the program stops without reading, which is fine.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// Shell commands that print whether a TCP connection opens within 3 seconds.
fn connect((address, port): (&str, u16)) -> String {
    format!(
        "if timeout 3 bash -c '</dev/tcp/{address}/{port}' 2>/dev/null
         then echo connected; else echo blocked; fi\n"
    )
}

const TCP: u8 = 6;
const UDP: u8 = 17;

/// The start of a TCP or UDP packet, which is enough for tcpdump to read it.
fn segment(protocol: u8, from: u16, to: u16) -> Vec<u8> {
    let mut segment = [from.to_be_bytes(), to.to_be_bytes()].concat();
    if protocol == TCP {
        // Sequence numbers, the header length, SYN, then the other fields.
        segment.extend([0, 0, 0, 1, 0, 0, 0, 0, 0x50, 0x02, 0xff, 0xff, 0, 0, 0, 0]);
    } else {
        segment.extend([0, 8, 0, 0]);
    }
    segment
}

fn ping(id: u8) -> Vec<u8> {
    vec![8, 0, 0, 0, 0, id, 0, 1]
}

fn ipv4(protocol: u8, to: &str, content: &[u8]) -> Vec<u8> {
    let length = u8::try_from(20 + content.len()).unwrap();
    let mut packet = vec![0x45, 0, 0, length, 0, 0, 0, 0, 64, protocol, 0, 0];
    packet.extend(Ipv4Addr::new(10, 77, 0, 12).octets());
    packet.extend(to.parse::<Ipv4Addr>().unwrap().octets());
    packet.extend(content);
    packet
}

fn ipv6(protocol: u8, to: &str, content: &[u8]) -> Vec<u8> {
    let length = u8::try_from(content.len()).unwrap();
    let mut packet = vec![0x60, 0, 0, 0, 0, length, protocol, 64];
    packet.extend("fd77::1".parse::<Ipv6Addr>().unwrap().octets());
    packet.extend(to.parse::<Ipv6Addr>().unwrap().octets());
    packet.extend(content);
    packet
}

/// What the relay list's server sends, with the relays 192.0.2.1:9001,
/// 192.0.2.2:443 and [2001:db8::1]:443.
const SEND_RELAYS: &str = r#"echo '{"relays":[
{"or_addresses":["192.0.2.1:9001"]},
{"or_addresses":["192.0.2.2:443","[2001:db8::1]:443"]}
]}'"#;

#[test]
fn commands_for_a_node_say_that_it_is_not_running() {
    let net = DevNet::new();
    for command in ["shell", "offline", "online", "block-tor", "unblock-tor"] {
        net.assert_fails(
            &[command, "bob"],
            "bob isn't running. To start it, run: scripts/dev-net.sh start",
        );
    }
    net.assert_fails(&["traffic", "bob"], "bob hasn't been started yet");
    let (ok, output, _) = net.run(&["stop"], "");
    assert!(ok);
    assert!(output.contains("bob isn't running"), "{output}");
    let (ok, output, _) = net.run(&["stop", "bob"], "");
    assert!(ok);
    assert_eq!(output, "bob isn't running\n");
}

#[test]
fn unknown_nodes_and_commands_are_refused() {
    let net = DevNet::new();
    for command in ["start", "stop", "shell"] {
        net.assert_fails(&[command, "dave"], "The nodes are: alice bob carol");
    }
    net.assert_fails(&["start", "testpeer"], "the test peer needs the URL");
    for args in [
        &[][..],
        &["shell"],
        &["testpeer"],
        &["restart"],
        &["start", "bob", "carol"],
    ] {
        net.assert_fails(args, "scripts/dev-net.sh shell <node>");
    }
}

#[test]
fn traffic_lists_each_connection_and_whether_it_is_to_a_relay() {
    let net = DevNet::new();
    let relay = ipv4(TCP, "192.0.2.1", &segment(TCP, 5000, 9001));
    net.record(&[
        (0, relay.clone()),
        // The same connection, tried again.
        (1, relay.clone()),
        (64, relay.clone()),
        // A relay's address with another port isn't the relay.
        (65, ipv4(TCP, "192.0.2.1", &segment(TCP, 5001, 443))),
        // Tor doesn't use UDP, so this isn't a connection to the relay either.
        (66, ipv4(UDP, "192.0.2.1", &segment(UDP, 5000, 9001))),
        (67, ipv4(UDP, "10.77.0.1", &segment(UDP, 5000, 53))),
        (68, ipv4(1, "192.0.2.1", &ping(1))),
        (69, ipv4(1, "192.0.2.1", &ping(1))),
        (70, ipv4(1, "192.0.2.1", &ping(2))),
        (71, ipv6(TCP, "2001:db8::1", &segment(TCP, 5000, 443))),
        (72, ipv6(TCP, "2001:db8::2", &segment(TCP, 5000, 443))),
        (73, ipv4(47, "192.0.2.9", &[0; 8])),
        // Much later, so it is a new connection that uses the same port.
        (3600, relay),
    ]);
    let (ok, output, error) = net.traffic_with_curl(SEND_RELAYS);
    assert!(ok, "{error}");
    let expected = "\
Time                 Protocol  Tor relay  Address
1970-01-01 00:00:00  TCP       yes        192.0.2.1:9001
1970-01-01 00:01:05  TCP       no         192.0.2.1:443
1970-01-01 00:01:06  UDP       no         192.0.2.1:9001
1970-01-01 00:01:07  UDP       no         10.77.0.1:53 (DNS)
1970-01-01 00:01:08  ICMP      no         192.0.2.1
1970-01-01 00:01:10  ICMP      no         192.0.2.1
1970-01-01 00:01:11  TCP       yes        [2001:db8::1]:443
1970-01-01 00:01:12  TCP       no         [2001:db8::2]:443
1970-01-01 00:01:13  GREV0     no         192.0.2.9
1970-01-01 01:00:00  TCP       yes        192.0.2.1:9001
";
    assert_eq!(output, expected);
}

#[test]
fn traffic_says_when_there_is_none_and_when_the_record_is_damaged() {
    let net = DevNet::new();
    net.record(&[]);
    let (ok, output, _) = net.traffic_with_curl(SEND_RELAYS);
    assert!(ok);
    assert_eq!(output, "bob has contacted nothing since it started\n");

    let packet = ipv4(1, "192.0.2.1", &ping(1));
    net.record(&[(0, packet.clone()), (1, packet)]);
    let record = net.dir.path().join("bob/traffic.pcap");
    let content = fs::read(&record).unwrap();
    fs::write(&record, &content[..content.len() - 4]).unwrap();
    let (ok, _, error) = net.traffic_with_curl(SEND_RELAYS);
    assert!(!ok);
    assert!(error.contains("incomplete"), "{error}");
}

#[test]
fn the_relay_list_is_updated_hourly_and_never_missing() {
    let net = DevNet::new();
    net.record(&[(0, ipv4(TCP, "192.0.2.1", &segment(TCP, 5000, 9001)))]);

    // Without a list, every address would look like it isn't a relay.
    for broken in ["exit 1", "echo '{\"relays\":[]}'"] {
        let (ok, output, error) = net.traffic_with_curl(broken);
        assert!(!ok);
        assert_eq!(output, "");
        assert!(error.contains("couldn't download the list"), "{error}");
    }

    let (ok, listed, error) = net.traffic_with_curl(SEND_RELAYS);
    assert!(ok, "{error}");
    assert!(listed.contains("yes"), "{listed}");
    // It also has the relays that Arti contacts first, which are about 200.
    let relays = fs::read_to_string(net.dir.path().join("relays")).unwrap();
    assert!(relays.lines().count() > 100, "{relays}");
    // A new list isn't downloaded again.
    let (ok, output, error) = net.traffic_with_curl("exit 1");
    assert!(ok);
    assert_eq!((output, error.as_str()), (listed.clone(), ""));

    let list = fs::File::open(net.dir.path().join("relays")).unwrap();
    let old = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    list.set_modified(old).unwrap();
    let (ok, output, error) = net.traffic_with_curl("exit 1");
    assert!(ok);
    assert_eq!(output, listed);
    assert!(error.contains("warning: couldn't update"), "{error}");
}

#[test]
fn nodes_are_separate_from_each_other_and_from_the_developer() {
    let net = DevNet::started();

    // Settings that would lead back to the developer's files if a node got them.
    let developer = tempfile::tempdir().unwrap();
    let mut command = net.command(&["shell", "bob"]);
    for variable in ["HOME", "GITTORRENT_HOME", "XDG_CONFIG_HOME"] {
        command.env(variable, developer.path());
    }
    command.env("GIT_CONFIG_GLOBAL", developer.path().join("gitconfig"));
    let (_, output, error) = run(
        command,
        "git config --global user.name Changed
         git config --global user.name
         printf 'Bob\\nsecret\\nsecret\\n' | gittorrent identity create
         hostname",
    );
    assert_eq!(error, "");
    assert!(output.starts_with("Changed\n"), "{output}");
    assert!(output.contains("Created your identity."), "{output}");
    assert!(output.ends_with("bob\n"), "{output}");
    assert_eq!(fs::read_dir(developer.path()).unwrap().count(), 0);

    assert_eq!(
        net.shell("alice", "git config --global user.name"),
        "alice\n"
    );
    let (ok, _, error) = net.run(&["shell", "alice"], "gittorrent identity show");
    assert!(!ok);
    assert!(error.contains("there is no identity yet"), "{error}");

    let pings = "for address in 1.1.1.1 10.77.0.11 10.77.0.13; do
        ping -c 1 -W 3 $address >/dev/null && echo $address; done";
    assert_eq!(net.shell("bob", pings), "1.1.1.1\n");

    // Their files stay when they stop.
    let show = "gittorrent identity show";
    let identity = net.shell("bob", show);
    net.succeed(&["stop"]);
    net.assert_fails(&["shell", "bob"], "bob isn't running");
    net.succeed(&["start"]);
    assert_eq!(net.shell("bob", show), identity);
}

#[test]
fn a_node_can_be_cut_off_from_the_internet_or_only_from_tor() {
    let net = DevNet::started();
    // `cargo audit` needs this website too, so the checks depend on only one.
    let website = "curl --silent --head --max-time 10 https://github.com | grep -c '^HTTP.* 200'";
    let both = ("bob", connect(RELAY) + website);
    let check = || net.shell(both.0, &both.1);
    assert_eq!(check(), "connected\n1\n");

    net.succeed(&["block-tor", "bob"]);
    assert_eq!(check(), "blocked\n1\n");
    assert_eq!(net.shell("alice", &connect(RELAY)), "connected\n");
    net.succeed(&["unblock-tor", "bob"]);
    assert_eq!(check(), "connected\n1\n");

    net.succeed(&["offline", "bob"]);
    assert_eq!(check(), "blocked\n0\n");
    assert_eq!(net.shell("alice", &connect(RELAY)), "connected\n");
    net.succeed(&["online", "bob"]);
    assert_eq!(check(), "connected\n1\n");
}

#[test]
fn traffic_includes_attempts_that_were_blocked() {
    let net = DevNet::started();
    net.shell("bob", "ping -c 1 -W 1 10.77.0.11");
    net.succeed(&["offline", "bob"]);
    net.shell("bob", &connect(RELAY));
    // Nodes have no IPv6 internet, but a leak over IPv6 must still show up.
    net.shell("bob", &connect(("2606:4700::1111", 443)));
    net.shell("bob", "getent hosts example.com");

    let traffic = net.traffic("bob");
    assert_eq!(
        traffic[..4],
        [
            "ICMP no 10.77.0.11",
            "TCP yes 217.196.147.77:443",
            "TCP no [2606:4700::1111]:443",
            "UDP no 10.77.0.1:53 (DNS)",
        ]
    );
    let (_, output, _) = net.run(&["traffic", "alice"], "");
    assert_eq!(output, "alice has contacted nothing since it started\n");
}

#[test]
fn a_node_cannot_undo_what_was_done_to_it() {
    let net = DevNet::started();
    net.succeed(&["offline", "bob"]);
    net.run(&["shell", "bob"], "nft flush ruleset; umount /run");
    assert_eq!(net.shell("bob", &connect(RELAY)), "blocked\n");
}

/// Shell commands that share the repo in the current folder with its history as it is. They
/// print what `init` asks only if it fails.
const INIT: &str = "{ echo publish | gittorrent init 2>~/asked || { cat ~/asked >&2; false; }; }";

/// Shell commands that create a repo in `folder` and share it.
fn share(folder: &str) -> String {
    format!(
        "git init --quiet {folder} && cd {folder} &&
         git commit --quiet --allow-empty --message={folder} && {INIT}; cd ~\n"
    )
}

fn urls(output: &str) -> Vec<&str> {
    let urls = output.lines().filter_map(|line| line.strip_prefix("URL: "));
    urls.collect()
}

/// Checks that a node contacted something, and nothing but Tor relays.
fn assert_used_only_tor(net: &DevNet, node: &str) {
    let traffic = net.traffic(node);
    assert!(!traffic.is_empty());
    for line in traffic {
        assert!(line.starts_with("TCP yes "), "{node}: {line}");
    }
}

#[test]
fn repos_can_be_reached_through_tor_while_their_node_runs() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &(share("one") + &share("two")));
    let urls = urls(&shared);
    let [one, two] = urls[..] else {
        panic!("{shared}")
    };
    let onion = |url: &str| url.split_once("?peer=").unwrap().1.to_owned();
    assert_ne!(onion(one), onion(two));

    let list = |url| format!("git ls-remote '{url}'\n");
    let expected = |folder| {
        let hash = net.shell("alice", &format!("git -C {folder} rev-parse main"));
        let hash = hash.trim();
        format!("{hash}\tHEAD\n{hash}\trefs/heads/main\n")
    };
    let (first, second) = (expected("one"), expected("two"));
    assert_eq!(
        net.shell("bob", &(list(one) + &list(two))),
        format!("{first}{second}")
    );
    assert_used_only_tor(&net, "alice");

    // Only the owner can read any keys, including those of the onion addresses.
    let keys = "cd ~/.local/share/gittorrent && find . -type f -path '*key*' && test -s identity";
    assert!(!net.shell("alice", keys).is_empty());
    let shared_with_others = "cd ~/.local/share/gittorrent &&
        find . -mindepth 1 '(' -path './*' ! -path './*/*' -o -path '*key*' -o -name socket ')' -perm /077";
    assert_eq!(net.shell("alice", shared_with_others), "");

    net.succeed(&["stop", "alice"]);
    net.assert_fails(&["shell", "alice"], "alice isn't running");
    let (ok, output, error) = net.run(&["shell", "bob"], &list(one));
    assert!(!ok);
    assert_eq!(output, "");
    assert!(error.contains("error: couldn't reach anyone"), "{error}");

    // Alice's daemon needs no command to serve her repos again.
    net.succeed(&["start", "alice"]);
    assert_eq!(net.shell("bob", &list(one)), first);
    let again = net.shell("alice", "cd one && gittorrent init");
    assert!(again.contains(&format!("URL: {one}\n")), "{again}");
    // But it forgot the passphrase.
    let push = "cd one && git commit --quiet --allow-empty --message=new && git push origin main";
    let (ok, _, error) = net.run(&["shell", "alice"], push);
    assert!(!ok);
    assert!(error.contains("error: your key is locked"), "{error}");
    assert_eq!(net.shell("bob", &list(one)), first);
    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");
}

#[test]
fn a_repo_can_be_cloned_only_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let files = "git init --quiet repo && cd repo && head -c 1000000 /dev/urandom > file &&
        git add . && git commit --quiet --message=files && git tag v1 && ";
    let shared = net.shell("alice", &format!("{files}{INIT}"));
    let clone = format!("git clone '{}'", urls(&shared)[0]);

    // Bob has no identity, and cloning has to start his daemon.
    let stop = "kill $(cat ~/.local/share/gittorrent/daemon/pid) && sleep 1; pgrep gittorrent";
    let (_, output, _) = net.run(&["shell", "bob"], stop);
    assert_eq!(output, "");
    let (ok, _, error) = net.run(&["shell", "bob"], &format!("{clone} copy"));
    assert!(ok, "{error}");
    assert!(error.contains("Downloaded 1.0 MB from 1 peer."), "{error}");
    let list = |folder| {
        format!(
            "cd {folder} && git fsck --strict && git log --format=%H &&
             git tag && git branch --show-current && sha256sum file"
        )
    };
    let copy = net.shell("bob", &list("copy"));
    assert_eq!(copy, net.shell("alice", &list("repo")));
    assert_eq!(copy.lines().count(), 4, "{copy}");

    // Now carol can't reach the founder's node, and bob can't use Tor.
    net.succeed(&["stop", "alice"]);
    net.succeed(&["block-tor", "bob"]);
    let clone = format!("{clone} failed; echo $?; ls -d failed");
    let start = Instant::now();
    std::thread::scope(|scope| {
        for node in ["bob", "carol"] {
            let (net, clone) = (&net, &clone);
            scope.spawn(move || {
                let (_, output, error) = net.run(&["shell", node], clone);
                assert_eq!(output, "128\n", "{node}: {error}");
                assert!(error.contains("error: couldn't reach"), "{node}: {error}");
            });
        }
    });
    assert!(start.elapsed() < Duration::from_secs(180));
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

/// Runs commands in several terminals at the same time.
fn at_once<const N: usize>(
    commands: [(&str, String); N],
    net: &DevNet,
) -> Vec<(bool, String, String)> {
    std::thread::scope(|scope| {
        let running = commands
            .map(|(node, commands)| scope.spawn(move || net.run(&["shell", node], &commands)));
        running.map(|result| result.join().unwrap()).into()
    })
}

/// What `gittorrent status` shows about the repo at `url`.
fn section<'a>(status: &'a str, url: &str) -> &'a str {
    let id = &url["gittorrent://".len()..][..64];
    let start = status.find(&format!("Repo {id}\n")).expect(status);
    status[start..].split("\n\n").next().unwrap()
}

/// The circuits that `gittorrent status --verbose` lists for a repo and purpose.
fn circuits(status: &str, url: &str, purpose: &str) -> Vec<String> {
    let lines = section(status, url).lines();
    let lines = lines.filter(|line| line.contains(purpose));
    let ids = lines.map(|line| line.split_whitespace().next().unwrap().to_owned());
    ids.collect()
}

#[test]
fn status_shows_the_connection_to_tor_and_the_circuits_used() {
    let net = DevNet::started();
    // Nothing has needed Tor yet, and asking doesn't change that.
    let status = |node| net.shell(node, "gittorrent status --verbose");
    let unused = "Daemon: running\nTor:    not connected, because there is no repo";
    assert!(status("alice").starts_with(unused));
    let (_, output, _) = net.run(&["traffic", "alice"], "");
    assert_eq!(output, "alice has contacted nothing since it started\n");

    let fingerprint = net.create_identity("alice");
    let shared = at_once(["one", "two"].map(|folder| ("alice", share(folder))), &net);
    let urls: Vec<_> = shared
        .iter()
        .map(|(_, shared, _)| urls(shared)[0])
        .collect();

    // While bob clones both, carol tries it without Tor.
    net.succeed(&["block-tor", "carol"]);
    let clone = |url, folder| ("bob", format!("git clone --quiet '{url}' {folder}"));
    let list = format!("git ls-remote '{}' >&2; gittorrent status", urls[0]);
    let results = at_once(
        [
            clone(urls[0], "one"),
            clone(urls[1], "two"),
            ("carol", list),
        ],
        &net,
    );
    for (ok, _, error) in &results[..2] {
        assert!(ok, "{error}");
    }
    let status_of_carol = &results[2].1;
    let reason = "can't connect to the Tor network. Check the internet connection";
    let blocked = format!("\nTor:    not connected: {reason}");
    assert!(status_of_carol.contains(&blocked), "{status_of_carol}");
    let (_, problems) = status_of_carol
        .split_once("Recent problems:\n")
        .expect(status_of_carol);
    assert!(problems.contains(reason), "{status_of_carol}");

    let signed = format!("number 1, signed by {}\n", fingerprint.trim());
    for (node, purposes) in [
        ("alice", &["  answering a peer, "][..]),
        (
            "bob",
            &["  getting the official state, ", "  downloading, "],
        ),
    ] {
        let status = status(node);
        assert!(
            status.starts_with("Daemon: running\nTor:    connected\n"),
            "{status}"
        );
        assert_eq!(status.matches(&signed).count(), 2, "{status}");
        let mut all = Vec::new();
        for url in &urls {
            // Bob shares them too, but at addresses of his own.
            let is_alices = status.contains(&format!("  URL: {url}\n"));
            assert_eq!(is_alices, node == "alice", "{status}");
            for purpose in purposes {
                let found = circuits(&status, url, purpose);
                assert!(!found.is_empty(), "{purpose}: {status}");
                all.extend(found);
            }
        }
        // No circuit is used twice.
        let count = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), count, "{status}");
    }

    // Arti itself doesn't notice that an open connection stopped working.
    net.succeed(&["offline", "alice"]);
    let offline = status("alice");
    assert!(offline.contains(&blocked), "{offline}");
    net.succeed(&["online", "alice"]);
    let start = Instant::now();
    while !status("alice").contains("\nTor:    connected\n") {
        assert!(start.elapsed() < Duration::from_secs(120));
    }

    let stop = "kill $(cat ~/.local/share/gittorrent/daemon/pid) && sleep 1; gittorrent status";
    let stopped = net.shell("bob", &format!("{stop}; pgrep gittorrent"));
    assert!(stopped.starts_with("Daemon: not running."), "{stopped}");
    assert!(stopped.ends_with("when it stops\n"), "{stopped}");
}

/// Leaves out the random part of each onion address, which could contain a short name
/// by chance.
fn without_onion_addresses(message: &[u8]) -> Vec<u8> {
    let mut left = Vec::new();
    for &byte in message {
        left.push(byte);
        if left.ends_with(b".onion") && left.len() >= 62 {
            left.truncate(left.len() - 62);
        }
    }
    left
}

/// Checks that nothing that the test peer saved tells which node or computer it
/// came from, or when. The fingerprints are of those who made commits.
fn assert_says_nothing_about_nodes(net: &DevNet, fingerprints: &[String]) {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut secrets: Vec<Vec<u8>> = [
        "alice",
        "bob",
        "carol",
        "10.77.0.",
        "Linux",
        "linux",
        release.trim(),
        env!("CARGO_PKG_VERSION"),
    ]
    .map(|text| text.as_bytes().to_owned())
    .into();
    // Their IP addresses could also be sent as four bytes.
    secrets.extend([11, 12, 13].map(|last| vec![10, 77, 0, last]));

    let mut messages = Vec::new();
    for run in fs::read_dir(net.dir.path().join("testpeer/messages")).unwrap() {
        for file in fs::read_dir(run.unwrap().path()).unwrap() {
            let file = file.unwrap().path();
            // The other files say the same in readable form, where a key's
            // fingerprint could contain a short name by chance.
            if file.extension().unwrap() == "bin" {
                messages.push((file.display().to_string(), fs::read(&file).unwrap()));
            }
        }
    }
    // Their names start with the order in which they arrived.
    messages.sort();

    // Requests for chunks have the same ending.
    let is_chunk = |name: &str| name.ends_with("-chunk.bin") && !name.contains("-request-for-");
    let chunks = messages.iter().filter(|(name, _)| is_chunk(name));
    let objects = git_objects(chunks.map(|(_, message)| &message[..]));
    let mut objects = String::from_utf8_lossy(&objects).into_owned();
    assert_times_are_hidden(&objects);
    for fingerprint in fingerprints {
        let author = format!("author Nickname <{fingerprint}@gittorrent.invalid> ");
        assert!(objects.contains(&author), "{objects}");
        objects = objects.replace(fingerprint, "");
    }
    messages.push(("git objects".to_owned(), objects.into_bytes()));

    for (name, message) in &messages {
        let message = without_onion_addresses(message);
        for secret in &secrets {
            let found = message.windows(secret.len()).any(|part| part == secret);
            assert!(!found, "{name}: {}", String::from_utf8_lossy(secret));
        }
    }
}

#[test]
fn the_test_peer_shows_what_nodes_send_through_tor_and_misbehaves() {
    let net = DevNet::started();
    let mut shared = String::new();
    let mut fingerprints = Vec::new();
    let made_up = MADE_UP.map(|(name, value)| format!("export {name}='{value}'\n"));
    // Each of them answers the test peer, and asks it for the other's repo.
    for (from, to) in [("alice", "bob"), ("bob", "alice")] {
        fingerprints.push(net.create_identity(from).trim().to_owned());
        shared = net.shell(from, &(made_up.concat() + &share("repo")));
        net.shell(
            from,
            "cd repo && git commit --quiet --allow-empty --message=new &&
             git push --quiet origin main",
        );
        let peer = net.test_peer(&[urls(&shared)[0]]);
        let clone = format!("git clone --quiet '{}' copy", peer.url);
        assert_eq!(
            net.shell(to, &format!("{clone} && git -C copy rev-parse HEAD")),
            net.shell(from, "git -C repo rev-parse main")
        );
        let printed = peer.stop(&net);
        for name in [
            "records",
            "peers",
            "manifest",
            "chunk",
            "request-for-records",
            "request-for-peers",
            "request-for-manifest",
            "request-for-chunk",
        ] {
            // Such as "Received 0004-chunk:".
            let mut received = printed.lines().filter_map(|line| {
                let (_, received) = line.strip_prefix("Received ")?.split_once('-')?;
                received.strip_suffix(':')
            });
            assert!(
                received.any(|received| received == name),
                "{name}: {printed}"
            );
        }
        assert_used_only_tor(&net, "testpeer");
    }

    let peer = net.test_peer(&["--misbehave", "changed-state", urls(&shared)[0]]);
    let clone = format!("git clone '{}' copy; echo $?; ls -d copy", peer.url);
    let (_, output, error) = net.run(&["shell", "carol"], &clone);
    assert_eq!(output, "128\n", "{error}");
    assert!(error.contains("the state isn't a valid one"), "{error}");
    let printed = peer.stop(&net);
    assert!(printed.contains("Sending a changed state: "), "{printed}");

    assert_says_nothing_about_nodes(&net, &fingerprints);
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn only_a_maintainers_push_changes_what_others_get_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    net.shell("bob", &format!("git clone --quiet '{url}' copy"));
    net.shell(
        "alice",
        "cd repo && git commit --quiet --allow-empty --message=new && git tag v1 &&
         git push --quiet origin main && git push --quiet origin main:side v1",
    );

    // Carol is new, and sees everything that was pushed.
    net.shell("carol", &format!("git clone --quiet '{url}' copy"));
    let hashes = |refs| format!("git rev-parse {refs}");
    let copied = net.shell(
        "carol",
        &(String::from("cd copy && ") + &hashes("HEAD origin/side v1")),
    );
    let pushed = net.shell(
        "alice",
        &(String::from("cd repo && ") + &hashes("main main v1")),
    );
    assert_eq!(copied, pushed);
    let state = format!(
        "  Official state:  number 3, signed by {}\n",
        fingerprint.trim()
    );
    let status = net.shell("carol", "gittorrent status");
    assert!(status.contains(&state), "{status}");

    // She can't change it.
    // If alice's node is slow, only bob's may answer in time, which can still have an old
    // state. Then there is a warning, but the hashes must be the same.
    let list = |node| {
        let (ok, output, error) = net.run(&["shell", node], "cd copy && git ls-remote origin");
        assert!(ok, "{error}");
        output
    };
    let listed = list("carol");
    assert!(
        listed.starts_with(pushed.lines().next().unwrap()),
        "{listed}"
    );
    net.create_identity("carol");
    let push = "cd copy &&
        git commit --quiet --allow-empty --message=mine && git push --force origin main";
    let (ok, _, error) = net.run(&["shell", "carol"], push);
    assert!(!ok);
    assert!(error.contains("error: you aren't a maintainer"), "{error}");
    assert_eq!(list("carol"), listed);

    // Neither can the test peer, which bob asks along with alice.
    let peer = net.test_peer(&["--misbehave", "forged-state", url]);
    let (_, address) = peer.url.split_once("?peer=").unwrap();
    let set = format!("cd copy && git remote set-url origin '{url}&peer={address}'");
    net.shell("bob", &set);
    let reason = format!("dropped the peer {address}: the state isn't a valid one signed");
    // Once alice answered, bob waits only 20 more seconds for the test peer, which can take
    // longer through Tor. Then he has to ask again.
    let start = Instant::now();
    let status = loop {
        assert_eq!(list("bob"), listed);
        net.shell("bob", "cd copy && git fetch --quiet");
        let status = net.shell("bob", "gittorrent status");
        if status.contains(&reason) {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(300), "{status}");
    };
    assert!(status.contains(&state), "{status}");
    let printed = peer.stop(&net);
    assert!(
        printed.contains("Sending a forged state: number 4"),
        "{printed}"
    );
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_clone_stays_available_through_tor_after_the_founder_left() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let hash = net.shell("alice", "git -C repo rev-parse main");
    let create = r"printf 'Quiet-Reader\nsecret\nsecret\n' | gittorrent identity create";
    let created = net.shell("bob", create);
    let fingerprint = created
        .lines()
        .find_map(|line| line.strip_prefix("Fingerprint: "))
        .expect(&created);
    let clone = |url: &str| format!("git clone --quiet '{url}' copy && git -C copy rev-parse HEAD");
    assert_eq!(net.shell("bob", &clone(urls(&shared)[0])), hash);

    // Bob's terminal is closed by now, and only his node has the repo.
    net.succeed(&["stop", "alice"]);
    let status = net.shell("bob", "gittorrent status");
    let url = status.lines().find_map(|line| line.strip_prefix("  URL: "));
    let url = url.expect(&status);
    assert_eq!(net.shell("carol", &clone(url)), hash);

    let printed = net.test_peer(&[url]).stop(&net);
    assert!(printed.contains("-chunk:\n"), "{printed}");
    let messages = net.dir.path().join("testpeer/messages/1");
    let mut searched = 0;
    for file in fs::read_dir(messages).unwrap() {
        let message = fs::read(file.unwrap().path()).unwrap();
        for secret in ["Quiet-Reader", fingerprint] {
            let mut parts = message.windows(secret.len());
            assert!(!parts.any(|part| part == secret.as_bytes()), "{secret}");
        }
        searched += 1;
    }
    assert!(searched >= 6, "{searched}");
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn an_unseeded_repo_is_gone_from_its_node_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let files = "git init --quiet repo && cd repo && head -c 2000000 /dev/urandom > file &&
        git add . && git commit --quiet --message=files && ";
    let shared = net.shell("alice", &format!("{files}{INIT}; cd ~\n{}", share("other")));
    let [repo, other] = urls(&shared)[..] else {
        panic!("{shared}")
    };
    let id = |url: &str| url["gittorrent://".len()..][..64].to_owned();
    let hash = net.shell("alice", "git -C repo rev-parse main");
    net.shell("bob", &format!("git clone --quiet '{repo}' copy"));
    let status = net.shell("bob", "gittorrent status");
    let old_url = field(&status, "URL").to_owned();
    let clone = |url: &str, folder: &str| {
        format!("git clone --quiet '{url}' {folder} && git -C {folder} rev-parse HEAD")
    };
    assert_eq!(net.shell("carol", &clone(&old_url, "before")), hash);
    // Otherwise, she could get it from her own node later.
    net.shell("carol", &format!("gittorrent unseed {}", id(repo)));

    // Every file with the repo's ID in its name or contents, such as the key of its
    // address.
    let left = |url| {
        let id = id(url);
        format!(
            "cd ~/.local/share/gittorrent && find . -name '*{id}*' && grep -rlsF -D skip {id} ."
        )
    };
    let count = |node, url| net.shell(node, &left(url)).lines().count();
    let size = "du -sk ~/.local/share/gittorrent/repos | cut -f 1";
    let size = || -> u32 { net.shell("bob", size).trim().parse().unwrap() };
    let working_repo = "cd copy && git fsck --strict && git for-each-ref && sha256sum file &&
        git status --porcelain";
    let before = net.shell("bob", working_repo);
    assert!(count("bob", repo) >= 2);
    assert!(size() > 1900);

    // Bob knows that alice has it too. Nobody but her has the other one.
    let unseed = |url| format!("gittorrent unseed {}", id(url));
    let refused = unseed(other) + " </dev/null";
    let results = at_once([("bob", unseed(repo)), ("alice", refused)], &net);
    let (ok, output, error) = &results[0];
    assert!(ok, "{error}");
    assert!(
        output.contains("Copies that others have remain"),
        "{output}"
    );
    assert!(
        output.contains(repo.split_once("?peer=").unwrap().1),
        "{output}"
    );
    assert!(!output.contains("Warning"), "{output}");
    let (ok, output, error) = &results[1];
    assert!(!ok, "{output}");
    assert!(output.contains("the repo is lost"), "{output}");
    assert!(error.contains("nothing was changed"), "{error}");
    assert!(count("alice", other) >= 2);
    net.shell("alice", &format!("echo yes | {}", unseed(other)));
    assert_eq!(count("alice", other), 0);

    let assert_gone = || {
        let status = net.shell("bob", "gittorrent status --verbose");
        assert!(status.contains("This node has no repos yet"), "{status}");
        assert!(!status.contains(&id(repo)), "{status}");
        assert_eq!(count("bob", repo), 0);
        assert!(size() < 100);
        assert_eq!(net.shell("bob", working_repo), before);
    };
    let assert_unreachable = |(ok, output, error): &(bool, String, String)| {
        assert!(!ok, "{output}");
        assert!(error.contains("error: couldn't reach anyone"), "{error}");
    };
    assert_gone();
    assert_unreachable(&net.run(&["shell", "carol"], &clone(&old_url, "failed")));
    net.succeed(&["stop", "bob"]);
    net.succeed(&["start", "bob"]);
    assert_gone();

    // Only the user brings it back, at another address. Alice's is still there.
    let fetch = "cd copy && git fetch".to_owned();
    let results = at_once([("bob", fetch), ("carol", clone(&old_url, "failed"))], &net);
    let (ok, _, error) = &results[0];
    assert!(ok, "{error}");
    assert!(
        error.contains("This computer now shares the repo too"),
        "{error}"
    );
    assert_unreachable(&results[1]);
    let status = net.shell("bob", "gittorrent status");
    let new_url = field(&status, "URL");
    assert_ne!(new_url, old_url);
    net.succeed(&["stop", "alice"]);
    assert_eq!(net.shell("carol", &clone(new_url, "after")), hash);
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_stopped_daemon_stays_off_until_a_command_needs_it_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &(share("one") + &share("two")));
    let url = urls(&shared)[0];
    let hash = net.shell("alice", "git -C one rev-parse main");
    let repos = |status: &str| -> Vec<String> {
        let lines = status.lines();
        let lines = lines.filter(|line| line.starts_with("Repo ") || line.starts_with("  URL: "));
        lines.map(str::to_owned).collect()
    };
    let status = "gittorrent status";
    let before = repos(&net.shell("alice", status));
    assert_eq!(before.len(), 4);
    // Ends with the process IDs, if there are any.
    let and_list = |command: &str| format!("{command}; echo Processes:; pgrep gittorrent; true");
    let assert_off = |output: &str| assert!(output.ends_with("Processes:\n"), "{output}");

    let stopped = net.shell("alice", &and_list("gittorrent daemon stop"));
    assert!(stopped.starts_with("Stopped the daemon."), "{stopped}");
    assert_off(&stopped);
    let again = net.shell("alice", &and_list("gittorrent daemon stop"));
    assert!(again.starts_with("The daemon isn't running."), "{again}");
    assert_off(&again);

    let clone =
        |folder| format!("git clone --quiet '{url}' {folder} && git -C {folder} rev-parse HEAD");
    let start = Instant::now();
    let (ok, output, error) = net.run(&["shell", "carol"], &clone("failed"));
    assert!(!ok, "{output}");
    assert!(error.contains("error: couldn't reach anyone"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(180));

    let off = net.shell("alice", &and_list(status));
    assert!(off.starts_with("Daemon: not running."), "{off}");
    assert_eq!(repos(&off), before);
    assert_off(&off);

    let (ok, _, error) = net.run(&["shell", "alice"], "git -C two fetch");
    assert!(ok, "{error}");
    let on = net.shell("alice", status);
    assert!(on.starts_with("Daemon: running\n"), "{on}");
    assert_eq!(repos(&on), before);
    assert_eq!(net.shell("carol", &clone("copy")), hash);
    for node in ["alice", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn stopping_the_nodes_leaves_other_daemons_alone() {
    let home = tempfile::tempdir().unwrap();
    let gittorrent = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gittorrent"));
        command
            .args(args)
            .env("HOME", home.path())
            .env_remove("GITTORRENT_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let is_running = || {
        let (ok, output, error) = run(gittorrent(&["status"]), "");
        assert!(ok, "{error}");
        output.starts_with("Daemon: running\n")
    };
    let net = DevNet::started();
    // It has no repos, so it doesn't connect to Tor.
    let mut daemon = gittorrent(&["daemon", "run"]).spawn().unwrap();
    while !is_running() {
        assert!(daemon.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }

    // Each node stops only its own.
    let stopped = net.shell("alice", "gittorrent daemon stop; pgrep gittorrent; true");
    assert!(stopped.starts_with("Stopped the daemon."), "{stopped}");
    assert!(stopped.ends_with("such as: git fetch\n"), "{stopped}");
    let status = net.shell("bob", "gittorrent status");
    assert!(status.starts_with("Daemon: running\n"), "{status}");
    assert!(is_running());

    // From outside, the process IDs in the nodes' files mean other processes.
    let mut stop = gittorrent(&["daemon", "stop"]);
    stop.env("HOME", net.dir.path().join("bob/home"));
    let (ok, output, error) = run(stop, "");
    assert!(ok, "{error}");
    assert!(output.starts_with("Stopped the daemon."), "{output}");
    let status = net.shell("bob", "gittorrent status");
    assert!(status.starts_with("Daemon: not running."), "{status}");

    net.succeed(&["stop"]);
    assert!(is_running());
    let (ok, _, error) = run(gittorrent(&["daemon", "stop"]), "");
    assert!(ok, "{error}");
    assert!(daemon.wait().unwrap().success());
    assert!(!is_running());
}

#[test]
fn an_imported_identity_can_push_from_another_node_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let old_url = urls(&shared)[0];
    net.shell("alice", "gittorrent identity export backup");
    let home = |node: &str| net.dir.path().join(node).join("home");
    fs::copy(home("alice").join("backup"), home("carol").join("backup")).unwrap();

    let import = "echo secret | gittorrent identity import backup &&
        echo secret | gittorrent identity unlock";
    let imported = net.shell("carol", import);
    assert!(imported.contains(&fingerprint), "{imported}");
    let push = format!(
        "git clone --quiet '{old_url}' copy && cd copy &&
         git commit --quiet --allow-empty --message=new && git push origin main"
    );
    let (ok, _, error) = net.run(&["shell", "carol"], &push);
    assert!(ok, "{error}");
    assert!(
        error.contains("Published the official state number 2."),
        "{error}"
    );
    let (_, new_url) = error.split_once("at a new URL: ").expect(&error);
    let new_url = new_url.lines().next().unwrap();
    assert_ne!(new_url, old_url);

    // Everything is there without the old node.
    net.succeed(&["stop", "alice"]);
    let clone = format!("git clone --quiet '{new_url}' copy && git -C copy log --format=%s");
    assert_eq!(net.shell("bob", &clone), "new\nrepo\n");
    let status = net.shell("bob", "gittorrent status");
    let state = format!("  Official state:  number 2, signed by {fingerprint}\n");
    assert!(status.contains(&state), "{status}");
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_fetch_downloads_only_what_is_new_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let files = "git init --quiet repo && cd repo && head -c 1000000 /dev/urandom > file &&
        git add . && git commit --quiet --message=files && ";
    let shared = net.shell("alice", &format!("{files}{INIT}"));
    let clone = format!("git clone --quiet '{}' copy", urls(&shared)[0]);
    net.shell("bob", &clone);
    // Otherwise, his node can get it from alice's before he fetches.
    net.succeed(&["stop", "bob"]);
    let push = "cd repo && echo new > new && git add . && git commit --quiet --message=new &&
        git push --quiet origin main && git rev-parse main";
    let pushed = net.shell("alice", push);
    net.succeed(&["start", "bob"]);

    let run = |commands: &str| net.run(&["shell", "bob"], &format!("cd copy && {commands}"));
    let (ok, output, error) = run("git pull && git rev-parse main origin/main");
    assert!(ok, "{error}");
    assert!(output.ends_with(&pushed.repeat(2)), "{output}");
    let mut lines = error.lines();
    let summary = lines.find(|line| line.starts_with("Downloaded "));
    let summary = summary.expect(&error);
    assert!(summary.ends_with(" bytes from 1 peer."), "{summary}");
    let (ok, _, error) = run("git fetch");
    assert!(ok, "{error}");
    assert!(error.contains("Downloaded nothing"), "{error}");

    net.succeed(&["stop", "alice"]);
    let start = Instant::now();
    let list = "git for-each-ref; git status --porcelain";
    let (_, before, _) = run(list);
    let (ok, output, error) = run("git fetch");
    assert!(!ok, "{output}");
    assert!(error.contains("error: couldn't reach anyone"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(180));
    assert_eq!(run(list).1, before);
    for node in ["alice", "bob"] {
        assert_used_only_tor(&net, node);
    }
}

/// The command that a message tells the user to run.
#[track_caller]
fn advised<'a>(message: &'a str, start: &str) -> &'a str {
    let mut commands = message.lines().filter_map(|line| line.split_once("run: "));
    let command = commands.find_map(|(_, command)| command.starts_with(start).then_some(command));
    command.expect(message)
}

#[test]
fn submodules_and_lfs_files_never_bypass_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let library = net.shell("alice", &share("library"));
    let library = urls(&library)[0];
    // Example domains have no submodules or LFS files, but an attempt to connect to them
    // would be recorded.
    let create = format!(
        "git lfs install --skip-repo && git init --quiet repo && cd repo &&
         git lfs track '*.bin' && head -c 100000 /dev/urandom > large.bin &&
         git config --file .lfsconfig lfs.url https://lfs.example.com/repo &&
         commit=$(git -C ../library rev-parse main) &&
         for name in library website; do
             git update-index --add --cacheinfo 160000,$commit,$name
             git config --file .gitmodules submodule.$name.path $name
         done &&
         git config --file .gitmodules submodule.library.url '{library}' &&
         git config --file .gitmodules submodule.website.url https://example.com/website.git &&
         git add .gitmodules .gitattributes .lfsconfig large.bin &&
         git commit --quiet --message=files && {INIT}"
    );
    let shared = net.shell("alice", &create);
    let note = "The LFS files themselves are not shared";
    assert!(shared.contains(note), "{shared}");
    let url = urls(&shared)[0];

    // Git would go on to fetch the submodules by itself.
    net.shell("bob", "git lfs install --skip-repo");
    let clone = |options: &str| {
        let clone = format!("git clone {options} '{url}' copy; echo $?; ls copy");
        let (_, output, error) = net.run(&["shell", "bob"], &clone);
        (output, error)
    };
    let (output, error) = clone("--recurse-submodules");
    assert_eq!(output, "128\n", "{error}");
    let reason = "error: --recurse-submodules would fetch these submodules directly";
    assert!(error.contains(reason), "{error}");

    let website = "  https://example.com/website.git (in website)\n";
    let (output, error) = clone("");
    assert_eq!(output, "0\nlarge.bin\nlibrary\nwebsite\n", "{error}");
    assert!(error.contains(website), "{error}");
    assert!(
        error.contains("  https://lfs.example.com/repo\n"),
        "{error}"
    );
    let pointer = net.shell("bob", "head -n 1 copy/large.bin");
    assert_eq!(pointer, "version https://git-lfs.github.com/spec/v1\n");
    let command = format!("cd copy && {}", advised(&error, "git -c protocol."));
    let (ok, _, error) = net.run(&["shell", "bob"], &command);
    assert!(ok, "{error}");
    let head = |node, dir| net.shell(node, &format!("git -C {dir} rev-parse HEAD"));
    assert_eq!(head("bob", "copy/library"), head("alice", "library"));

    // LFS would contact its server before it uploads anything.
    let push =
        "cd repo && git config --file .gitmodules submodule.docs.url ssh://docs.example.com/x &&
        git add .gitmodules && git commit --quiet --message=docs && git push origin main";
    let (ok, _, error) = net.run(&["shell", "alice"], push);
    assert!(!ok);
    assert!(error.contains("error: Git LFS is set up"), "{error}");
    let command = advised(&error, "GIT_LFS_SKIP_PUSH=1 ");
    assert_eq!(command, "GIT_LFS_SKIP_PUSH=1 git push origin main");
    let (ok, _, error) = net.run(&["shell", "alice"], &format!("cd repo && {command}"));
    assert!(ok, "{error}");

    // Only the new one is worth a warning.
    let (ok, _, error) = net.run(&["shell", "bob"], "cd copy && git pull");
    assert!(ok, "{error}");
    assert!(
        error.contains("  ssh://docs.example.com/x (in docs)\n"),
        "{error}"
    );
    assert!(!error.contains("website"), "{error}");
    assert!(!error.contains("lfs.example.com"), "{error}");

    // Without a server of its own, LFS would look up the host `gittorrent`. A clone never
    // downloads LFS files, but the library that gets them here was shared with `init`.
    let pull = format!(
        "git clone --quiet '{library}' second && cd second && git lfs track '*.bin' &&
         head -c 100000 /dev/urandom > large.bin && git add . &&
         git commit --quiet --message=lfs && GIT_LFS_SKIP_PUSH=1 git push --quiet origin main &&
         cd ../library && git pull --quiet origin main && head -n 1 large.bin"
    );
    let (ok, output, error) = net.run(&["shell", "alice"], &pull);
    assert!(ok, "{error}");
    let pointer = "version https://git-lfs.github.com/spec/v1\n";
    assert!(output.ends_with(pointer), "{output}");
    let warning = "warning: this repo has Git LFS files, but doesn't say which server";
    assert!(error.contains(warning), "{error}");

    // What an ordinary partial clone is missing isn't downloaded either.
    let partial = "git init --quiet full && cd full && git config uploadpack.allowFilter true &&
        for text in one two; do echo $text > file; git add file; git commit --quiet --message=$text; done
        cd ~ && git clone --quiet --filter=blob:none \"file://$PWD/full\" partial && cd partial &&
        git remote set-url origin https://example.com/full.git && gittorrent init";
    let (ok, _, error) = net.run(&["shell", "alice"], partial);
    assert!(!ok);
    assert!(error.contains("cloned with --filter"), "{error}");

    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");
    // This shows that LFS was able to connect, and that it would have been seen.
    net.run(&["shell", "bob"], "cd copy && git lfs pull --exclude=");
    let traffic = net.traffic("bob");
    let is_direct = |line: &String| !line.starts_with("TCP yes ");
    assert!(traffic.iter().any(is_direct), "{traffic:?}");
}

#[test]
fn a_founder_chooses_how_to_share_the_history_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    // Five people, two branches, a file that was deleted, and a signed tag in a merge.
    let create = "ssh-keygen -q -t ed25519 -N '' -C real-key -f ~/key
        export TZ=Asia/Kolkata USER=real-user LOGNAME=real-user
        git init --quiet publish && cd publish &&
        git config gpg.format ssh && git config user.signingKey ~/key &&
        as() { git -c user.name=\"$1 Name\" -c user.email=$1@example.com \"${@:2}\"; } &&
        echo one > file && echo real-user > secret && git add . &&
        as First commit --quiet --message=one && as Tagger tag --annotate v1 --message=v1 &&
        git switch --quiet --create side && echo side > side && git add side && git rm --quiet secret &&
        as Second -c author.name='Author Name' commit --quiet --message=side &&
        as Merged tag --sign v2 --message=v2 && git switch --quiet main &&
        as First merge --quiet --no-ff --message='by mail@example.com' v2 && git tag --delete v2 &&
        cd ~ && for copy in squash scrub; do cp -r publish $copy; done";
    net.shell("alice", create);
    let people = [
        "Author Name <Second@example.com> (author)",
        "First Name <First@example.com> (author, committer)",
        "Merged Name <Merged@example.com> (tagger)",
        "Second Name <Second@example.com> (committer)",
        "Tagger Name <Tagger@example.com> (tagger)",
    ];
    let refs = "git for-each-ref --format='%(objectname) %(refname)' refs/heads refs/tags";
    let init = |folder: &str, answers: &str| {
        let command = format!(
            "export USER=real-user LOGNAME=real-user; cd {folder} &&
             printf '{answers}' | gittorrent init --all"
        );
        net.run(&["shell", "alice"], &command)
    };

    // Pressing Enter isn't a choice.
    let (ok, output, error) = init("squash", "\\n\\n");
    assert!(!ok);
    assert_eq!(output, "");
    assert_eq!(error.matches("Type squash, scrub or publish: ").count(), 3);
    assert!(error.contains("error: nothing was shared"), "{error}");
    for person in people {
        assert!(error.contains(&format!("  {person}\n")), "{error}");
    }
    for warning in [
        "added line secret:1: your username real-user\n",
        "message, line 1: the email address mail@example.com\n",
    ] {
        assert!(error.contains(warning), "{error}");
    }
    assert_eq!(net.shell("alice", "git -C squash remote"), "");
    let status = net.shell("alice", "gittorrent status");
    assert!(status.contains("This node has no repos yet"), "{status}");

    let ours = format!("Nickname <{}@gittorrent.invalid>", fingerprint.trim());
    let check = |choice: &str| {
        let before = net.shell("alice", &format!("cd {choice} && {refs}"));
        let (ok, shared, error) = init(choice, &format!("\\n{choice}\\n"));
        assert!(ok, "{error}");
        let url = urls(&shared)[0];
        let clone = format!(
            "git clone --quiet '{url}' {choice} && cd {choice} &&
             git ls-remote origin 'refs/*' | tr '\\t' ' '"
        );
        let listed = net.shell("bob", &clone);
        let after = net.shell("alice", &format!("cd {choice} && {refs}"));
        assert_eq!(listed, after);
        let raw = "git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' |
            grep -E '^(commit|tag) ' | while read kind hash; do git cat-file $kind $hash; echo; done";
        let raw = net.shell("bob", &format!("cd {choice} && {raw}"));
        let kept = "for-each-ref --format='%(objectname) %(refname)' refs/gittorrent";
        let kept = net.shell("alice", &format!("git -C {choice} {kept}"));
        if choice == "publish" {
            assert_eq!(after, before);
            assert!(raw.contains("tagger Merged Name"), "{raw}");
            assert_eq!(kept, "");
            return;
        }

        for person in people {
            let (person, _) = person.split_once(" (").unwrap();
            let (name, email) = person.split_once(" <").unwrap();
            assert!(!raw.contains(name), "{name}: {raw}");
            assert!(!raw.contains(email), "{email}: {raw}");
        }
        assert!(raw.contains(&ours), "{raw}");
        assert_times_are_hidden(&raw);
        let count = "for name in main origin/side; do git rev-list --count $name; done; git tag";
        let count = net.shell("bob", &format!("cd {choice} && {count}"));
        let expected = if choice == "squash" {
            "1\n1\n"
        } else {
            "3\n2\nv1\n"
        };
        assert_eq!(count, expected);
        let files = "git rev-parse main^{tree}";
        let files = |node| net.shell(node, &format!("cd {choice} && {files}"));
        assert_eq!(files("bob"), files("alice"));

        // The original history is still there, but only for alice.
        let (_, name) = shared.split_once(" is now ").unwrap();
        let (name, _) = name.split_once(". ").unwrap();
        let folder = name.strip_suffix("/heads/main").expect(name);
        assert_eq!(kept.replace(folder, "refs"), before);
        let push =
            format!("cd {choice} && git push origin {name}; echo $?; git push --mirror origin");
        let (ok, output, error) = net.run(&["shell", "alice"], &push);
        assert!(!ok);
        assert_eq!(output, "1\n", "{error}");
        assert!(error.contains("this is the original history"), "{error}");
        net.shell("bob", &format!("git -C {choice} fetch --quiet"));
        for line in before.lines() {
            let (old, _) = line.split_once(' ').unwrap();
            let look = format!("git -C {choice} cat-file -e {old}");
            assert!(!net.run(&["shell", "bob"], &look).0, "{line}");
        }
        assert_eq!(
            net.shell(
                "bob",
                &format!("cd {choice} && git ls-remote origin 'refs/*' | tr '\\t' ' '")
            ),
            after
        );
    };
    std::thread::scope(|scope| {
        for choice in ["squash", "scrub", "publish"] {
            let check = &check;
            scope.spawn(move || check(choice));
        }
    });
    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");
}

/// How many new states and patches the test peer was offered.
fn offers(net: &DevNet) -> usize {
    let messages = net.dir.path().join("testpeer/messages/1");
    let files = fs::read_dir(messages).unwrap();
    let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.ends_with("-offer.bin")).count()
}

#[test]
fn identifying_commits_are_never_published_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    // Commits from before `init` are published as they are.
    let real = "export TZ=Asia/Kolkata GIT_AUTHOR_NAME='Real Name' GIT_AUTHOR_EMAIL=real@example.com \
        GIT_COMMITTER_NAME='Real Name' GIT_COMMITTER_EMAIL=real@example.com\n";
    let shared = net.shell("alice", &format!("{real}{}", share("repo")));
    let url = urls(&shared)[0];
    let peer = net.test_peer(&[url]);
    let (_, address) = peer.url.split_once("?peer=").unwrap();
    // Alice's node gives a push to everyone in the URL that it is for.
    let set = format!("git -C repo remote set-url origin '{url}&peer={address}'");
    net.shell("alice", &set);

    let commit = format!(
        "{real}cd repo && git commit --quiet --allow-empty --message=revealing &&
         git tag --annotate v1 --message=v1"
    );
    net.shell("alice", &commit);
    let list =
        "cd repo && git log --format='%H %an %ae %ad' && git rev-parse v1 && git ls-remote origin";
    let before = net.shell("alice", list);
    let push = "cd repo && git push origin main v1; echo $?";
    let (_, output, error) = net.run(&["shell", "alice"], push);
    assert_eq!(output, "1\n", "{error}");
    let person = "(revealing): another name or email: Real Name <real@example.com>\n";
    assert!(error.contains(person), "{error}");
    assert!(error.contains("  tag v1 ("), "{error}");
    let tag = "): another name or email: Real Name <real@example.com>, an exact time, the timezone +0530\n";
    assert!(error.contains(tag), "{error}");
    assert!(error.contains("run: gittorrent scrub"), "{error}");
    assert_eq!(net.shell("alice", list), before);
    assert_eq!(offers(&net), 0);

    // With the same changes under her own name, it works, although the first commit still
    // shows the other one.
    let clean = "cd repo && git commit --quiet --amend --allow-empty --reset-author --no-edit &&
        GIT_COMMITTER_DATE='2026-01-01T00:00:00Z' git tag --force --annotate v1 --message=v1 >/dev/null &&
        git push --quiet origin main v1 && git rev-parse HEAD v1";
    let (ok, pushed, error) = net.run(&["shell", "alice"], clean);
    assert!(ok, "{error}");
    assert_eq!(offers(&net), 1);
    let clone = format!(
        "git clone --quiet '{url}' copy && cd copy && git rev-parse HEAD v1 &&
         git log --format='%an %ae'"
    );
    let author = format!("Nickname {}@gittorrent.invalid", fingerprint.trim());
    let expected = format!("{pushed}{author}\nReal Name real@example.com\n");
    assert_eq!(net.shell("bob", &clone), expected);
    peer.stop(&net);
    for node in ["alice", "bob", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn scrubbed_commits_are_accepted_and_show_nothing_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    let real = "export TZ=Asia/Kolkata GIT_AUTHOR_NAME='Real Name' GIT_AUTHOR_EMAIL=real@example.com \
        GIT_COMMITTER_NAME='Real Name' GIT_COMMITTER_EMAIL=real@example.com\n";
    // Real details that are already published stay.
    let shared = net.shell("alice", &format!("{real}{}", share("repo")));
    let url = urls(&shared)[0];
    let commit = format!(
        "ssh-keygen -q -t ed25519 -N '' -C real-key -f ~/key
         {real}export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/dev/null
         cd repo && git config gpg.format ssh && git config user.signingKey ~/key &&
         git switch --quiet --create topic && echo topic > topic && git add topic &&
         git commit --quiet -S --message=topic && git tag --sign signed --message=signed &&
         git switch --quiet main && git merge --quiet --no-ff --message=merged signed &&
         echo one > file && git add file && git commit --quiet --message=file"
    );
    net.shell("alice", &commit);
    let push = "cd repo && git push --quiet origin main topic signed; echo $?";
    let (_, output, error) = net.run(&["shell", "alice"], push);
    assert_eq!(output, "1\n", "{error}");
    assert!(error.contains("run: gittorrent scrub"), "{error}");

    let look = "cd repo && git rev-parse main~2 && git status --porcelain && git diff &&
        git log --topo-order --format=%B main && git rev-parse main^{tree}";
    let change = "cd repo && echo two > file && echo new > staged && git add staged";
    net.shell("alice", change);
    let before = net.shell("alice", look);
    let scrubbed = net.shell("alice", "cd repo && gittorrent scrub");
    assert_eq!(net.shell("alice", look), before);
    for title in ["(topic)", "(merged)", "(file)", "tag signed ("] {
        assert!(scrubbed.contains(title), "{scrubbed}");
    }
    assert!(!scrubbed.contains("(repo)"), "{scrubbed}");
    let again = net.shell("alice", "cd repo && gittorrent scrub");
    assert!(again.starts_with("There is nothing to scrub"), "{again}");
    let (_, output, error) = net.run(&["shell", "alice"], push);
    assert_eq!(output, "0\n", "{error}");

    let raw = "for name in main main~ main~^2; do git cat-file commit $name; done; git cat-file tag signed";
    let clone = format!("git clone --quiet '{url}' copy && cd copy && {raw}");
    let (ok, copy, error) = net.run(&["shell", "bob"], &clone);
    assert!(ok, "{error}");
    assert_eq!(copy, net.shell("alice", &format!("cd repo && {raw}")));
    for secret in ["Real", "real@", "+0530", "SIGNATURE", "gpgsig", "mergetag"] {
        assert!(!copy.contains(secret), "{secret}: {copy}");
    }
    let author = format!("Nickname <{}@gittorrent.invalid> ", fingerprint.trim());
    assert_eq!(copy.matches(&author).count(), 7, "{copy}");
    let first = net.shell("bob", "git -C copy log -1 --format='%an %ae' main~2");
    assert_eq!(first, "Real Name real@example.com\n");
    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");
}

#[test]
fn a_push_asks_before_it_shows_identifying_text_through_tor() {
    let net = DevNet::started();
    let fingerprint = net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let peer = net.test_peer(&[url]);
    let (_, address) = peer.url.split_once("?peer=").unwrap();
    // Alice's node gives a push to everyone in the URL that it is for.
    let set = format!("git -C repo remote set-url origin '{url}&peer={address}'");
    net.shell("alice", &set);

    // The name of this computer is alice.
    let ours = format!("{}@gittorrent.invalid", fingerprint.trim());
    let user = "export USER=real-user LOGNAME=real-user\n";
    let commit = format!(
        "cd repo && echo 'by Nickname <{ours}>' > clean && git add clean && git commit --quiet --message=clean \\
             --trailer='Reviewed-by: Nickname <{ours}>' &&
         printf 'one\\nmail real@example.com\\n%s\\n' \"$HOME/file\" > file &&
         echo 'made on alice' > real-user.txt && git add . &&
         git commit --quiet --message=revealing --message='Ask me@example.com' \\
             --trailer='Co-authored-by: Real Name <name@example.com>'"
    );
    net.shell("alice", &commit);
    let list = format!("git ls-remote '{url}'");
    let before = net.shell("bob", &list);

    let push = "cd repo && git push origin main";
    let without_terminal = format!("{user}export GIT_TERMINAL_PROMPT=0\n{push}; echo $?");
    let (_, output, error) = net.run(&["shell", "alice"], &without_terminal);
    assert_eq!(output, "1\n", "{error}");
    assert!(error.contains("there is no terminal to ask in"), "{error}");
    let home = net.shell("alice", "echo $HOME").to_lowercase();
    let expected = format!(
        " (revealing):
    added line file:3: your home folder {}
    filename real-user.txt: your username real-user
    added line real-user.txt:1: this computer's name alice
    message, line 5: the identity trailer Co-authored-by: Real Name <name@example.com>
    message, line 3: the email address me@example.com
    added line file:2: the email address real@example.com
Another commit",
        home.trim()
    );
    assert!(error.contains(&expected), "{error}");
    assert!(!error.contains("(clean)"), "{error}");
    assert_eq!(net.shell("bob", &list), before);

    let answer = |answer: &str| {
        let command = format!(
            "{user}echo {answer} | script --quiet --return --command '{push}' /dev/null; echo $?"
        );
        net.shell("alice", &command)
    };
    let shown = answer("no").replace('\r', "");
    assert!(shown.contains(&expected), "{shown}");
    assert!(shown.contains("type yes: "), "{shown}");
    assert!(shown.contains("so nothing was published"), "{shown}");
    assert!(shown.ends_with("\n1\n"), "{shown}");
    assert_eq!(net.shell("bob", &list), before);
    assert_eq!(offers(&net), 0);

    let shown = answer("yes");
    assert!(
        shown.contains("Published the official state number 2"),
        "{shown}"
    );
    assert!(shown.ends_with("\n0\n"), "{shown}");
    assert_eq!(offers(&net), 1);
    let main = net.shell("alice", "git -C repo rev-parse main");
    let after = net.shell("bob", &list);
    assert!(after.contains(main.trim()), "{after}");
    peer.stop(&net);
    for node in ["alice", "bob", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

/// Runs commands in a node's terminal until `gittorrent status` there contains this.
fn wait_for_status(net: &DevNet, node: &str, commands: &str, expected: &str) -> String {
    let start = Instant::now();
    loop {
        let status = net.shell(node, &format!("{commands}\ngittorrent status"));
        if status.contains(expected) {
            return status;
        }
        assert!(start.elapsed() < Duration::from_secs(300), "{status}");
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn a_patch_reaches_other_nodes_and_changes_nothing_official_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let clone = format!("git clone --quiet '{url}' copy");
    net.shell("bob", &clone);
    net.shell("carol", &clone);
    let list = "git -C copy ls-remote origin";
    let before = net.shell("carol", list);
    let stored = |node| {
        let status = net.shell(node, "gittorrent status");
        field(&status, "Stored patches").to_owned()
    };
    for node in ["alice", "bob", "carol"] {
        assert_eq!(stored(node), "0");
    }

    // Without an identity, nothing is submitted.
    let commit = "cd copy && echo new > file && git add file && git commit --quiet --message=new";
    net.shell("bob", commit);
    let submit = "cd copy && git push origin HEAD:refs/patches/new; echo $?";
    let (_, output, error) = net.run(&["shell", "bob"], submit);
    assert_eq!(output, "1\n", "{error}");
    assert!(error.contains("run: gittorrent identity create"), "{error}");

    // Neither is a commit with another name, a time and a timezone.
    let fingerprint = net.create_identity("bob");
    let real =
        "export TZ=Asia/Kolkata GIT_AUTHOR_NAME='Real Name' GIT_AUTHOR_EMAIL=real@example.com\n";
    let reveal = format!(
        "{real}cd copy && git -c core.hooksPath=/dev/null commit --quiet --amend --reset-author --no-edit"
    );
    net.shell("bob", &reveal);
    let (_, output, error) = net.run(&["shell", "bob"], submit);
    assert_eq!(output, "1\n", "{error}");
    assert!(error.contains("nothing was published"), "{error}");
    let person = "(new): another name or email: ";
    assert!(error.contains(person), "{error}");
    assert!(error.contains("Real Name <real@example.com>"), "{error}");
    assert!(error.contains("run: gittorrent scrub"), "{error}");
    for node in ["alice", "bob", "carol"] {
        assert_eq!(stored(node), "0");
    }

    net.shell("bob", "cd copy && gittorrent scrub");
    let (_, output, error) = net.run(&["shell", "bob"], submit);
    assert_eq!(output, "0\n", "{error}");
    let id = submitted(&error);
    assert_eq!(stored("bob"), "1");
    send_now(&net, "bob", id);
    assert_eq!(stored("bob"), "1");
    // Alice's node was the first that his knew, but carol's can have been faster.
    net.succeed(&["stop", "bob"]);
    let fetch = "git -C copy fetch --quiet";
    let has_one = "\n  Stored patches:  1\n";
    wait_for_status(&net, "carol", fetch, has_one);
    wait_for_status(&net, "alice", "git -C repo fetch --quiet", has_one);
    // Both have the same patch, exactly as bob signed it.
    let folder = "cd ~/.local/share/gittorrent/repos/*/patches && sha256sum * | sort";
    let files = net.shell("carol", folder);
    assert!(files.contains(id), "{files}");
    assert_eq!(files.lines().count(), 3, "{files}");
    assert_eq!(net.shell("alice", folder), files);

    // Nothing official has changed.
    assert_eq!(net.shell("carol", list), before);
    let status = net.shell("alice", "gittorrent status");
    let state = field(&status, "Official state");
    assert!(state.starts_with("number 1, "), "{status}");
    assert!(!status.contains(fingerprint.trim()), "{status}");
    assert!(status.contains("Recent problems: none"), "{status}");
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

/// The ID of the patch that a push submitted.
#[track_caller]
fn submitted(error: &str) -> &str {
    let (_, rest) = error.split_once("Submitted the patch ").expect(error);
    let (id, _) = rest.split_once('.').expect(error);
    assert_eq!(id.len(), 64, "{error}");
    id
}

/// Sends a patch that waits on this node, which someone else must take.
#[track_caller]
fn send_now(net: &DevNet, node: &str, id: &str) {
    let sent = net.shell(node, &format!("gittorrent patch send {id}"));
    let elsewhere = "Another computer has this patch too now";
    assert!(sent.starts_with(elsewhere), "{sent}");
}

/// Makes the node of a founder remember that the one at this URL shares the repo too. It asks
/// again if Tor is slow, because what nodes tell each other by themselves can take until the
/// next sync. While it is still asking, a push wouldn't go there yet.
#[track_caller]
fn introduce(net: &DevNet, founder: &str, url: &str) {
    let (_, address) = url.split_once("?peer=").unwrap();
    let remembered = format!("    {address}  not connected now\n");
    let start = Instant::now();
    loop {
        // A founder's node asks nobody for the state, but anyone for patches.
        net.shell(founder, &format!("git -C repo fetch --quiet '{url}'"));
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(60) {
            let status = net.shell(founder, "gittorrent status --verbose");
            if status.contains(&remembered) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(600), "{status}");
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// What the node at this URL offers to others at its own address.
#[track_caller]
fn offered(net: &DevNet, url: &str) -> Vec<String> {
    let (ok, output, error) = net.run(&["testpeer", "--ask", url], "");
    assert!(ok, "{output}{error}");
    let offers = output.lines().filter(|line| line.starts_with("It offers "));
    offers.map(str::to_owned).collect()
}

/// Checks that a node's own address is in nothing that the test peer saved, except where the
/// node says that it shares the repo, as every node does. Returns the names of the messages.
#[track_caller]
fn assert_does_not_show_sender(net: &DevNet, run: u32, sender: &str) -> Vec<String> {
    let messages = net.dir.path().join(format!("testpeer/messages/{run}"));
    let mut names = Vec::new();
    for file in fs::read_dir(messages).unwrap() {
        let file = file.unwrap();
        let name = file.file_name().into_string().unwrap();
        let (_, kind) = name.split_once('-').unwrap();
        if !["announcement", "peers"].contains(&kind.split('.').next().unwrap()) {
            let message = fs::read(file.path()).unwrap();
            let message = String::from_utf8_lossy(&message);
            assert!(!message.contains(sender), "{name}: {message}");
        }
        names.push(kind.to_owned());
    }
    names
}

/// Checks that the circuits for this purpose were used for nothing else.
#[track_caller]
fn assert_own_circuits(status: &str, url: &str, purpose: &str) {
    let own = circuits(status, url, purpose);
    assert!(!own.is_empty(), "{purpose}: {status}");
    let all = circuits(status, url, ", opened 20");
    assert!(all.len() > own.len(), "{status}");
    for id in own {
        let uses = all.iter().filter(|other| **other == id).count();
        assert_eq!(uses, 1, "{id}: {status}");
    }
}

#[test]
fn a_patch_waits_and_never_shows_who_sent_it_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let clone = format!("git clone --quiet '{url}' copy");
    net.shell("bob", &clone);
    net.shell("carol", &clone);

    net.create_identity("bob");
    let submit = "cd copy && git commit --quiet --allow-empty --message=Improve &&
        git push origin HEAD:refs/patches/new";
    let (ok, _, error) = net.run(&["shell", "bob"], submit);
    assert!(ok, "{error}");
    let id = submitted(&error);
    let (_, minutes) = error
        .split_once("It will be sent to others in about ")
        .unwrap();
    let minutes: u32 = minutes.split(' ').next().unwrap().parse().unwrap();
    assert!((5..=60).contains(&minutes), "{error}");
    let send = format!("\nTo send it now, run: gittorrent patch send {id}\n");
    assert!(error.contains(&send), "{error}");

    // Only bob has it.
    let listed = format!("Patch {id}\n");
    let list = "cd copy && gittorrent patch list";
    assert!(net.shell("bob", list).contains(&listed));
    let fetch = "cd copy && git fetch --quiet && gittorrent patch list";
    let none = "There are no unmerged patches. To look for new ones, run: git fetch\n";
    assert_eq!(net.shell("carol", fetch), none);
    let status = net.shell("bob", "gittorrent status");
    assert!(field(&status, "Waiting patch").starts_with(id), "{status}");
    let bobs = field(&status, "URL").to_owned();
    let (_, at_bob) = bobs.split_once("?peer=").unwrap();
    let nothing = [
        "It offers the official state number 1.",
        "It offers no patches.",
    ];
    assert_eq!(offered(&net, &bobs), nothing);

    // Whoever takes it, but doesn't say so to anyone, would learn whose it is if bob's node
    // offered it now.
    net.succeed(&["stop", "alice"]);
    net.succeed(&["stop", "carol"]);
    let peer = net.test_peer(&["--misbehave", "kept-offers", &bobs]);
    net.shell("bob", &format!("git ls-remote '{}'", peer.url));
    let send = format!("gittorrent patch send {id}");
    let (ok, output, error) = net.run(&["shell", "bob"], &send);
    assert!(!ok, "{output}");
    assert!(error.contains("none of them took the patch"), "{error}");
    let printed = peer.stop(&net);
    let took = format!("Took the patch {id} that a node offered, but never tells others");
    assert!(printed.contains(&took), "{printed}");
    // The first time, the test peer only asked.
    let messages = assert_does_not_show_sender(&net, 2, at_bob);
    for message in ["offer.bin", "patch.bin", "manifest.bin", "chunk.bin"] {
        assert!(messages.iter().any(|name| name == message), "{messages:?}");
    }
    assert_eq!(offered(&net, &bobs), nothing);

    // Without anyone, it still waits.
    let (ok, output, error) = net.run(&["shell", "bob"], &send);
    assert!(!ok, "{output}");
    assert!(
        error.contains("nobody who shares this repo can be reached"),
        "{error}"
    );
    assert_eq!(offered(&net, &bobs), nothing);

    net.succeed(&["start", "alice"]);
    send_now(&net, "bob", id);
    let now = [nothing[0].to_owned(), format!("It offers the patch {id}.")];
    assert_eq!(offered(&net, &bobs), now);
    net.succeed(&["start", "carol"]);
    wait_for_patches(&net, "carol", "cd copy && git fetch --quiet", &[&listed]);
    let status = net.shell("bob", "gittorrent status --verbose");
    assert!(!status.contains("Waiting patch"), "{status}");
    let purpose = format!("  giving others the patch {id}, which was submitted here, ");
    assert_own_circuits(&status, &bobs, &purpose);
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn an_official_push_is_sent_at_once_but_hides_its_source_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let (_, at_alice) = url.split_once("?peer=").unwrap();
    let push = |outcome: &str| {
        let push = "cd repo && git commit --quiet --allow-empty --message=new &&
            git push origin main";
        let (ok, _, error) = net.run(&["shell", "alice"], push);
        assert!(ok, "{error}");
        let visible = "Others can see when this was published, because changes to official branches and tags are sent at once.";
        assert!(error.contains(visible), "{error}");
        assert!(!error.contains("patch"), "{error}");
        let status = |node| net.shell(node, "gittorrent status --verbose");
        let has_outcome = error.contains(outcome);
        assert!(has_outcome, "{error}{}{}", status("alice"), status("bob"));
    };
    let offered = || offered(&net, url).swap_remove(0);

    // Someone could take it, but doesn't offer it.
    let peer = net.test_peer(&["--misbehave", "kept-offers", url]);
    introduce(&net, "alice", &peer.url);
    push("none of them took it");
    let held_back = "\n  Offered state:   number 1, until someone else offers number 2\n";
    let status = net.shell("alice", "gittorrent status");
    assert!(status.contains(held_back), "{status}");
    let printed = peer.stop(&net);
    let took = "Took the official state number 2 that a node offered, but never tells others";
    assert!(printed.contains(took), "{printed}");
    let messages = assert_does_not_show_sender(&net, 1, at_alice);
    assert!(messages.contains(&"offer.bin".to_owned()), "{messages:?}");
    assert_eq!(offered(), "It offers the official state number 1.");

    // Without anyone else, others could get it nowhere.
    push("because nobody else who shares the repo can be reached");
    assert_eq!(offered(), "It offers the official state number 3.");

    net.shell("bob", &format!("git clone --quiet '{url}' copy"));
    let bobs = net.shell("bob", "gittorrent status");
    introduce(&net, "alice", field(&bobs, "URL"));
    push("Another computer has this update too now");
    assert_eq!(offered(), "It offers the official state number 4.");
    let bobs = net.shell("bob", "gittorrent status");
    assert!(
        field(&bobs, "Official state").starts_with("number 4, "),
        "{bobs}"
    );
    let status = net.shell("alice", "gittorrent status --verbose");
    for number in [2, 4] {
        let purpose =
            format!("  giving others the official state number {number}, which was pushed here, ");
        assert_own_circuits(&status, url, &purpose);
    }
    for node in ["alice", "bob", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_waiting_patch_is_sent_by_itself_through_tor() {
    let (net, _) = DevNet::started_with(&["start", "--fast"]);
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let clone = format!("git clone --quiet '{}' copy", urls(&shared)[0]);
    net.shell("bob", &clone);
    net.shell("carol", &clone);
    net.create_identity("bob");
    // Returns the patch and when it is due.
    let submit = |title: &str| {
        let submit = format!(
            "cd copy && git commit --quiet --allow-empty --message={title} &&
            git push origin HEAD:refs/patches/new"
        );
        let (ok, _, error) = net.run(&["shell", "bob"], &submit);
        assert!(ok, "{error}");
        let id = submitted(&error).to_owned();
        let status = net.shell("bob", "gittorrent status");
        (id.clone(), due(&status, &id).expect(&status))
    };
    let fetch = "cd copy && git fetch --quiet";
    let wait_until_sent = |id: &str, due: SystemTime| {
        let listed = format!("Patch {id}\n");
        wait_for_patches(&net, "carol", fetch, &[&listed]);
        assert!(SystemTime::now() > due);
    };
    let wait_until_due = |due: SystemTime| {
        let wait = due.duration_since(SystemTime::now()).unwrap_or_default();
        std::thread::sleep(wait + Duration::from_secs(1));
    };

    let (id, due_at) = submit("First");
    wait_until_sent(&id, due_at);

    // The daemon is stopped when it is due. Afterwards, it waits again, so that nobody can
    // tell when the daemon came back.
    let (id, due_at) = submit("Second");
    net.succeed(&["stop", "bob"]);
    wait_until_due(due_at);
    let list = format!("{fetch} && gittorrent patch list");
    assert!(!net.shell("carol", &list).contains(&id));
    net.succeed(&["start", "--fast", "bob"]);
    wait_until_sent(&id, due_at);

    // Bob can reach nobody when it is due.
    let create = "echo secret | gittorrent identity unlock";
    net.shell("bob", create);
    let (id, due_at) = submit("Third");
    net.succeed(&["offline", "bob"]);
    wait_until_due(due_at);
    let failed = format!(
        "couldn't send the patch {id} yet, because nobody who shares the repo could be reached"
    );
    wait_for_status(&net, "bob", "", &failed);
    assert!(!net.shell("carol", &list).contains(&id));
    net.succeed(&["online", "bob"]);
    wait_until_sent(&id, due_at);
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

/// When a patch that waits is due.
fn due(status: &str, id: &str) -> Option<SystemTime> {
    let waiting = format!("  Waiting patch:   {id}, due ");
    let time = status
        .lines()
        .find_map(|line| line.strip_prefix(&waiting))?;
    let time = time.replace(' ', "T").replace("TUTC", "Z");
    Some(humantime::parse_rfc3339(&time).unwrap())
}

#[test]
fn a_bad_patch_is_never_stored_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    for (node, misbehaviour, sent, reason) in [
        (
            "bob",
            "changed-patch",
            "Sending a changed patch: ",
            "it sent a patch that isn't a valid one for this repo, or that was changed after its author signed it",
        ),
        (
            "carol",
            "revealing-patch",
            "Sending a patch with a revealing commit: ",
            "(Improve it) has another name or email, an exact time, a timezone",
        ),
    ] {
        let peer = net.test_peer(&["--misbehave", misbehaviour, url]);
        let (_, address) = peer.url.split_once("?peer=").unwrap();
        // The rest of the repo is genuine, so the clone works.
        let clone = format!("git clone --quiet '{}' copy", peer.url);
        net.shell(node, &clone);
        let fetch = "git -C copy fetch --quiet";
        let dropped = format!("dropped the peer {address}: ");
        let status = wait_for_status(&net, node, fetch, &dropped);
        assert!(status.contains(reason), "{status}");
        assert_eq!(field(&status, "Stored patches"), "0", "{status}");
        let folder = "ls ~/.local/share/gittorrent/repos/*/patches 2>/dev/null; true";
        assert_eq!(net.shell(node, folder), "");
        let printed = peer.stop(&net);
        assert!(printed.contains(sent), "{printed}");
        assert_used_only_tor(&net, node);
        assert_used_only_tor(&net, "testpeer");
    }
}

/// Runs commands in a node's repo until `gittorrent patch list` there contains all of this.
fn wait_for_patches(net: &DevNet, node: &str, commands: &str, expected: &[&str]) -> String {
    let start = Instant::now();
    loop {
        let list = net.shell(node, &format!("{commands}\ngittorrent patch list"));
        if expected.iter().all(|text| list.contains(text)) {
            return list;
        }
        assert!(start.elapsed() < Duration::from_secs(300), "{list}");
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn a_maintainer_lists_patches_that_came_while_their_node_was_off_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let clone = format!("git clone --quiet '{url}' copy");
    let status = |node| net.shell(node, "gittorrent status --verbose");

    // A node tells others where it is only once they can reach it.
    let wait_until_known = |node, other| {
        let others = status(other);
        let (_, address) = field(&others, "URL").split_once("?peer=").unwrap();
        let start = Instant::now();
        while !status(node).contains(&format!("    {address}  ")) {
            assert!(start.elapsed() < Duration::from_secs(300), "{others}");
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    // Without alice's node, the other two have only each other.
    net.shell("carol", &clone);
    wait_until_known("alice", "carol");
    net.shell("bob", &clone);
    wait_until_known("bob", "carol");
    wait_until_known("carol", "bob");
    let none = "There are no unmerged patches. To look for new ones, run: git fetch\n";
    let list = "cd repo && gittorrent patch list";
    assert_eq!(net.shell("alice", list), none);
    net.succeed(&["stop", "alice"]);

    // Both have the same nickname.
    let submit = |node, title: &str, shown: &str| {
        let fingerprint = net.create_identity(node);
        let commands = format!(
            "cd copy && git commit --quiet --allow-empty --message='{title}' --message=More &&
            git push origin HEAD:refs/patches/new"
        );
        let (ok, _, error) = net.run(&["shell", node], &commands);
        assert!(ok, "{node}: {error}{}", status(node));
        let id = submitted(&error);
        send_now(&net, node, id);
        format!(
            "Patch {id}\n  Title:       {shown}\n  Nickname:    Nickname\n  Fingerprint: {fingerprint}\n"
        )
    };
    let by_bob = submit("bob", "Improve it", "Improve it");
    // Carol's node needs someone to ask for the official state.
    let by_carol = submit("carol", "Clear \u{1b}[2Jit", r"Clear \u{1b}[2Jit");
    assert_ne!(by_bob, by_carol);
    net.succeed(&["stop", "bob"]);

    // Only carol's node is there when alice comes back.
    net.succeed(&["start", "alice"]);
    let fetch = "cd repo && git fetch --quiet";
    let listed = wait_for_patches(&net, "alice", fetch, &[&by_bob, &by_carol]);
    assert!(listed.starts_with("2 unmerged patches:\n"), "{listed}");

    // A modified program can also choose any nickname.
    let alices = status("alice");
    let peer = net.test_peer(&["--misbehave", "confusing-patch", field(&alices, "URL")]);
    let fetch = format!("cd repo && git fetch --quiet '{}'", peer.url);
    let nickname = r"  Nickname:    \u{1b}[31mAlice\u{7}\u{1b}[0m";
    let title = r"  Title:       Hidden\r\u{1b}[2J\u{1b}[HShown\u{202e}txet";
    let listed = wait_for_patches(&net, "alice", &fetch, &[title, nickname]);
    assert!(listed.starts_with("3 unmerged patches:\n"), "{listed}");
    let is_harmless = |c: char| c == '\n' || c == ' ' || c.is_ascii_graphic();
    assert!(listed.chars().all(is_harmless), "{listed:?}");
    let printed = peer.stop(&net);
    let sent = "Sending a patch with control characters: ";
    assert!(printed.contains(sent), "{printed}");

    // A patch that is official by now isn't listed any more, here or elsewhere.
    let merge = "echo secret | gittorrent identity unlock && cd repo &&
        git commit --quiet --allow-empty --message=Mine &&
        git push origin HEAD:refs/patches/new && gittorrent patch list";
    let mine = "  Title:       Mine\n";
    let (ok, listed, error) = net.run(&["shell", "alice"], merge);
    assert!(ok, "{error}");
    assert!(listed.contains(mine), "{listed}");
    send_now(&net, "alice", submitted(&error));
    let fetch = "cd copy && git fetch --quiet";
    wait_for_patches(&net, "carol", fetch, &[mine]);
    let (ok, _, error) = net.run(&["shell", "alice"], "cd repo && git push origin main");
    assert!(ok, "{error}");
    net.shell("carol", fetch);
    for (node, folder) in [("alice", "repo"), ("carol", "copy")] {
        let listed = net.shell(node, &format!("cd {folder} && gittorrent patch list"));
        assert!(!listed.contains(mine), "{listed}");
        assert!(listed.contains(&by_bob), "{listed}");
    }
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

/// What follows this in the only repo that `gittorrent status` shows.
#[track_caller]
fn field<'a>(status: &'a str, name: &str) -> &'a str {
    let mut lines = status.lines().map(str::trim);
    let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    value.expect(status).trim()
}

#[test]
fn a_node_gets_new_commits_by_itself_through_tor() {
    let (net, output) = DevNet::started_with(&["start", "--fast"]);
    let times = "Each repo syncs up to 30s after the daemon starts, then 30s to 1m after each sync.\nA patch is sent 30s to 1m 30s after it is submitted.\n";
    assert!(output.ends_with(times), "{output}");
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    net.shell(
        "bob",
        &format!("git clone --quiet '{}' copy", urls(&shared)[0]),
    );

    // Bob misses a push, and then nobody runs a git command there.
    net.succeed(&["stop", "bob"]);
    let push = "cd repo && git commit --quiet --allow-empty --message=new &&
        git push --quiet origin main && git rev-parse main";
    let pushed = net.shell("alice", push);
    net.succeed(&["start", "--fast", "bob"]);
    net.assert_fails(&["start", "bob"], "bob is already running with --fast");
    let list = "cd copy && git for-each-ref && git status --porcelain";
    let before = net.shell("bob", list);
    let wait_until = |is_expected: &dyn Fn(&str) -> bool| {
        let start = Instant::now();
        loop {
            let status = net.shell("bob", "gittorrent status");
            if is_expected(&status) {
                return status;
            }
            assert!(start.elapsed() < Duration::from_secs(300), "{status}");
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    let status = wait_until(&|status| {
        field(status, "Official state").starts_with("number 2,")
            && field(status, "Next sync").starts_with("20")
    });
    assert!(field(&status, "New commits").starts_with("1. "), "{status}");
    assert_eq!(net.shell("bob", list), before);
    let time = |name| {
        let text = field(&status, name).replace(' ', "T").replace("TUTC", "Z");
        humantime::parse_rfc3339(&text).expect(&status)
    };
    let gap = time("Next sync").duration_since(time("Last sync")).unwrap();
    assert!((29..=61).contains(&gap.as_secs()), "{status}");

    // Now bob needs nobody else to fetch it, and others get it from him.
    net.succeed(&["stop", "alice"]);
    let url = field(&status, "URL").to_owned();
    let fetch = "cd copy && git fetch && git rev-parse origin/main";
    let (ok, fetched, error) = net.run(&["shell", "bob"], fetch);
    assert!(ok, "{error}");
    assert_eq!(fetched, pushed);
    assert!(
        error.contains("warning: this gets only what this computer"),
        "{error}"
    );
    let status = wait_until(&|status| field(status, "Last sync").contains("failed"));
    assert!(status.contains("couldn't reach anyone"), "{status}");
    let clone = format!("git clone --quiet '{url}' copy && git -C copy rev-parse HEAD");
    assert_eq!(net.shell("carol", &clone), pushed);
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn nodes_find_each_other_and_a_push_reaches_one_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    let clone = format!("git clone --quiet '{url}' copy");
    let status = |node| net.shell(node, "gittorrent status --verbose");
    net.shell("bob", &clone);
    let bobs = status("bob");
    let (_, at_bob) = field(&bobs, "URL").split_once("?peer=").unwrap();
    // His node tells hers, once others can reach it.
    let start = Instant::now();
    while !status("alice").contains(at_bob) {
        assert!(start.elapsed() < Duration::from_secs(300), "{bobs}");
        std::thread::sleep(Duration::from_secs(1));
    }
    net.shell("carol", &clone);
    let carols = status("carol");
    assert!(carols.contains(&format!("    {at_bob}  ")), "{carols}");

    // Alice leaves right after the push, and carol comes back only then.
    net.succeed(&["stop", "carol"]);
    let push = "cd repo && git commit --quiet --allow-empty --message=new &&
        git push origin main && git rev-parse main";
    let (ok, pushed, error) = net.run(&["shell", "alice"], push);
    net.succeed(&["stop", "alice"]);
    assert!(ok, "{error}");
    let elsewhere = "Another computer has this update too now";
    assert!(error.contains(elsewhere), "{error}");
    net.succeed(&["start", "carol"]);
    let fetch = "cd copy && git fetch && git rev-parse origin/main";
    let (ok, fetched, error) = net.run(&["shell", "carol"], fetch);
    assert!(ok, "{error}");
    assert_eq!(fetched, pushed);
    assert!(!error.contains("warning"), "{error}");

    // Bob's node is the only one that the test peer can join now.
    let peer = net.test_peer(&["--misbehave", "ip-address-peer", field(&bobs, "URL")]);
    let (_, address) = peer.url.split_once("?peer=").unwrap();
    // Carol asks everyone whom she knows. Once bob answered, she would wait only 20 more
    // seconds for the test peer, which can take longer through Tor.
    net.succeed(&["stop", "bob"]);
    net.shell("carol", &format!("git ls-remote '{}'", peer.url));
    let carols = status("carol");
    let reason = format!(
        "dropped the peer {address}: it sent an address of another peer that isn't an onion address"
    );
    assert!(carols.contains(&reason), "{carols}");
    assert!(!carols.contains("192.0.2.1"), "{carols}");
    let printed = peer.stop(&net);
    let sent = "Sending a list of peers with the IP address 192.0.2.1:9418 in it";
    assert!(printed.contains(sent), "{printed}");
    let traffic = net.traffic("carol").join("\n");
    assert!(!traffic.contains("192.0.2.1"), "{traffic}");

    // With nobody else online, the push still works.
    net.succeed(&["stop", "carol"]);
    net.succeed(&["start", "alice"]);
    let push = "echo secret | gittorrent identity unlock && cd repo &&
        git commit --quiet --allow-empty --message=alone && git push origin main";
    let (ok, _, error) = net.run(&["shell", "alice"], push);
    assert!(ok, "{error}");
    let only_here = "Only this computer has this update so far";
    assert!(error.contains(only_here), "{error}");
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_clone_gets_chunks_from_two_peers_at_once_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let files = "git init --quiet repo && cd repo && head -c 20000000 /dev/urandom > noise &&
        git add . && git commit --quiet --message=noise && ";
    let shared = net.shell("alice", &format!("{files}{INIT}"));
    let url = urls(&shared)[0];
    net.shell("bob", &format!("git clone --quiet '{url}' copy"));
    let status = net.shell("bob", "gittorrent status");
    let (repo, at_alice) = url.split_once("?peer=").unwrap();
    let (_, at_bob) = field(&status, "URL").split_once("?peer=").unwrap();
    // A node that has just started can take minutes to become reachable.
    let wait_for_both = || {
        for peer in [at_alice, at_bob] {
            let list = format!("git ls-remote '{repo}?peer={peer}'");
            let start = Instant::now();
            while !net.run(&["shell", "carol"], &list).0 {
                assert!(start.elapsed() < Duration::from_secs(300), "{peer}");
            }
        }
    };
    let clone = format!("git clone --progress '{url}&peer={at_bob}' copy");
    let clone = || Watched::start(&mut net.command(&["shell", "carol"]), &clone);

    wait_for_both();
    let mut cloning = clone();
    cloning.wait_until_partway();
    net.succeed(&["stop", "alice"]);
    net.succeed(&["stop", "bob"]);
    let start = Instant::now();
    let (ok, _, error) = cloning.finish();
    assert!(!ok, "{error}");
    let reason = "\nerror: couldn't reach anyone who shares this repo";
    assert!(error.contains(reason), "{error}");
    assert!(start.elapsed() < Duration::from_secs(180));
    assert_eq!(net.shell("carol", "ls"), "");

    net.succeed(&["start", "alice"]);
    net.succeed(&["start", "bob"]);
    wait_for_both();
    let mut cloning = clone();
    cloning.wait_until_partway();
    net.succeed(&["stop", "bob"]);
    let (ok, _, error) = cloning.finish();
    assert!(ok, "{error}");
    shares(&error, [at_alice, at_bob]);
    let hash = |folder| format!("cd {folder} && sha256sum noise && git rev-parse HEAD");
    let copied = net.shell("carol", &hash("copy"));
    assert_eq!(copied, net.shell("alice", &hash("repo")));
    let (ok, output, error) = net.run(&["shell", "carol"], "git -C copy fsck --full --strict");
    assert!(ok, "{output}{error}");
    for node in ["alice", "bob", "carol"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn a_clone_survives_bad_peers_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    // Large enough that the test peer is asked for a part before alice has sent all.
    let files = "git init --quiet repo && cd repo && head -c 20000000 /dev/urandom > noise &&
        git add . && git commit --quiet --message=noise && ";
    let shared = net.shell("alice", &format!("{files}{INIT}"));
    let url = urls(&shared)[0];
    let hash = |folder| format!("cd {folder} && sha256sum noise && git log --format=%H");
    let official = net.shell("alice", &hash("repo"));
    let assert_dropped = |node: &str, peer: &str, reason: &str| {
        let (_, address) = peer.split_once("?peer=").unwrap();
        let status = net.shell(node, "gittorrent status");
        let dropped = format!("dropped the peer {address}: {reason}\n");
        assert!(status.contains(&dropped), "{status}");
    };

    // Without anyone honest, there is nothing to clone.
    let mut peer = net.test_peer(&["--misbehave", "oversized-manifest", url]);
    let clone = format!("git clone '{}' copy; echo $?; ls -d copy", peer.url);
    let (_, output, error) = net.run(&["shell", "carol"], &clone);
    assert_eq!(output, "128\n", "{error}");
    let reason = "it offered a manifest over the limit of 16 MiB, which was refused";
    assert!(error.contains(reason), "{error}");
    assert_dropped("carol", &peer.url, reason);
    peer.assert_refused();
    let printed = peer.stop(&net);
    assert!(!printed.contains("NOT refused"), "{printed}");

    for (node, misbehaviour, reason) in [
        (
            "carol",
            "oversized-chunk",
            "it offered a chunk over the limit of 256 KiB, which was refused",
        ),
        (
            "bob",
            "corrupted-chunks",
            "a chunk doesn't match its manifest",
        ),
    ] {
        let mut peer = net.test_peer(&["--misbehave", misbehaviour, url]);
        let (_, address) = peer.url.split_once("?peer=").unwrap();
        let clone = format!("git clone '{url}&peer={address}' copy");
        let (ok, _, error) = net.run(&["shell", node], &clone);
        assert!(ok, "{misbehaviour}: {error}");
        assert!(error.contains("\nDownloaded 20.0 MB from "), "{error}");
        // Nothing of the bad one is used. Bob can also get chunks from carol, who shares the
        // repo by then.
        assert!(!error.contains(address), "{error}");
        assert_eq!(net.shell(node, &hash("copy")), official);
        let (ok, output, error) = net.run(&["shell", node], "git -C copy fsck --full --strict");
        assert!(ok, "{output}{error}");
        assert_dropped(node, &peer.url, reason);
        if misbehaviour == "oversized-chunk" {
            peer.assert_refused();
        }
        let printed = peer.stop(&net);
        assert!(!printed.contains("NOT refused"), "{printed}");
        assert!(printed.contains("\nSending "), "{printed}");
    }
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn an_old_state_never_replaces_a_newer_one_through_tor() {
    let net = DevNet::started();
    net.create_identity("alice");
    let shared = net.shell("alice", &share("repo"));
    let url = urls(&shared)[0];
    net.shell("bob", &format!("git clone --quiet '{url}' copy"));
    let peer = net.test_peer(&["--misbehave", "old-state", url]);
    let (_, address) = peer.url.split_once("?peer=").unwrap();
    let set = format!("cd copy && git remote set-url origin '{url}&peer={address}'");
    net.shell("bob", &set);
    // Otherwise, alice would give him the new state right away.
    net.succeed(&["stop", "bob"]);
    let push = "cd repo && git commit --quiet --allow-empty --message=new &&
        git push --quiet origin main && git rev-parse main";
    let pushed = net.shell("alice", push);

    // The test peer has the first state, and alice the second one.
    net.succeed(&["start", "bob"]);
    let fetch = "cd copy && git fetch && git rev-parse origin/main";
    let (ok, fetched, error) = net.run(&["shell", "bob"], fetch);
    assert!(ok, "{error}");
    assert_eq!(fetched, pushed, "{error}");
    let assert_newest = || {
        let status = net.shell("bob", "gittorrent status");
        let state = field(&status, "Official state");
        assert!(state.starts_with("number 2, "), "{status}");
    };
    assert_newest();

    net.succeed(&["stop", "alice"]);
    let list = "cd copy && git for-each-ref && git status --porcelain";
    let before = net.shell("bob", list);
    let warning = "warning: everyone who answered has only the older official state number 1, so this computer keeps number 2.";
    let (ok, _, error) = net.run(&["shell", "bob"], "cd copy && git fetch");
    assert!(ok && error.contains(warning), "{error}");
    assert_eq!(net.shell("bob", list), before);
    net.succeed(&["stop", "bob"]);
    net.succeed(&["start", "bob"]);
    let (ok, _, error) = net.run(&["shell", "bob"], "cd copy && git fetch");
    assert!(ok && error.contains(warning), "{error}");
    assert_eq!(net.shell("bob", list), before);
    assert_newest();

    let printed = peer.stop(&net);
    let sent = "Sending the state from when this peer started: number 1\n";
    assert!(printed.contains(sent), "{printed}");
    for node in ["alice", "bob", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn repos_on_one_node_cant_be_linked_through_tor() {
    let (net, _) = DevNet::started_with(&["start", "--fast"]);
    let founders = ["alice", "carol"];
    for founder in founders {
        net.create_identity(founder);
    }
    let shared = at_once(founders.map(|founder| (founder, share(founder))), &net);
    let shared: Vec<_> = shared
        .iter()
        .map(|(_, output, _)| urls(output)[0])
        .collect();
    let clone = |index: usize| {
        let folder = founders[index];
        (
            "bob",
            format!("git clone --quiet '{}' {folder}", shared[index]),
        )
    };
    for (ok, _, error) in at_once([clone(0), clone(1)], &net) {
        assert!(ok, "{error}");
    }

    let wait_until = |is_expected: &dyn Fn(&str) -> bool| {
        let start = Instant::now();
        loop {
            let status = net.shell("bob", "gittorrent status --verbose");
            if is_expected(&status) {
                return status;
            }
            assert!(start.elapsed() < Duration::from_secs(400), "{status}");
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    // One is for the clone, and the others are for syncs.
    let getting = "  getting the official state, ";
    let status = wait_until(&|status| {
        let has_synced = |url: &&str| circuits(status, url, getting).len() >= 3;
        shared.iter().all(has_synced)
    });
    // Every line about a circuit says when it was opened.
    let [first, second] = [0, 1].map(|index| circuits(&status, shared[index], ", opened 20"));
    assert!(first.len() > 3 && second.len() > 3, "{status}");
    assert!(!first.iter().any(|id| second.contains(id)), "{status}");

    // After a restart, both wait again before they sync.
    net.succeed(&["stop", "bob"]);
    net.succeed(&["start", "--fast", "bob"]);
    let status = wait_until(&|status| status.starts_with("Daemon: running"));
    for url in &shared {
        let next = field(section(&status, url), "Next sync");
        assert!(next.starts_with("20"), "{status}");
    }

    let seeded = [0, 1].map(|index| field(section(&status, shared[index]), "URL"));
    let (ok, output, error) = net.run(&["testpeer", "--compare", seeded[0], seeded[1]], "");
    assert!(ok, "{output}{error}");
    assert!(output.ends_with("\nNone of them is in both.\n"), "{output}");
    // Bob names each founder's address, but only where he shares that repo.
    for url in &shared {
        let founder = format!("peer: {}", url.split_once("?peer=").unwrap().1);
        assert_eq!(output.matches(&founder).count(), 1, "{output}");
    }
    let refused = "It says that it doesn't have that one, and names nobody who does.";
    assert_eq!(output.matches(refused).count(), 2, "{output}");
    for node in ["alice", "bob", "carol", "testpeer"] {
        assert_used_only_tor(&net, node);
    }
}

#[test]
fn the_test_peer_refuses_to_contact_other_computers() {
    let net = DevNet::started();
    let (ok, listed, error) = net.run(&["testpeer", "--list"], "");
    assert!(ok, "{error}");
    assert!(listed.contains("changed-genesis     US-44  "), "{listed}");
    assert!(listed.contains("kept-offers         US-29  "), "{listed}");

    let onion = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";
    let url = format!("gittorrent://{}?peer={onion}", "ab".repeat(32));
    let (ok, _, error) = net.run(&["testpeer", &url], "");
    assert!(!ok);
    let refusal = format!("error: refusing to contact {onion}");
    assert!(error.contains(&refusal), "{error}");
    let (ok, output, error) = net.run(&["traffic", "testpeer"], "");
    assert!(ok, "{error}");
    assert_eq!(output, "testpeer has contacted nothing since it started\n");
    // It doesn't keep running.
    net.assert_fails(&["shell", "testpeer"], "testpeer isn't running");
}

#[test]
fn blocking_tor_gives_a_clear_error_and_never_a_direct_connection() {
    let net = DevNet::started();
    net.create_identity("alice");
    net.succeed(&["block-tor", "alice"]);
    net.succeed(&["block-tor", "bob"]);
    let url = format!(
        "gittorrent://{}?peer=2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion",
        "ab".repeat(32)
    );
    let start = Instant::now();
    let (shared, listed) = std::thread::scope(|scope| {
        let shared = scope.spawn(|| net.run(&["shell", "alice"], &share("repo")));
        let listed = net.run(&["shell", "bob"], &format!("git ls-remote '{url}'"));
        (shared.join().unwrap(), listed)
    });
    assert!(start.elapsed() < Duration::from_secs(180));
    assert!(!listed.0);
    for (_, _, error) in [&shared, &listed] {
        let reason = "can't connect to the Tor network. Check the internet connection";
        assert!(error.contains(reason), "{error}");
    }
    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");

    net.succeed(&["unblock-tor", "alice"]);
    let again = net.shell("alice", "cd repo && gittorrent init");
    assert_eq!(urls(&again), urls(&shared.1));
}
