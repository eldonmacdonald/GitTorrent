//! TEST ONLY: the program that `scripts/dht-experiment.sh` runs.

use std::io;
use std::path::Path;
use std::process::ExitCode;

use clap::Parser;
use dht_experiment::experiment::{Size, run};
use dht_experiment::node::Waits;
use gittorrent_net::tor::Tor;

/// Measures how fast and reliable DHT lookups are over real Tor
#[derive(Parser)]
#[command(override_usage = "scripts/dht-experiment.sh [--nodes <NUMBER>] [--lookups <NUMBER>]")]
struct Cli {
    /// How many DHT nodes to start
    #[arg(long, value_name = "NUMBER", default_value_t = 30, value_parser = clap::value_parser!(u8).range(6..))]
    nodes: u8,
    /// How many lookups to try, half of them after a third of the nodes were stopped
    #[arg(long, value_name = "NUMBER", default_value_t = 100, value_parser = clap::value_parser!(u16).range(2..))]
    lookups: u16,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let size = Size {
        nodes: cli.nodes.into(),
        lookups: cli.lookups.into(),
    };
    if let Err(error) = measure(size) {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    // Missing the goal is a result too.
    ExitCode::SUCCESS
}

fn measure(size: Size) -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let tor = async |dir: &Path| Tor::new(dir).await;
    let report = runtime.block_on(run(size, Waits::TOR, dir.path(), tor, &mut io::stdout()))?;
    println!("\n{report}");
    Ok(())
}
