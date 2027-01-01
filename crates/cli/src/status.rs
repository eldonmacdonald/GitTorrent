//! Shows what this node is doing, without starting the daemon.

use std::collections::BTreeSet;
use std::error::Error;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use gittorrent::fetch;
use gittorrent::local::{self, Status};
use gittorrent::sending::describe_time;
use gittorrent::sync::Syncs;
use gittorrent_core::onion::OnionAddress;
use gittorrent_core::records::{PatchId, Proven, Records, RepoId};
use gittorrent_core::store::Store;
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::count::count_commits;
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
    /// Where this node serves it, once it has done so.
    address: Option<OnionAddress>,
    /// Whom this node got it from. There are none if it publishes the repo itself.
    peers: Vec<OnionAddress>,
    /// Others who shared it when this node last heard of them.
    known: Vec<OnionAddress>,
    /// How many commits it has that git didn't get yet, or why it can't count them.
    new_commits: io::Result<usize>,
    /// How many patches it has, whoever submitted them.
    patches: usize,
    /// Those of them that were submitted here and not sent yet, and when they are due.
    unsent: Vec<(PatchId, SystemTime)>,
    /// The number of the state that it offers to others while it holds back a newer one.
    offered: Option<u64>,
}

/// Reads what is stored, which works without the daemon.
fn repos(data_dir: &Path) -> io::Result<Vec<Repo>> {
    let store = Store::new(data_dir);
    let load = |id| match store.records(id)? {
        Some(records) => {
            let (address, peers) = (store.address(id)?, store.peers(id)?);
            let new_commits = new_commits(&store, &records, id);
            let known = store.known_peers(id)?;
            let known = known.into_iter().map(|peer| peer.address).collect();
            let proven = records.prove(id).map_err(io::Error::other)?;
            let unsent = store.unsent_patches(id)?;
            let offered = store.held_back(id)?.map(|(_, state)| state.number);
            Ok(Some(Details {
                proven,
                address,
                peers,
                known,
                new_commits,
                patches: store.patches(id)?.len() + unsent.len(),
                unsent,
                offered,
            }))
        }
        // It was removed in the meantime.
        None => Ok(None),
    };
    // In the same order each time.
    let ids: BTreeSet<_> = store.repos()?.into_iter().collect();
    let repos = ids.into_iter().filter_map(|id| {
        let details = load(id).transpose()?;
        Some(Repo { id, details })
    });
    Ok(repos.collect())
}

/// Counts the commits that were synced since git got something from this node last.
fn new_commits(store: &Store, records: &Records, id: RepoId) -> io::Result<usize> {
    let state = records.verify(id).map_err(io::Error::other)?;
    let Some(fetched) = store.fetched(id)?.filter(|old| old.number < state.number) else {
        return Ok(0);
    };
    let packs = fetch::new_packs(&state, Some(&fetched));
    let packs = packs.into_iter().map(|pack| store.pack(id, pack));
    count_commits(packs, &fetch::hashes(&state), &fetch::hashes(&fetched))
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
    let (peers, note) = match (served, details.address) {
        (Some(address), _) => (
            vec![address],
            "This URL includes this node's address. Sharing it can link you to that address.",
        ),
        (None, Some(address)) => (
            vec![address],
            "This URL includes this node's address. Sharing it can link you to that address. Nobody can clone from it now, because this node isn't serving the repo.",
        ),
        (None, None) if details.peers.is_empty() => (
            Vec::new(),
            "Nobody can clone from this URL yet, because this node hasn't served the repo.",
        ),
        (None, None) => (
            details.peers.clone(),
            "This node hasn't served the repo yet, so this URL has the addresses that it was cloned from.",
        ),
    };

    let idle = Activity::default();
    let activity = daemon.map_or(&idle, |daemon| &daemon.activity);
    let connected = activity.peers.iter().filter(|peer| peer.repo == id).count();
    let url = RepoUrl { repo: id, peers };
    let mut text = format!(
        "  Founder:         {}\n  Official state:  number {}, signed by {}\n",
        proven.founder, proven.state.number, proven.signer
    );
    if let Some(offered) = details.offered {
        text += &format!(
            "  Offered state:   number {offered}, until someone else offers number {}\n",
            proven.state.number
        );
    }
    let syncs = daemon.map(|daemon| {
        let syncs = daemon.syncs.iter().find(|(repo, _)| *repo == id);
        syncs.map(|(_, syncs)| syncs)
    });
    text += &describe_syncs(syncs, details);
    text += &format!("  Stored patches:  {}\n", details.patches);
    for (patch, due) in &details.unsent {
        text += &format!("  Waiting patch:   {patch}, due {}\n", describe_time(*due));
    }
    text += &format!("  Connected peers: {connected}\n");
    if verbose {
        // The daemon also knows those that it only heard of.
        let known = daemon.and_then(|daemon| daemon.known.iter().find(|(repo, _)| *repo == id));
        let known = known.map_or(&details.known, |(_, known)| known);
        text += &describe_peers(activity, id, &[&details.peers[..], known].concat());
    }
    text + &format!("  URL: {url}\n  Note: {note}\n")
}

