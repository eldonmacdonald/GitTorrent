mod backup;
mod hook;
mod init;
mod status;
mod unseed;

use std::error::Error;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use gittorrent::sync::Times;
use gittorrent::{
    autostart, commits, daemon, data_dir, local, passphrase, review, scrub, sending, stop,
};
use gittorrent_core::config::Config;
use gittorrent_core::identity::{Identity, LockedIdentity, Nickname, Profile};
use gittorrent_gitio::repo::Repo;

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
    /// Remove your real name, exact times and signatures from commits and tags that aren't
    /// published yet
    Scrub,
    /// Work with patches that you or others submitted
    #[command(subcommand)]
    Patch(PatchCommand),
    /// Show whether everything works, your repos, and recent problems
    Status {
        /// Also show each peer's address and the Tor circuits of the last hour
        #[arg(long)]
        verbose: bool,
    },
    /// Stop seeding a repo, and delete what this node stores of it
    Unseed {
        /// The repo's ID, which `gittorrent status` shows
        repo_id: String,
    },
    /// List the settings of this node, or change one
    Config {
        #[arg(requires = "value")]
        setting: Option<String>,
        value: Option<String>,
    },
    /// Control the background process that shares your repos
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Git runs this after it makes a commit
    #[command(hide = true)]
    Hook { name: String, args: Vec<String> },
}

#[derive(Subcommand)]
enum IdentityCommand {
    /// Create your identity, which is then used in every repo
    Create,
    /// Show your nickname and key fingerprint
    Show,
    /// Write an encrypted backup of your identity to a new file
    Export { file: PathBuf },
    /// Restore your identity from a backup, such as on another computer
    Import { file: PathBuf },
    /// Enter your passphrase now, such as for an editor that can't ask for it
    Unlock,
}

#[derive(Subcommand)]
enum PatchCommand {
    /// List this git repo's patches that aren't merged, with their titles and who submitted them
    List,
    /// Send a patch that you submitted now, instead of after a random time
    Send {
        /// The patch's ID, which the push printed
        id: String,
    },
}

#[derive(Subcommand)]
enum DaemonCommand {
    /// Run the daemon in this terminal. Other commands start it by themselves
    Run,
    /// Stop the daemon until a command next needs it
    Stop,
    /// Choose whether the daemon starts when you log in. By default, it doesn't
    Autostart { switch: Switch },
    /// Show how often the daemon syncs each repo
    Times,
}

#[derive(Clone, ValueEnum)]
enum Switch {
    On,
    Off,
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
        Command::Hook { name, args } => hook::run(&name, &args),
        Command::Identity(IdentityCommand::Create) => create_identity(&data_dir),
        Command::Identity(IdentityCommand::Show) => show_identity(&data_dir),
        Command::Identity(IdentityCommand::Export { file }) => backup::export(&data_dir, &file),
        Command::Identity(IdentityCommand::Import { file }) => backup::import(&data_dir, &file),
        Command::Identity(IdentityCommand::Unlock) => unlock_identity(&data_dir),
        Command::Init { all } => init::init(&data_dir, all),
        Command::Scrub => scrub(&data_dir),
        Command::Patch(PatchCommand::List) => list_patches(&data_dir),
        Command::Patch(PatchCommand::Send { id }) => {
            println!("{}", sending::send_now(&data_dir, &id)?);
            Ok(())
        }
        Command::Status { verbose } => status::show(&data_dir, verbose),
        Command::Unseed { repo_id } => unseed::unseed(&data_dir, &repo_id),
        Command::Config { setting, value } => configure(&data_dir, setting.zip(value)),
        Command::Daemon(DaemonCommand::Run) => daemon::run(&data_dir),
        Command::Daemon(DaemonCommand::Stop) => stop_daemon(&data_dir),
        Command::Daemon(DaemonCommand::Autostart { switch }) => set_autostart(&data_dir, &switch),
        Command::Daemon(DaemonCommand::Times) => {
            println!("{}", Times::current());
            Ok(())
        }
    }
}

fn create_identity(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(identity) = LockedIdentity::load(data_dir)? {
        print_identity(identity.profile());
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

    println!("Choose a passphrase. Without it, nobody who gets your files can act as you.");
    println!("If you forget it, there is no way to recover your identity, even with a backup.");
    let passphrase = passphrase::read("Passphrase: ")?;
    if passphrase != passphrase::read("The same passphrase again: ")? {
        return Err("these two passphrases are different, so no identity was created".into());
    }

    let identity = Identity::generate(nickname)?;
    identity.save(data_dir, &passphrase)?;
    println!("Created your identity.");
    print_identity(&identity.profile());
    // Repos that were cloned before now use it too.
    commits::update(data_dir)?;
    backup::offer(data_dir)
}

fn show_identity(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    print_identity(load_identity(data_dir)?.profile());
    Ok(())
}

fn unlock_identity(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    load_identity(data_dir)?;
    local::unlock(data_dir, passphrase::read("Passphrase: ")?)?;
    let minutes = Config::load(data_dir)?.unlock_minutes;
    println!("Unlocked your key for {minutes} min, or until the daemon stops.");
    Ok(())
}

fn scrub(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let identity = load_identity(data_dir)?;
    let repo = Repo::open(Path::new("."))?;
    println!("{}", scrub::scrub(data_dir, &repo, identity.profile())?);
    Ok(())
}

fn list_patches(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let repo = Repo::open(Path::new("."))?;
    println!("{}", review::list(data_dir, &repo)?);
    Ok(())
}

fn stop_daemon(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    if stop::stop(data_dir)? {
        println!("Stopped the daemon. Nobody can get your repos from this node now.");
    } else {
        println!("The daemon isn't running.");
    }
    println!("Commands that need it start it, such as: git fetch");
    if autostart::is_on(data_dir)? {
        println!(
            "It also starts when you next log in. To change that, run: gittorrent daemon autostart off"
        );
    }
    Ok(())
}

fn set_autostart(data_dir: &Path, switch: &Switch) -> Result<(), Box<dyn Error>> {
    match switch {
        Switch::On => {
            autostart::turn_on(data_dir)?;
            println!("From your next login on, the daemon starts whenever you log in.");
            println!("If you move the program gittorrent, run this command again.");
        }
        Switch::Off => {
            autostart::turn_off(data_dir)?;
            println!("The daemon doesn't start when you log in.");
            println!(
                "If it is running now, it keeps running. To stop it, run: gittorrent daemon stop"
            );
        }
    }
    Ok(())
}

/// Changes a setting, if there is one to change, and lists them all.
fn configure(data_dir: &Path, change: Option<(String, String)>) -> Result<(), Box<dyn Error>> {
    let mut config = Config::load(data_dir)?;
    if let Some((setting, value)) = change {
        config.set(&setting, &value)?;
        config.save(data_dir)?;
    }
    print!("{config}");
    Ok(())
}

fn load_identity(data_dir: &Path) -> Result<LockedIdentity, Box<dyn Error>> {
    let identity = LockedIdentity::load(data_dir)?
        .ok_or("there is no identity yet. To create one, run: gittorrent identity create")?;
    Ok(identity)
}

fn print_identity(identity: &Profile) {
    println!("Nickname:    {}", identity.nickname);
    println!("Fingerprint: {}", identity.key);
}
