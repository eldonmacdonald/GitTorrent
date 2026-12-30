//! TEST ONLY: replaces Tor with sockets in a folder, and shortens the waits and
//! the time that the key stays unlocked.

use std::env;
use std::path::Path;
use std::time::Duration;

use gittorrent_net::loopback::Loopback;
use gittorrent_net::swarm::Waits;

/// How long each minute of `unlock-minutes` lasts: as many milliseconds as
/// `GITTORRENT_TEST_MINUTE` says, if that is set.
pub fn minute() -> Option<Duration> {
    let milliseconds = env::var("GITTORRENT_TEST_MINUTE").ok()?;
    Some(Duration::from_millis(milliseconds.parse().unwrap()))
}

/// The network in the folder `GITTORRENT_TEST_NETWORK`, if that is set.
pub fn from_env(data_dir: &Path) -> Option<(Loopback, Waits)> {
    let network = Loopback {
        network: env::var_os("GITTORRENT_TEST_NETWORK")?.into(),
        node: data_dir.to_owned(),
    };
    let waits = Waits {
        retry: Duration::from_secs(1),
        pause: Duration::from_millis(20),
        slow: Duration::from_millis(100),
        stall: Duration::from_secs(1),
        give_up: Duration::from_secs(2),
    };
    Some((network, waits))
}
