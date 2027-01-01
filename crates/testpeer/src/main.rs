//! TEST ONLY: the program that `scripts/dev-net.sh testpeer` runs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use gittorrent_core::url::RepoUrl;
use gittorrent_net::swarm::Waits;
use gittorrent_net::tor::Tor;
use gittorrent_testpeer::ask::ask;
use gittorrent_testpeer::compare::{self, compare};
use gittorrent_testpeer::misbehaviour::{self, Misbehaviour};
use gittorrent_testpeer::{Options, run};

/// Joins a repo as a peer that shows everything it receives, until Ctrl+C stops
/// it
#[derive(Parser)]
#[command(
    override_usage = "scripts/dev-net.sh testpeer [--misbehave <NAME>] '<URL>'
       scripts/dev-net.sh testpeer --ask '<URL>'
       scripts/dev-net.sh testpeer --compare '<URL-1>' '<URL-2>'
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
    /// Ask the node at this URL which state and patches it offers, then stop
    #[arg(long, conflicts_with_all = ["misbehave", "compare"])]
    ask: bool,
    /// Look for anything that links two repos on the same node to each other, then
    /// stop
    #[arg(long, num_args = 2, value_names = ["URL-1", "URL-2"], conflicts_with_all = ["misbehave", "url"])]
    compare: Option<Vec<String>>,
    /// The URL of a repo that a node started by scripts/dev-net.sh shares
    #[arg(required_unless_present_any = ["list", "compare"])]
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
    if cli.list {
        print!("{}", misbehaviour::list());
        return Ok(());
    }
    let own = cli.dev_net.join("testpeer");
    let (nodes, messages) = (nodes(&cli.dev_net)?, own.join("messages"));
    let runtime = tokio::runtime::Runtime::new()?;
    // It connects to nothing before it is used.
    let tor = async || Tor::new(&own.join("tor")).await;
    if let Some([first, second]) = cli.compare.as_deref() {
        let options = compare::Options {
            urls: [RepoUrl::parse(first)?, RepoUrl::parse(second)?],
            nodes,
            messages,
        };
        return runtime.block_on(async {
            let outputs = [io::stdout(), io::stdout()];
            Ok(compare(tor().await?, Waits::default(), options, outputs).await?)
        });
    }
    let options = Options {
        url: RepoUrl::parse(&cli.url.unwrap_or_default())?,
        misbehaviour: cli.misbehave,
        nodes,
        messages,
    };
    if cli.ask {
        return runtime.block_on(async {
            Ok(ask(tor().await?, Waits::default(), &options, io::stdout()).await?)
        });
    }
    runtime.block_on(async {
        match run(tor().await?, Waits::default(), options, io::stdout()).await? {}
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
