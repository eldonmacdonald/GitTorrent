mod init;

use std::error::Error;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gittorrent::{daemon, data_dir};
use gittorrent_core::identity::{Identity, Nickname};

#[derive(Parser)]
#[command(version, about = "Anonymous, hostless git")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the identity you sign your work with
    #[command(subcommand)]
    Identity(IdentityCommand),
    /// Share this git repo: the current branch and the tags in its history
    Init {
        /// Share every local branch and tag
        #[arg(long)]
        all: bool,
    },
    /// Control the background process that shares your repos
    #[command(subcommand, hide = true)]
    Daemon(DaemonCommand),
}

#[derive(Subcommand)]
enum IdentityCommand {
    /// Create your identity, which is then used in every repo
    Create,
    /// Show your nickname and key fingerprint
    Show,
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Run the daemon in this terminal. Other commands start it by themselves
    Run,
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), Box<dyn Error>> {
    let data_dir = data_dir()?;
    match command {
        Command::Identity(IdentityCommand::Create) => create_identity(&data_dir),
        Command::Identity(IdentityCommand::Show) => show_identity(&data_dir),
        Command::Init { all } => init::init(&data_dir, all),
        Command::Daemon(DaemonCommand::Run) => daemon::run(&data_dir),
    }
}

fn create_identity(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(identity) = Identity::load(data_dir)? {
        print_identity(&identity);
        return Err("an identity already exists, so nothing was changed".into());
    }

    println!("Choose a nickname that you don't use anywhere else. Reusing one can link");
    println!("your work here to your other accounts. You can't change it later.");
    print!("Nickname: ");
    io::stdout().flush()?;
    let mut line = Vec::new();
    io::stdin().lock().read_until(b'\n', &mut line)?;
    // Invalid UTF-8 becomes a character that nicknames can't contain.
    let line = String::from_utf8_lossy(&line);
    let nickname = Nickname::parse(line.strip_suffix('\n').unwrap_or(&line))?;

    let identity = Identity::generate(nickname)?;
    identity.save(data_dir)?;
    println!("Created your identity.");
    print_identity(&identity);
    Ok(())
}

fn show_identity(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    print_identity(&load_identity(data_dir)?);
    Ok(())
}

fn load_identity(data_dir: &Path) -> Result<Identity, Box<dyn Error>> {
    let identity = Identity::load(data_dir)?
        .ok_or("there is no identity yet. To create one, run: gittorrent identity create")?;
    Ok(identity)
}

fn print_identity(identity: &Identity) {
    println!("Nickname:    {}", identity.nickname());
    println!("Fingerprint: {}", identity.fingerprint());
}
