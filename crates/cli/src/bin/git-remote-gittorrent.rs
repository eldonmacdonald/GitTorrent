//! Git runs this for URLs that start with `gittorrent://`. They talk through
//! stdin and stdout, as `git help remote-helpers` describes.

use std::error::Error;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gittorrent::push::{self, Pushed, Update};
use gittorrent::seed::{self, Copies};
use gittorrent::{commits, data_dir, fetch, local};
use gittorrent_core::records::{Records, State};
use gittorrent_core::url::RepoUrl;
use gittorrent_gitio::repo::Repo;
use gittorrent_net::swarm::{Piece, Summary};

const NOTHING_NEW: &str = "Downloaded nothing, because this repo already has everything.";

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
    // What git was told about.
    let mut official = None;
    let mut is_fetching = false;
    let mut has_fetched = false;
    let mut updates = Vec::new();
    for line in io::stdin().lock().lines() {
        let line = line?;
        match line.split(' ').next().unwrap_or_default() {
            // Git asks for each branch and tag that it wants, then sends this.
            "" if is_fetching => {
                let (records, state): &(Records, State) = official
                    .as_ref()
                    .ok_or("git asked for a download too early")?;
                // If this fails, git deletes the clone. Otherwise its new commits
                // would show the user's own name.
                let mut notice = None;
                let repo = Repo::open(Path::new("."))?;
                if options.cloning {
                    notice = Some(commits::protect(&data_dir()?, &repo)?);
                }
                let (copies, imported) = download(&url, &repo, state, &options)?;
                remember_state(&repo, state, records);
                if let Some(notice) = notice.filter(|_| !options.quiet) {
                    eprintln!("{notice}");
                }
                (is_fetching, has_fetched) = (false, true);
                writeln!(stdout)?;
                // Git can go on, whatever else this node still has to get. It waits
                // for this program at the end.
                stdout.flush()?;
                if seed(&url, records, copies, options.quiet) {
                    for pack in imported {
                        // The user still gets what they asked git for.
                        let _ = seed::share_pack(&data_dir()?, url.repo, &pack);
                    }
                }
            }
            // The same for each branch and tag to change.
            "" if !updates.is_empty() => {
                let (records, _): &(Records, State) =
                    official.as_ref().ok_or("git asked for a push too early")?;
                let repo = Repo::open(Path::new("."))?;
                let data_dir = data_dir()?;
                let pushed = push::push(&data_dir, &repo, &url, records, &updates, &options.push)?;
                if let Some(number) = pushed.number.filter(|_| !options.quiet) {
                    eprintln!("Published the official state number {number}.");
                    if let Some(url) = &pushed.new_url {
                        eprintln!("{}", describe_new_url(url));
                    }
                }
                write!(stdout, "{}", report(&updates, &pushed))?;
                updates.clear();
                // The push is done, whatever becomes of this.
                stdout.flush()?;
                if let Some(pack) = pushed.new_pack {
                    let _ = seed::share_new_pack(&data_dir, &repo, url.repo, pack);
                }
                if pushed.number.is_some() {
                    spread(&data_dir, &url, options.quiet);
                }
            }
            "" => {
                // Git doesn't ask for anything if the repo has it all. If something
                // failed, it doesn't send this either.
                if let Some((records, state)) = &official
                    && !has_fetched
                    && fetch::is_fetch()
                {
                    if !options.quiet {
                        eprintln!("{NOTHING_NEW}");
                    }
                    remember_state(&Repo::open(Path::new("."))?, state, records);
                    let copies = Ok(Copies::new(&data_dir()?));
                    seed(&url, records, copies, options.quiet);
                }
                break;
            }
            "capabilities" => writeln!(stdout, "fetch\noption\npush\nobject-format\n")?,
            "option" => {
                let known = options.set(&line);
                writeln!(stdout, "{}", if known { "ok" } else { "unsupported" })?;
            }
            "list" => {
                if io::stderr().is_terminal() {
                    eprintln!("Connecting through Tor. This can take a minute...");
                }
                let (records, problem) = local::records(&data_dir()?, url.clone())?;
                let state = records.verify(url.repo)?;
                if let Some(problem) = problem {
                    // A sync may have got something that this repo doesn't have yet.
                    let is_useful = line == "list"
                        && fetch::is_fetch()
                        && fetch::is_new(&Repo::open(Path::new("."))?, &state)?;
                    if !is_useful {
                        return Err(problem.into());
                    }
                    if !options.quiet {
                        eprintln!(
                            "warning: this gets only what this computer already has, because there was a problem: {problem}"
                        );
                    }
                }
                write!(stdout, "{}", list(&state, line == "list for-push"))?;
                official = Some((records, state));
            }
            "fetch" => is_fetching = true,
            "push" => {
                let update = Update::parse(&line);
                updates.push(update.ok_or_else(|| format!("can't understand git: {line}"))?);
            }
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
    /// Git has just created the repo for this, so it is still empty.
    cloning: bool,
    /// Download everything again.
    refetch: bool,
    push: push::Options,
}

impl Options {
    /// Takes a line such as `option progress true`. Returns whether this program
    /// follows that option.
    fn set(&mut self, line: &str) -> bool {
        match line.split(' ').collect::<Vec<_>>()[..] {
            ["option", "progress", value] => self.progress = value == "true",
            ["option", "verbosity", value] => self.quiet = value == "0",
            ["option", "cloning", value] => self.cloning = value == "true",
            // At first, git says "yes" here.
            ["option", "refetch", value] => self.refetch = value != "false",
            ["option", "dry-run", value] => self.push.dry_run = value == "true",
            ["option", "atomic", value] => self.push.atomic = value == "true",
            // Git quotes names with unusual characters, which this doesn't follow.
            // For those, only --force can drop commits.
            ["option", "cas", lease] if !lease.starts_with('"') => {
                let Some((name, hash)) = lease.rsplit_once(':') else {
                    return false;
                };
                let leases = &mut self.push.leases;
                leases.insert(name.to_owned(), hash.to_owned());
            }
            ["option", "object-format", ..] => {}
            _ => return false,
        }
        true
    }
}

/// Adds everything that is official to a git repo. Returns copies of what it
/// downloaded, if this node needs them, or why they couldn't be made. Also returns
/// where git saved each pack.
fn download(
    url: &RepoUrl,
    repo: &Repo,
    official: &State,
    options: &Options,
) -> Result<(io::Result<Copies>, Vec<PathBuf>), Box<dyn Error>> {
    let data_dir = data_dir()?;
    let mut copies = Ok(Copies::new(&data_dir));
    let packs = if options.refetch {
        fetch::new_packs(official, None)
    } else {
        fetch::packs_to_get(repo, official)?
    };
    if packs.is_empty() {
        if !options.quiet {
            eprintln!("{NOTHING_NEW}");
        }
        return Ok((copies, Vec::new()));
    }
    let needs_copies = seed::is_behind(&data_dir, official);
    let mut import = None;
    let mut imported = Vec::new();
    let summary = local::download(&data_dir, url.clone(), packs, |piece| {
        if needs_copies
            && let Ok(so_far) = &mut copies
            && let Err(error) = so_far.add(&piece)
        {
            copies = Err(error);
        }
        let mut current = match import.take() {
            Some(import) => import,
            None => repo.import(options.progress)?,
        };
        match piece {
            Piece::Chunk(chunk) => {
                current.write(&chunk)?;
                import = Some(current);
            }
            Piece::EndOfPack => imported.push(current.finish()?),
        }
        Ok(())
    })?;
    if !options.quiet {
        eprintln!("{}", describe(&summary));
    }
    Ok((copies, imported))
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

/// Lets the next fetch download only what is new since this state.
fn remember_state(repo: &Repo, state: &State, records: &Records) {
    // The user still gets what they asked git for.
    if let Err(error) = fetch::remember(repo, state, records) {
        eprintln!("warning: the next fetch may download more than it needs to: {error}");
    }
}

/// Lets others get the repo from this node too. Returns whether that worked.
fn seed(url: &RepoUrl, records: &Records, copies: io::Result<Copies>, quiet: bool) -> bool {
    let seed = || seed::seed(&data_dir()?, url, records, copies?);
    match seed() {
        Ok(seeded) => {
            if seeded.is_new && !quiet {
                eprintln!(
                    "This computer now shares the repo too, whenever it is on and connected. To see its URL, run: gittorrent status"
                );
            }
            true
        }
        // The user still gets what they asked git for.
        Err(error) => {
            eprintln!("warning: others can't get this from this computer: {error}");
            false
        }
    }
}

/// Gives what was pushed to someone else who shares the repo, so that this computer isn't
/// needed any more.
fn spread(data_dir: &Path, url: &RepoUrl, quiet: bool) {
    if io::stderr().is_terminal() && !quiet {
        eprintln!("Giving it to others who share this repo. This can take a few minutes...");
    }
    match local::spread(data_dir, url.clone()) {
        Ok(has_other) if !quiet => eprintln!("{}", describe_spread(has_other)),
        Ok(_) => {}
        // It is still published.
        Err(error) => eprintln!("warning: only this computer has this update so far: {error}"),
    }
}

fn describe_spread(has_other: bool) -> &'static str {
    if has_other {
        "Another computer has this update too now, so others can get it even while this one is off."
    } else {
        "Only this computer has this update so far, because nobody else who shares the repo could take it. Others can get it whenever this computer is on and connected."
    }
}

/// What a user has to know after pushing from another computer than before.
fn describe_new_url(url: &RepoUrl) -> String {
    format!(
        "This computer now shares the repo too, at a new URL: {url}\nFrom now on, push only from this computer. The other one misses what you push while it is off."
    )
}

/// Tells git what became of each update.
fn report(updates: &[Update], pushed: &Pushed) -> String {
    let mut report = String::new();
    for (Update { name, .. }, refused) in updates.iter().zip(&pushed.refused) {
        report += &match refused {
            None => format!("ok {name}\n"),
            // Another line would mean something else.
            Some(reason) => format!("error {name} {}\n", reason.replace('\n', " ")),
        };
    }
    report + "\n"
}

/// Lists the branches and tags. Unless this is for a push, which can't change
/// that, it also says which branch is the default one.
fn list(state: &State, for_push: bool) -> String {
    let mut list = String::new();
    if state.refs.values().any(|hash| hash.len() == 64) {
        list += ":object-format sha256\n";
    }
    if !for_push {
        list += &format!("@{} HEAD\n", state.default_branch);
    }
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
        assert!(!options.cloning);
        assert!(options.set("option cloning true"));
        assert!(options.cloning);
        assert!(!options.push.dry_run && !options.push.atomic);
        assert!(options.set("option dry-run true"));
        assert!(options.push.dry_run && !options.push.atomic);
        assert!(options.set("option atomic true"));
        assert!(options.push.atomic);
        assert!(options.set("option cas refs/heads/a:abc"));
        assert_eq!(options.push.leases["refs/heads/a"], "abc");
        assert!(!options.refetch);
        // Git says both.
        for value in ["yes", "true"] {
            options.refetch = false;
            assert!(options.set(&format!("option refetch {value}")));
            assert!(options.refetch);
        }

        for unknown in ["option depth 1", "option filter blob:none", "option"] {
            assert!(!options.set(unknown), "{unknown}");
        }
    }

    #[test]
    fn a_report_has_one_line_for_each_update() {
        let updates = ["push a:refs/heads/a", "push :refs/heads/b"];
        let updates = updates.map(|line| Update::parse(line).unwrap());
        let pushed = Pushed {
            number: Some(2),
            new_url: None,
            new_pack: None,
            refused: vec![None, Some("not\nthis".to_owned())],
        };
        let expected = "ok refs/heads/a\nerror refs/heads/b not this\n\n";
        assert_eq!(report(&updates, &pushed), expected);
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
