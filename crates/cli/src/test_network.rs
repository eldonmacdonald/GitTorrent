//! TEST ONLY: replaces Tor with sockets in a folder, and shortens the waits, the
//! time between syncs, the time before a patch is sent and the time that the key stays
//! unlocked.

use std::env;
use std::path::Path;
use std::time::Duration;

use gittorrent_net::loopback::Loopback;
use gittorrent_net::swarm::Waits;

use crate::sync::Times;

/// How long each minute of `unlock-minutes` lasts: as many milliseconds as
/// `GITTORRENT_TEST_MINUTE` says, if that is set.
pub fn minute() -> Option<Duration> {
    milliseconds("GITTORRENT_TEST_MINUTE")
}

/// Syncs take place after one to two times as many milliseconds as
/// `GITTORRENT_TEST_SYNC` says. If that isn't set, there are none, and nodes don't tell
/// each other about new repos either, since both could change what a test sees at any
/// moment. In the same way, `GITTORRENT_TEST_PATCH` says when patches are sent. If that isn't
/// set, they wait as long as in a release.
pub fn times() -> Times {
    let min = milliseconds("GITTORRENT_TEST_SYNC");
    let patch = milliseconds("GITTORRENT_TEST_PATCH");
    let never = Duration::from_secs(1_000_000);
    Times {
        first: min.unwrap_or(never),
        min: min.unwrap_or(never),
        max: min.unwrap_or(never) * 2,
        patch_min: patch.unwrap_or(Times::NORMAL.patch_min),
        patch_max: patch.map_or(Times::NORMAL.patch_max, |min| min * 2),
        late_max: patch.map_or(Times::NORMAL.late_max, |min| min * 2),
        announces_new: min.is_some(),
    }
}

fn milliseconds(name: &str) -> Option<Duration> {
    let milliseconds = env::var(name).ok()?;
    Some(Duration::from_millis(milliseconds.parse().unwrap()))
}

/// Whether nodes reach each other in this way.
pub fn is_used() -> bool {
    env::var_os("GITTORRENT_TEST_NETWORK").is_some()
}

/// The network in the folder `GITTORRENT_TEST_NETWORK`, if that is set.
pub fn from_env(data_dir: &Path) -> Option<(Loopback, Waits)> {
    let network = Loopback {
        network: env::var_os("GITTORRENT_TEST_NETWORK")?.into(),
        node: data_dir.to_owned(),
    };
    // Long enough that a busy computer doesn't look like a peer that is stuck.
    let waits = Waits {
        retry: Duration::from_millis(1500),
        pause: Duration::from_millis(20),
        slow: Duration::from_secs(1),
        stall: Duration::from_secs(3),
        give_up: Duration::from_secs(6),
    };
    Some((network, waits))
}
