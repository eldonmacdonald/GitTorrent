//! The transport layer: the only part of GitTorrent that talks to other nodes.

#[cfg(all(feature = "test-transport", not(debug_assertions)))]
compile_error!("`test-transport` is for tests only and must not be in a release build");

#[cfg(feature = "test-transport")]
pub mod loopback;
pub mod monitor;
pub mod pex;
pub mod protocol;
pub mod swarm;
pub mod tor;
pub mod transport;
