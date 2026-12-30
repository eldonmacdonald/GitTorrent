//! Runs scripts/dev-net.sh with a temporary folder for the nodes' files.
//!
//! The tests marked as ignored start real nodes, which needs pasta and the
//! internet. To run them: cargo test --test dev_net -- --ignored

use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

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
        let net = Self::new();
        let (ok, output, error) = net.run(&["start"], "");
        assert!(ok, "{error}");
        for (node, address) in [
            ("alice", "10.77.0.11"),
            ("bob", "10.77.0.12"),
            ("carol", "10.77.0.13"),
        ] {
            let started = format!("{node} started, with the IP address {address}");
            assert!(output.contains(&started), "{output}");
        }
        net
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
    for args in [
        &[][..],
        &["shell"],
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
#[ignore = "needs pasta and the internet"]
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
         echo Bob | gittorrent identity create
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
#[ignore = "needs pasta and the internet"]
fn a_node_can_be_cut_off_from_the_internet_or_only_from_tor() {
    let net = DevNet::started();
    let website = "curl --silent --head --max-time 10 https://example.com | grep -c '^HTTP.* 200'";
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
#[ignore = "needs pasta and the internet"]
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
#[ignore = "needs pasta and the internet"]
fn a_node_cannot_undo_what_was_done_to_it() {
    let net = DevNet::started();
    net.succeed(&["offline", "bob"]);
    net.run(&["shell", "bob"], "nft flush ruleset; umount /run");
    assert_eq!(net.shell("bob", &connect(RELAY)), "blocked\n");
}

/// Shell commands that create a repo in `folder` and share it.
fn share(folder: &str) -> String {
    format!(
        "git init --quiet {folder} && cd {folder} &&
         git commit --quiet --allow-empty --message={folder} && gittorrent init; cd ~\n"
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
#[ignore = "needs pasta and the internet"]
fn repos_can_be_reached_through_tor_while_their_node_runs() {
    let net = DevNet::started();
    net.shell("alice", "echo Alice | gittorrent identity create");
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
    assert_used_only_tor(&net, "alice");
    assert_used_only_tor(&net, "bob");
}

#[test]
#[ignore = "needs pasta and the internet"]
fn a_repo_can_be_cloned_only_through_tor() {
    let net = DevNet::started();
    net.shell("alice", "echo Alice | gittorrent identity create");
    let files = "git init --quiet repo && cd repo && head -c 1000000 /dev/urandom > file &&
        git add . && git commit --quiet --message=files && git tag v1 && gittorrent init";
    let shared = net.shell("alice", files);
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

#[test]
#[ignore = "needs pasta and the internet"]
fn blocking_tor_gives_a_clear_error_and_never_a_direct_connection() {
    let net = DevNet::started();
    net.shell("alice", "echo Alice | gittorrent identity create");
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