/// Without the daemon, `syncs` is `None`. If the daemon doesn't serve the repo, it
/// has none for it.
fn describe_syncs(syncs: Option<Option<&Syncs>>, details: &Details) -> String {
    if details.peers.is_empty() {
        return "  Last sync:       not needed, because this node publishes the repo\n".to_owned();
    }
    let (last, next) = match syncs {
        None => (
            "unknown, because the daemon forgets it when it stops".to_owned(),
            "none, because the daemon isn't running".to_owned(),
        ),
        Some(None) => (
            "none since the daemon started".to_owned(),
            "none, because this node isn't serving the repo".to_owned(),
        ),
        Some(Some(syncs)) => (
            match &syncs.last {
                None => "none since the daemon started".to_owned(),
                Some(last) => {
                    let time = describe_time(last.ended);
                    match &last.result {
                        Ok(()) => time,
                        Err(reason) => format!("{time}, failed: {reason}"),
                    }
                }
            },
            syncs
                .next
                .map_or_else(|| "going on now".to_owned(), describe_time),
        ),
    };
    let new = match &details.new_commits {
        Ok(0) => "none".to_owned(),
        Ok(count) => format!("{count}. To get them, run git fetch in your copy of the repo"),
        Err(error) => format!("unknown: {error}"),
    };
    format!("  Last sync:       {last}\n  Next sync:       {next}\n  New commits:     {new}\n")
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
            Purpose::GetState => "getting the official state".to_owned(),
            Purpose::Download => "downloading".to_owned(),
            Purpose::CheckAddress => "checking whether others can reach this node".to_owned(),
            Purpose::FindPeers => "finding more peers".to_owned(),
            Purpose::SendUpdate(number) => {
                format!("giving others the official state number {number}, which was pushed here")
            }
            Purpose::GetPatches => "getting patches".to_owned(),
            Purpose::SendPatch(patch) => {
                format!("giving others the patch {patch}, which was submitted here")
            }
            Purpose::Serve => "answering a peer".to_owned(),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use gittorrent::sync::Sync;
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
    fn repo(address: Option<OnionAddress>, peers: &[OnionAddress]) -> (Repo, String, String) {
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
        let details = Details {
            proven: records.prove(id).unwrap(),
            address,
            peers: peers.to_vec(),
            known: Vec::new(),
            new_commits: Ok(0),
            patches: 3,
            unsent: Vec::new(),
            offered: None,
        };
        let details = Ok(details);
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
            syncs: Vec::new(),
            known: Vec::new(),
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
        let (repo, founder, signer) = repo(Some(address(1)), &[]);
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
        assert_has(&text, "  Stored patches:  3");
        assert_has(&text, "  Connected peers: 2");
        let url = format!("  URL: gittorrent://{id}?peer={}", address(1));
        assert_has(&text, &url);
        assert!(text.contains("can link you to that address"), "{text}");
        // Only --verbose shows these.
        assert!(!text.contains(&address(9).to_string()), "{text}");
        assert!(!text.contains("circuits"), "{text}");
    }

    #[test]
    fn what_waits_to_be_sent_is_shown() {
        let (mut repo, _, signer) = repo(Some(address(1)), &[]);
        let patch = |byte: &str| PatchId::parse(&byte.repeat(32)).unwrap();
        let details = repo.details.as_mut().unwrap();
        let later = time() + Duration::from_secs(60);
        details.unsent = vec![(patch("ab"), time()), (patch("cd"), later)];
        details.offered = Some(5);
        let text = describe(None, &[repo], false);
        let state = format!(
            "  Official state:  number 7, signed by {signer}\n  Offered state:   number 5, until someone else offers number 7\n"
        );
        assert!(text.contains(&state), "{text}");
        let patches = format!(
            "  Stored patches:  3\n  Waiting patch:   {}, due 2026-12-29 21:30:05 UTC\n  Waiting patch:   {}, due 2026-12-29 21:31:05 UTC\n",
            patch("ab"),
            patch("cd")
        );
        assert!(text.contains(&patches), "{text}");
    }

    #[test]
    fn the_url_has_an_address_even_if_this_node_isnt_serving_the_repo() {
        // The second one is cloned, and the third one also hasn't been served yet.
        for (own, peers, byte, note) in [
            (Some(address(1)), &[][..], 1, "Nobody can clone from it now"),
            (
                Some(address(1)),
                &[address(2)],
                1,
                "Nobody can clone from it now",
            ),
            (None, &[address(2)], 2, "hasn't served the repo yet"),
        ] {
            let (repo, ..) = repo(own, peers);
            let url = format!("  URL: gittorrent://{}?peer={}", repo.id, address(byte));
            let text = describe(None, &[repo], false);
            assert_has(&text, &url);
            assert_has(&text, "  Connected peers: 0");
            assert!(text.contains(note), "{text}");
            assert_eq!(text.contains("can link you"), own.is_some(), "{text}");
        }
    }

    #[test]
    fn a_cloned_repo_is_shown_with_its_syncs_and_new_commits() {
        let at = |minutes: u64| time() + Duration::from_secs(minutes * 60);
        let sync = |result| {
            let ended = at(0);
            Some(Sync { ended, result })
        };
        let text = |syncs: Option<Syncs>, new_commits| {
            let (mut repo, ..) = repo(Some(address(1)), &[address(2)]);
            repo.details.as_mut().unwrap().new_commits = new_commits;
            let mut daemon = daemon(&[], Activity::default());
            daemon.syncs.extend(syncs.map(|syncs| (repo.id, syncs)));
            describe(Some(&daemon), &[repo], false)
        };

        let next = Some(at(30));
        let first = text(Some(Syncs { last: None, next }), Ok(0));
        assert_has(&first, "  Last sync:       none since the daemon started");
        assert_has(&first, "  Next sync:       2026-12-29 22:00:05 UTC");
        assert_has(&first, "  New commits:     none");

        let last = sync(Ok(()));
        let synced = text(Some(Syncs { last, next }), Ok(12));
        assert_has(&synced, "  Last sync:       2026-12-29 21:30:05 UTC");
        assert!(synced.contains("  New commits:     12. To get them, run git fetch"));

        let last = sync(Err("no luck".to_owned()));
        let error = io::Error::other("a pack is damaged");
        let failed = text(Some(Syncs { last, next: None }), Err(error));
        let line = "  Last sync:       2026-12-29 21:30:05 UTC, failed: no luck";
        assert_has(&failed, line);
        assert_has(&failed, "  Next sync:       going on now");
        assert_has(&failed, "  New commits:     unknown: a pack is damaged");

        // Such as when its files were damaged when the daemon started.
        let none = text(None, Ok(0));
        assert!(none.contains("  Next sync:       none, because this node isn't serving"));
        let (cloned, ..) = repo(Some(address(1)), &[address(2)]);
        let stopped = describe(None, &[cloned], false);
        assert!(stopped.contains("  Last sync:       unknown, because the daemon"));
        assert!(stopped.contains("  Next sync:       none, because the daemon isn't running"));
        assert_has(&stopped, "  New commits:     none");

        // Nobody else has anything newer.
        let (published, ..) = repo(Some(address(1)), &[]);
        let text = describe(None, &[published], false);
        assert!(
            text.contains("  Last sync:       not needed, because"),
            "{text}"
        );
        assert!(!text.contains("Next sync") && !text.contains("New commits"));
    }

    #[test]
    fn verbose_lists_peers_and_circuits_under_their_repo() {
        let known = [address(1), address(2), address(2)];
        let (first, ..) = repo(Some(address(3)), &known);
        let (second, ..) = repo(None, &[]);
        let (unknown, ..) = repo(None, &[]);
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
        let patch = PatchId::parse(&"ab".repeat(32)).unwrap();
        let activity = Activity {
            peers: vec![peer(&first, Some(address(1))), peer(&second, None)],
            circuits: vec![
                circuit("1.1", &first, Purpose::Download, None),
                circuit("1.2", &second, Purpose::Serve, end),
                circuit("1.3", &unknown, Purpose::GetState, end),
                circuit("1.4", &first, Purpose::SendUpdate(8), end),
                circuit("1.5", &first, Purpose::SendPatch(patch), end),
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
        // Each update and patch is named, so that one can see that it had its own circuit.
        for (id, purpose) in [
            (
                "1.4",
                "giving others the official state number 8, which was pushed here".to_owned(),
            ),
            (
                "1.5",
                format!("giving others the patch {patch}, which was submitted here"),
            ),
        ] {
            assert_has(&first, &format!("    {id}  {purpose}, {opened}, {closed}"));
        }
        for (section, circuits) in [(first, 3), (second, 1), (unknown, 1)] {
            assert_eq!(section.matches(opened).count(), circuits, "{section}");
        }
    }

    #[test]
    fn verbose_also_lists_peers_that_others_told_about() {
        let (mut repo, ..) = repo(Some(address(1)), &[address(2)]);
        let id = repo.id;
        repo.details.as_mut().unwrap().known = vec![address(2), address(3)];
        let repos = [repo];
        let line = |byte| format!("    {}  not connected now", address(byte));

        // Without the daemon, those that it saved are known.
        let stopped = describe(None, &repos, true);
        assert_has(&stopped, &line(2));
        assert_has(&stopped, &line(3));
        assert_eq!(stopped.matches("not connected now").count(), 2);

        let mut daemon = daemon(&[(id, address(1))], Activity::default());
        daemon.known = vec![(id, vec![address(4), address(2)])];
        let running = describe(Some(&daemon), &repos, true);
        assert_has(&running, &line(2));
        assert_has(&running, &line(4));
        assert_eq!(running.matches("not connected now").count(), 2);
        let short = describe(Some(&daemon), &repos, false);
        assert!(!short.contains(&address(4).to_string()), "{short}");
    }

    #[test]
    fn problems_have_a_time_and_a_reason_with_the_newest_first() {
        let (repo, ..) = repo(None, &[]);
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
        let (good, founder, _) = repo(None, &[]);
        let (mut bad, ..) = repo(None, &[]);
        bad.details = Err(io::Error::other("it is damaged"));
        let text = describe(None, &[bad, good], false);
        assert_has(&text, "  Problem: it is damaged");
        assert!(text.contains(&founder), "{text}");
    }
}
