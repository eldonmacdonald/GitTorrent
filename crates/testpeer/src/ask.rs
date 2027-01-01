//! Asks nodes what they offer at their own addresses, as any other peer can.

use std::io::Write;
use std::sync::Arc;

use gittorrent_core::onion::OnionAddress;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::swarm::{self, Waits};
use gittorrent_net::transport::Transport;

use crate::observe::{Log, Observed};
use crate::{Options, known_addresses};

/// Asks each address in the URL for its official state and its patches, and writes both to
/// `output`. It saves the answers like any other messages.
pub async fn ask(
    transport: impl Transport,
    waits: Waits,
    options: &Options,
    output: impl Write + Send + 'static,
) -> Result<(), String> {
    let url = &options.url;
    let known = known_addresses(&options.nodes, url)?;
    let log = Log::new(&options.messages, output)
        .map_err(|e| format!("can't write to {}: {e}", options.messages.display()))?;
    let log = Arc::new(log);
    let observed = Observed::new(Arc::new(transport), known, log.clone());
    for &peer in &url.peers {
        log.say(&format!(
            "Asking {peer} through Tor. This can take a minute..."
        ));
        let offers = ask_peer(&observed, url, peer, waits).await?;
        log.say(&offers);
    }
    Ok(())
}

async fn ask_peer(
    transport: &impl Transport,
    url: &RepoUrl,
    peer: OnionAddress,
    waits: Waits,
) -> Result<String, String> {
    let alone = RepoUrl {
        repo: url.repo,
        peers: vec![peer],
    };
    let state = swarm::fetch_records(transport, &alone, waits).await?.state;
    let found = swarm::find_patches(transport, peer, url.repo, waits).await;
    let (_, patches) = found
        .ok_or_else(|| format!("couldn't reach {peer}. Try again later"))?
        .map_err(|e| e.to_string())?;
    let mut text = format!("It offers the official state number {}.\n", state.number);
    if patches.is_empty() {
        text += "It offers no patches.";
    } else {
        let patches: Vec<_> = patches
            .iter()
            .map(|patch| format!("It offers the patch {patch}."))
            .collect();
        text += &patches.join("\n");
    }
    Ok(text)
}
