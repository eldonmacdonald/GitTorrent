//! Shows what this node is doing, without starting the daemon.

use std::collections::BTreeSet;
use std::error::Error;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use gittorrent::local::{self, Status};
use gittorrent_core::clones::Clones;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{Proven, Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::monitor::{Activity, Circuit, Problem, Purpose};
use gittorrent_net::transport::Network;

pub fn show(data_dir: &Path, verbose: bool) -> Result<(), Box<dyn Error>> {
    let daemon = local::status(data_dir)?;
    let repos = repos(data_dir)?;
    print!("{}", describe(daemon.as_ref(), &repos, verbose));
    Ok(())
}

/// A repo that this node shared or cloned.
struct Repo {
    id: RepoId,
    /// Or the reason why it can't be shown.
    details: io::Result<Details>,
}

struct Details {
    proven: Proven,
    source: Source,
}

enum Source {
    /// This node, at this address once it has served the repo.
    Own(Option<OnionAddress>),
    /// The peers in the URL that it was cloned from.
    Peers(Vec<OnionAddress>),
}

/// Reads what is stored, which works without the daemon.
fn repos(data_dir: &Path) -> io::Result<Vec<Repo>> {
    let (store, clones) = (Store::new(data_dir), Clones::new(data_dir));
    let load = |id| {
        if let Some(records) = store.records(id)? {
            return details(&records, id, Source::Own(store.address(id)?)).map(Some);
        }
        match clones.load(id)? {
            Some(cloned) => details(&cloned.records, id, Source::Peers(cloned.peers)).map(Some),
            // It was removed in the meantime.
            None => Ok(None),
        }
    };
    // Without duplicates, and in the same order each time.
    let ids: BTreeSet<_> = store.repos()?.into_iter().chain(clones.repos()?).collect();
    let repos = ids.into_iter().filter_map(|id| {
        let details = load(id).transpose()?;
        Some(Repo { id, details })
    });
    Ok(repos.collect())
}

fn details(records: &Records, id: RepoId, source: Source) -> io::Result<Details> {
    let proven = records.prove(id).map_err(io::Error::other)?;
    Ok(Details { proven, source })
}

/// Everything that `gittorrent status` prints. Without the daemon, `daemon` is
/// `None`.
fn describe(daemon: Option<&Status>, repos: &[Repo], verbose: bool) -> String {
    let idle = Activity::default();
    let activity = daemon.map_or(&idle, |daemon| &daemon.activity);
    let (state, network) = match daemon {
        Some(daemon) => ("running", describe_network(&daemon.network)),
        None => (
            "not running. Commands that need it start it, such as: git fetch",
            "not connected, because the daemon isn't running".to_owned(),
        ),
    };
    let mut text = format!("Daemon: {state}\nTor:    {network}\n");

    if repos.is_empty() {
        text += "\nThis node has no repos yet. To share one, run gittorrent init in it. To get one, run git clone with its URL.\n";
    }
    for repo in repos {
        text += &format!("\nRepo {}\n", repo.id);
        text += &match &repo.details {
            Ok(details) => describe_repo(daemon, repo.id, details, verbose),
            Err(error) => format!("  Problem: {error}\n"),
        };
        if verbose {
            text += &describe_circuits(&activity.circuits, repo.id);
        }
    }
    if verbose {
        // Such as those that were only listed, or couldn't be cloned.
        let others: BTreeSet<_> = activity.circuits.iter().map(|c| c.repo).collect();
        for id in others {
            if repos.iter().all(|repo| repo.id != id) {
                text += &format!(
                    "\nRepo {id}\n  This node asked others for it, but doesn't have it, or not yet.\n"
                );
                text += &describe_peers(activity, id, &[]);
                text += &describe_circuits(&activity.circuits, id);
            }
        }
        if daemon.is_some() {
            text += "\nThis lists the circuits that connect this node to others. Tor also opens some of its own, such as to look up addresses.\n";
        }
    }

    text += "\nRecent problems:";
    match (daemon, &activity.problems[..]) {
        (None, _) => text += " none known, because the daemon forgets them when it stops\n",
        (_, []) => text += " none\n",
        (_, problems) => {
            text.push('\n');
            // The newest is the most interesting one.
            text.extend(problems.iter().rev().map(describe_problem));
        }
    }
    text
}

fn describe_network(network: &Network) -> String {
    match network {
        Network::Connected => "connected".to_owned(),
        Network::Unused => {
            "not connected, because there is no repo to serve or to get yet".to_owned()
        }
        Network::Connecting => "connecting. This can take a minute".to_owned(),
        Network::Blocked(reason) => format!("not connected: {reason}"),
    }
}

fn describe_repo(daemon: Option<&Status>, id: RepoId, details: &Details, verbose: bool) -> String {
    let proven = &details.proven;
    let served = daemon.and_then(|daemon| {
        let served = daemon.served.iter().find(|(repo, _)| *repo == id);
        served.map(|&(_, address)| address)
    });
    let (peers, note) = match &details.source {
        Source::Own(saved) => match (served, saved) {
            (Some(address), _) => (
                vec![address],
                "This URL includes this node's address. Sharing it can link you to that address.",
            ),
            (None, Some(address)) => (
                vec![*address],
                "This URL includes this node's address. Sharing it can link you to that address. Nobody can clone from it now, because this node isn't serving the repo.",
            ),
            (None, None) => (
                Vec::new(),
                "Nobody can clone from this URL yet, because this node hasn't served the repo.",
            ),
        },
        Source::Peers(peers) => (
            peers.clone(),
            "This node doesn't serve the repo, so this URL has the addresses that it was cloned from.",
        ),
    };

    let idle = Activity::default();
    let activity = daemon.map_or(&idle, |daemon| &daemon.activity);
    let connected = activity.peers.iter().filter(|peer| peer.repo == id).count();
    let url = RepoUrl { repo: id, peers };
    let mut text = format!(
        "  Founder:         {}\n  Official state:  number {}, signed by {}\n  Connected peers: {connected}\n",
        proven.founder, proven.state.number, proven.signer
    );
    if verbose {
        let known = match &details.source {
            Source::Own(_) => &[][..],
            Source::Peers(peers) => peers,
        };
        text += &describe_peers(activity, id, known);
    }
    text + &format!("  URL: {url}\n  Note: {note}\n")
}

/// Lists those who are connected, then the others that this node knows.
fn describe_peers(activity: &Activity, id: RepoId, known: &[OnionAddress]) -> String {
    let connected = activity.peers.iter().filter(|peer| peer.repo == id);
    let connected: Vec<_> = connected.map(|peer| peer.address).collect();
    let mut text = String::new();
    for address in &connected {
        text += &match address {
            Some(address) => format!("    {address}  connected\n"),
            None => "    unknown address  connected to this node. Tor doesn't tell where from\n"
                .to_owned(),
        };
    }
    let mut listed = BTreeSet::new();
    for address in known {
        if !connected.contains(&Some(*address)) && listed.insert(address.to_string()) {
            text += &format!("    {address}  not connected now\n");
        }
    }
    if text.is_empty() {
        return "  Peers: none\n".to_owned();
    }
    format!("  Peers:\n{text}")
}

fn describe_circuits(circuits: &[Circuit], id: RepoId) -> String {
    let mut text = String::new();
    for circuit in circuits.iter().filter(|circuit| circuit.repo == id) {
        let purpose = match circuit.purpose {
            Purpose::GetState => "getting the official state",
            Purpose::Download => "downloading",
            Purpose::CheckAddress => "checking whether others can reach this node",
            Purpose::Serve => "answering a peer",
        };
        let closed = match circuit.closed {
            Some(time) => format!("last used {}", describe_time(time)),
            None => "in use".to_owned(),
        };
        let opened = describe_time(circuit.opened);
        text += &format!("    {}  {purpose}, opened {opened}, {closed}\n", circuit.id);
    }
    if text.is_empty() {
        return "  Tor circuits in the last hour: none\n".to_owned();
    }
    format!("  Tor circuits in the last hour:\n{text}")
}

fn describe_problem(problem: &Problem) -> String {
    let time = describe_time(problem.time);
    let what = match problem.peer {
        Some(peer) => format!("dropped the peer {peer}: {}", problem.reason),
        None => problem.reason.clone(),
    };
    format!("  {time}  repo {}: {what}\n", problem.repo)
}

/// Not in the local timezone, so that sharing the output doesn't give it away.
fn describe_time(time: SystemTime) -> String {
    let time = humantime::format_rfc3339_seconds(time).to_string();
    time.replace('T', " ").replace('Z', " UTC")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use gittorrent_core::identity::{Identity, Nickname};
    use gittorrent_core::records::{Genesis, Membership, State};
    use gittorrent_net::monitor::Peer;

    use super::*;

    fn address(byte: u8) -> OnionAddress {
        OnionAddress::from_public_key([byte; 32])
    }

    /// 2026-12-29 21:30:05 UTC.
    fn time() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_579_805)
    }

    /// A repo whose seventh state was signed by someone other than its founder.
    fn repo(source: Source) -> (Repo, String, String) {
        let identity = || Identity::generate(Nickname::parse("a").unwrap()).unwrap();
        let (founder, maintainer) = (identity(), identity());
        let genesis = Genesis::generate(founder.public_key()).unwrap();
        let id = genesis.id();
        let state = State {
            repo: id,
            number: 7,
            default_branch: "refs/heads/main".to_owned(),
            refs: BTreeMap::from([("refs/heads/main".to_owned(), "a".repeat(40))]),
            packs: Vec::new(),
        };
        let membership = Membership {
            repo: id,
            maintainers: vec![founder.public_key(), maintainer.public_key()],
        };
        let records = Records {
            genesis: genesis.encode(),
            membership: membership.sign(&founder),
            state: state.sign(&maintainer),
        };
        let details = details(&records, id, source);
        let repo = Repo { id, details };
        (
            repo,
            founder.public_key().to_string(),
            maintainer.public_key().to_string(),
        )
    }

    fn daemon(served: &[(RepoId, OnionAddress)], activity: Activity) -> Status {
        Status {
            network: Network::Connected,
            served: served.to_vec(),
            activity,
        }
    }

    #[track_caller]
    fn assert_has(text: &str, line: &str) {
        assert!(text.lines().any(|found| found == line), "{line}\n{text}");
    }

    #[test]
    fn says_whether_the_daemon_runs_and_tor_is_connected() {
        let text = describe(None, &[], false);
        assert!(text.starts_with("Daemon: not running."), "{text}");
        assert!(text.contains("\nTor:    not connected"), "{text}");
        for (network, expected) in [
            (Network::Connected, "connected"),
            (Network::Unused, "not connected, because there is no repo"),
            (Network::Connecting, "connecting."),
            (
                Network::Blocked("no luck".to_owned()),
                "not connected: no luck",
            ),
        ] {
            let mut daemon = daemon(&[], Activity::default());
            daemon.network = network;
            let text = describe(Some(&daemon), &[], false);
            let start = format!("Daemon: running\nTor:    {expected}");
            assert!(text.starts_with(&start), "{text}");
            assert!(text.contains("no repos yet"), "{text}");
            assert_has(&text, "Recent problems: none");
        }
    }

    #[test]
    fn a_repo_is_shown_with_its_founder_state_and_signer() {
        let (repo, founder, signer) = repo(Source::Own(Some(address(1))));
        let id = repo.id;
        let peer = |address| Peer { repo: id, address };
        let activity = Activity {
            peers: vec![peer(None), peer(Some(address(9)))],
            ..Activity::default()
        };
        let daemon = daemon(&[(id, address(1))], activity);
        let text = describe(Some(&daemon), &[repo], false);
        assert_has(&text, &format!("Repo {id}"));
        assert_has(&text, &format!("  Founder:         {founder}"));
        let state = format!("  Official state:  number 7, signed by {signer}");
        assert_has(&text, &state);
        assert_has(&text, "  Connected peers: 2");
        let url = format!("  URL: gittorrent://{id}?peer={}", address(1));
        assert_has(&text, &url);
        assert!(text.contains("can link you to that address"), "{text}");
        // Only --verbose shows these.
        assert!(!text.contains(&address(9).to_string()), "{text}");
        assert!(!text.contains("circuits"), "{text}");
    }

    #[test]
    fn the_url_has_an_address_even_if_this_node_isnt_serving_the_repo() {
        for (source, byte, note) in [
            (
                Source::Own(Some(address(1))),
                1,
                "Nobody can clone from it now",
            ),
            (Source::Peers(vec![address(2)]), 2, "doesn't serve the repo"),
        ] {
            let is_own = matches!(source, Source::Own(_));
            let (repo, ..) = repo(source);
            let url = format!("  URL: gittorrent://{}?peer={}", repo.id, address(byte));
            let text = describe(None, &[repo], false);
            assert_has(&text, &url);
            assert_has(&text, "  Connected peers: 0");
            assert!(text.contains(note), "{text}");
            assert_eq!(text.contains("can link you"), is_own, "{text}");
        }
    }

    #[test]
    fn verbose_lists_peers_and_circuits_under_their_repo() {
        let known = vec![address(1), address(2), address(2)];
        let (first, ..) = repo(Source::Peers(known));
        let (second, ..) = repo(Source::Own(None));
        let (unknown, ..) = repo(Source::Own(None));
        let circuit = |id: &str, repo: &Repo, purpose, closed| Circuit {
            id: id.to_owned(),
            repo: repo.id,
            purpose,
            opened: time(),
            closed,
        };
        let peer = |repo: &Repo, address| Peer {
            repo: repo.id,
            address,
        };
        let end = Some(time() + Duration::from_secs(60));
        let activity = Activity {
            peers: vec![peer(&first, Some(address(1))), peer(&second, None)],
            circuits: vec![
                circuit("1.1", &first, Purpose::Download, None),
                circuit("1.2", &second, Purpose::Serve, end),
                circuit("1.3", &unknown, Purpose::GetState, end),
            ],
            problems: Vec::new(),
        };
        let ids = [first.id, second.id, unknown.id];
        let text = describe(Some(&daemon(&[], activity)), &[first, second], true);
        let section = |id| {
            let start = text.find(&format!("Repo {id}\n")).expect(&text);
            text[start..].split("\n\n").next().unwrap().to_owned()
        };
        let [first, second, unknown] = ids.map(section);
        assert_has(&first, &format!("    {}  connected", address(1)));
        assert_has(&first, &format!("    {}  not connected now", address(2)));
        assert_eq!(first.matches("not connected now").count(), 1, "{first}");
        let opened = "opened 2026-12-29 21:30:05 UTC";
        assert_has(&first, &format!("    1.1  downloading, {opened}, in use"));
        assert!(
            second.contains("    unknown address  connected"),
            "{second}"
        );
        let closed = "last used 2026-12-29 21:31:05 UTC";
        let line = format!("    1.2  answering a peer, {opened}, {closed}");
        assert_has(&second, &line);
        let line = format!("    1.3  getting the official state, {opened}, {closed}");
        assert_has(&unknown, &line);
        for (section, circuits) in [(first, 1), (second, 1), (unknown, 1)] {
            assert_eq!(section.matches(opened).count(), circuits, "{section}");
        }
    }

    #[test]
    fn problems_have_a_time_and_a_reason_with_the_newest_first() {
        let (repo, ..) = repo(Source::Own(None));
        let id = repo.id;
        let problem = |peer, reason: &str, after| Problem {
            time: time() + Duration::from_secs(after),
            repo: id,
            peer,
            reason: reason.to_owned(),
        };
        let activity = Activity {
            problems: vec![
                problem(Some(address(1)), "a bad state", 0),
                problem(None, "no luck", 1),
            ],
            ..Activity::default()
        };
        let text = describe(Some(&daemon(&[], activity)), &[repo], false);
        let expected = format!(
            "Recent problems:
  2026-12-29 21:30:06 UTC  repo {id}: no luck
  2026-12-29 21:30:05 UTC  repo {id}: dropped the peer {}: a bad state\n",
            address(1)
        );
        assert!(text.ends_with(&expected), "{text}");
    }

    #[test]
    fn a_damaged_repo_doesnt_hide_the_others() {
        let (good, founder, _) = repo(Source::Own(None));
        let (mut bad, ..) = repo(Source::Own(None));
        bad.details = Err(io::Error::other("it is damaged"));
        let text = describe(None, &[bad, good], false);
        assert_has(&text, "  Problem: it is damaged");
        assert!(text.contains(&founder), "{text}");
    }
}
