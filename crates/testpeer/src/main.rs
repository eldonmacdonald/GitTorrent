//! TEST ONLY: the program that `scripts/dev-net.sh testpeer` runs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::swarm::Waits;
use gittorrent_net::tor::Tor;
use gittorrent_testpeer::misbehaviour::{self, Misbehaviour};
use gittorrent_testpeer::{Options, run};

/// Joins a repo as a peer that shows everything it receives, until Ctrl+C stops
/// it
#[derive(Parser)]
#[command(
    override_usage = "scripts/dev-net.sh testpeer [--misbehave <NAME>] '<URL>'
       scripts/dev-net.sh testpeer --list"
)]
struct Cli {
    /// Where scripts/dev-net.sh keeps the nodes' files
    #[arg(long, hide = true)]
    dev_net: PathBuf,
    /// List the ways in which it can misbehave
    #[arg(long)]
    list: bool,
    /// Misbehave in one of the ways that --list shows
    #[arg(long, value_name = "NAME", hide_possible_values = true)]
    misbehave: Option<Misbehaviour>,
    /// The URL of a repo that a node started by scripts/dev-net.sh shares
    #[arg(required_unless_present = "list")]
    url: Option<String>,
}

fn main() -> ExitCode {
    let Err(error) = start(Cli::parse()) else {
        return ExitCode::SUCCESS;
    };
    eprintln!("error: {error}");
    ExitCode::FAILURE
}

fn start(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let Some(url) = cli.url.filter(|_| !cli.list) else {
        print!("{}", misbehaviour::list());
        return Ok(());
    };
    let own = cli.dev_net.join("testpeer");
    let options = Options {
        url: RepoUrl::parse(&url)?,
        misbehaviour: cli.misbehave,
        nodes: nodes(&cli.dev_net)?,
        messages: own.join("messages"),
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        // It connects to nothing before it is used.
        let tor = Tor::new(&own.join("tor")).await?;
        match run(tor, Waits::default(), options, io::stdout()).await? {}
    })
}

/// The data folders of all nodes that were ever started.
fn nodes(dev_net: &Path) -> io::Result<Vec<PathBuf>> {
    let mut nodes = Vec::new();
    for entry in fs::read_dir(dev_net)? {
        let data_dir = entry?.path().join("home/.local/share/gittorrent");
        if data_dir.is_dir() {
            nodes.push(data_dir);
        }
    }
    Ok(nodes)
}
