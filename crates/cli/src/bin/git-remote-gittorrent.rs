//! Git runs this for URLs that start with `gittorrent://`. They talk through
//! stdin and stdout, as `git help remote-helpers` describes.

use std::error::Error;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use gittorrent::{data_dir, local};
use gittorrent_core::chunks::PackId;
use gittorrent_core::records::State;
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::repo::Repo;
use gittorrent_net::swarm::{Piece, Summary};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    // Git passes the name of the remote, then its URL.
    let url = std::env::args()
        .nth(2)
        .ok_or("git runs this program by itself. Use a command such as: git ls-remote <url>")?;
    let url = RepoUrl::parse(&url)?;

    let mut stdout = io::stdout().lock();
    let mut options = Options::default();
    // The packs of the state that git was told about.
    let mut packs = Vec::new();
    let mut is_fetching = false;
    for line in io::stdin().lock().lines() {
        let line = line?;
        match line.split(' ').next().unwrap_or_default() {
            // Git asks for each branch and tag that it wants, then sends this.
            "" if is_fetching => {
                download(&url, &packs, &options)?;
                is_fetching = false;
                writeln!(stdout)?;
            }
            "" => break,
            "capabilities" => writeln!(stdout, "fetch\noption\npush\nobject-format\n")?,
            "option" => {
                let known = options.set(&line);
                writeln!(stdout, "{}", if known { "ok" } else { "unsupported" })?;
            }
            "list" => {
                if io::stderr().is_terminal() {
                    eprintln!("Connecting through Tor. This can take a minute...");
                }
                let state = local::state(&data_dir()?, url.clone())?;
                write!(stdout, "{}", list(&state))?;
                packs = state.packs;
            }
            "fetch" => is_fetching = true,
            "push" => return Err("publishing changes isn't possible yet".into()),
            _ => return Err(format!("git asked for something unknown: {line}").into()),
        }
        stdout.flush()?;
    }
    Ok(())
}

/// What the user asked git to show.
#[derive(Default)]
struct Options {
    progress: bool,
    quiet: bool,
}

impl Options {
    /// Takes a line such as `option progress true`. Returns whether this program
    /// follows that option.
    fn set(&mut self, line: &str) -> bool {
        match line.split(' ').collect::<Vec<_>>()[..] {
            ["option", "progress", value] => self.progress = value == "true",
            ["option", "verbosity", value] => self.quiet = value == "0",
            ["option", "object-format", ..] => {}
            _ => return false,
        }
        true
    }
}

/// Adds everything that is official to the git repo that this runs in.
fn download(url: &RepoUrl, packs: &[PackId], options: &Options) -> Result<(), Box<dyn Error>> {
    let repo = Repo::open(Path::new("."))?;
    let mut import = None;
    let summary = local::download(&data_dir()?, url.clone(), packs.to_vec(), |piece| {
        let mut current = match import.take() {
            Some(import) => import,
            None => repo.import(options.progress)?,
        };
        match piece {
            Piece::Chunk(chunk) => {
                current.write(&chunk)?;
                import = Some(current);
            }
            Piece::EndOfPack => current.finish()?,
        }
        Ok(())
    })?;
    if !options.quiet {
        eprintln!("{}", describe(&summary));
    }
    Ok(())
}

fn describe(summary: &Summary) -> String {
    match summary.peers {
        0 => "Downloaded nothing, because this computer already has the repo.".to_owned(),
        1 => format!("Downloaded {} from 1 peer.", size(summary.bytes)),
        peers => format!("Downloaded {} from {peers} peers.", size(summary.bytes)),
    }
}

fn size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "only one digit is shown")]
    let in_units = |unit: u64| bytes as f64 / unit as f64;
    match bytes {
        1 => "1 byte".to_owned(),
        0..1_000 => format!("{bytes} bytes"),
        1_000..999_950 => format!("{:.1} kB", in_units(1_000)),
        999_950..999_950_000 => format!("{:.1} MB", in_units(1_000_000)),
        _ => format!("{:.1} GB", in_units(1_000_000_000)),
    }
}

/// Lists the branches and tags, and which branch is the default one.
fn list(state: &State) -> String {
    let mut list = String::new();
    if state.refs.values().any(|hash| hash.len() == 64) {
        list += ":object-format sha256\n";
    }
    list += &format!("@{} HEAD\n", state.default_branch);
    for (name, hash) in &state.refs {
        list += &format!("{hash} {name}\n");
    }
    list + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_only_the_options_it_knows() {
        let mut options = Options::default();
        assert!(options.set("option progress true"));
        assert!(options.set("option verbosity 1"));
        assert!(options.set("option object-format true"));
        assert!(options.progress && !options.quiet);
        assert!(options.set("option progress false"));
        assert!(options.set("option verbosity 0"));
        assert!(!options.progress && options.quiet);

        for unknown in ["option depth 1", "option filter blob:none", "option"] {
            assert!(!options.set(unknown), "{unknown}");
        }
    }

    #[test]
    fn a_summary_says_how_much_came_from_how_many_peers() {
        let summary = |bytes, peers| describe(&Summary { bytes, peers });
        assert!(summary(0, 0).contains("already has the repo"));
        for (bytes, peers, expected) in [
            (1, 1, "1 byte from 1 peer"),
            (999, 1, "999 bytes from 1 peer"),
            (1_000, 2, "1.0 kB from 2 peers"),
            (999_949, 1, "999.9 kB from 1 peer"),
            (999_950, 1, "1.0 MB from 1 peer"),
            (20_440_000, 1, "20.4 MB from 1 peer"),
            (999_950_000, 1, "1.0 GB from 1 peer"),
        ] {
            assert_eq!(summary(bytes, peers), format!("Downloaded {expected}."));
        }
    }
}
