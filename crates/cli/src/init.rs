use std::error::Error;
use std::io::{self, IsTerminal, Seek};
use std::path::Path;

use gittorrent::{commits, history, links, local, passphrase, seed};
use gittorrent_core::chunks::Manifest;
use gittorrent_core::files::describe;
use gittorrent_core::records::{Genesis, State};
use gittorrent_core::store::Store;
use gittorrent_core::url::{RepoUrl, URL_SCHEME};
use gittorrent_gitio::repo::Repo;
use gittorrent_net::protocol::{MAX_MANIFEST, MAX_RECORDS};

/// Shares the git repo in the current folder.
pub fn init(data_dir: &Path, all: bool) -> Result<(), Box<dyn Error>> {
    let repo = Repo::open(Path::new("."))?;
    let store = Store::new(data_dir);
    let state = if let Some(state) = find_shared(&repo, &store)? {
        let url = host(data_dir, &state)?;
        println!("This repo is already shared, so nothing was changed. It shares:");
        print_shared(&state, &url);
        state
    } else {
        let Shared {
            state,
            url,
            remote,
            note,
        } = share(data_dir, &repo, &store, all)?;
        println!("Shared this repo:");
        print_shared(&state, &url);
        if remote != "origin" {
            println!("This repo already has a remote named 'origin', which wasn't changed.");
        }
        println!("Added the URL as the remote '{remote}'.");
        if let Some(note) = note {
            println!("{note}");
        }
        // If this fails, such as on another drive, it only takes up more space.
        if let Ok(true) = seed::share_new_pack(data_dir, &repo, state.repo, state.packs[0]) {
            println!(
                "What you shared is now on this computer twice. To free that space, run: git gc"
            );
        }
        state
    };
    println!("{}", commits::protect(data_dir, &repo)?);
    if let Some(note) = links::describe_lfs(&repo, &state)? {
        println!("{note}");
    }

    println!("Connecting to Tor, so that others can reach it. This can take a minute...");
    local::wait_until_reachable(data_dir, state.repo).map_err(|error| {
        format!("nobody can reach this repo yet: {error}. GitTorrent keeps trying in the background. To check again, run: gittorrent init")
    })?;
    println!("Others can reach it now, whenever this computer is on and connected.");
    Ok(())
}

/// A repo that was shared for the first time.
struct Shared {
    state: State,
    url: RepoUrl,
    /// The name of the remote with that URL.
    remote: &'static str,
    /// What became of the original history, if that isn't what is shared.
    note: Option<String>,
}

/// Shares a repo for the first time in the way that the user chooses, or changes nothing.
fn share(data_dir: &Path, repo: &Repo, store: &Store, all: bool) -> Result<Shared, Box<dyn Error>> {
    let identity = crate::load_identity(data_dir)?;
    let snapshot = repo.snapshot(all)?;
    let history::Prepared { snapshot, original } =
        history::prepare(repo, identity.profile(), snapshot)?;
    // Preparing a large repo takes a while, so this comes first.
    passphrase::ensure_unlocked(data_dir)?;
    if io::stderr().is_terminal() {
        eprintln!("Preparing it for others to download. This takes a while if it is large...");
    }
    // It has no name, so nothing is left behind if this is stopped.
    let mut pack =
        tempfile::tempfile_in(data_dir).map_err(|e| describe(e, "can't write to", data_dir))?;
    repo.write_pack(&snapshot, &pack)?;
    pack.rewind()?;
    let manifest = Manifest::of(&pack)?;
    if manifest.encode().len() > MAX_MANIFEST {
        return Err("this repo is too large to share".into());
    }

    let genesis = Genesis::generate(identity.profile().key)?;
    let state = State {
        repo: genesis.id(),
        number: 1,
        default_branch: snapshot.default_branch,
        refs: snapshot.refs,
        packs: vec![manifest.id()],
    };
    let records = passphrase::sign_new_repo(data_dir, &genesis, &state)?;
    if records.size() > MAX_RECORDS {
        return Err("this repo has too many branches and tags to share".into());
    }

    store.add(state.repo, &records, &mut [(manifest, pack)], &[])?;
    let url = match host(data_dir, &state) {
        Ok(url) => url,
        Err(error) => {
            store.remove(state.repo)?;
            return Err(error);
        }
    };
    let remote = match add_remote(repo, &url) {
        Ok(remote) => remote,
        Err(error) => {
            // Without a remote, the user couldn't tell that the repo is shared.
            local::remove(data_dir, state.repo)?;
            return Err(error);
        }
    };
    // This comes last, so that nothing else can fail after the branches have moved.
    match original.set_aside(repo, state.repo) {
        Ok(note) => Ok(Shared {
            state,
            url,
            remote,
            note,
        }),
        Err(error) => {
            local::remove(data_dir, state.repo)?;
            repo.remove_new_remote(remote)?;
            Err(format!("nothing was shared, because this repo's branches and tags couldn't be changed: {error}").into())
        }
    }
}

/// Makes the daemon serve a stored repo, and returns the repo's URL.
fn host(data_dir: &Path, state: &State) -> Result<RepoUrl, Box<dyn Error>> {
    Ok(RepoUrl {
        repo: state.repo,
        peers: vec![local::host(data_dir, state.repo)?],
    })
}

/// Finds the state of the repo that a remote's URL points to, if there is one.
fn find_shared(repo: &Repo, store: &Store) -> Result<Option<State>, Box<dyn Error>> {
    let mut remotes = repo.remotes()?;
    remotes.retain(|(_, url)| url.starts_with(URL_SCHEME));
    for (_, url) in &remotes {
        if let Ok(url) = RepoUrl::parse(url)
            && let Some(state) = store.state(url.repo)?
        {
            return Ok(Some(state));
        }
    }
    match remotes.first() {
        None => Ok(None),
        Some((name, url)) => Err(format!(
            "the remote '{name}' is {url}, but this node doesn't have that repo. To share this one under a new ID, first run: git remote remove {name}"
        )
        .into()),
    }
}

/// Adds the repo's URL as a remote, and returns the remote's name.
fn add_remote(repo: &Repo, url: &RepoUrl) -> Result<&'static str, Box<dyn Error>> {
    for name in ["origin", "gittorrent"] {
        if repo.add_remote(name, &url.to_string())? {
            return Ok(name);
        }
    }
    Err("this repo already has remotes named 'origin' and 'gittorrent'. Rename one of them, such as with: git remote rename gittorrent old".into())
}

fn print_shared(state: &State, url: &RepoUrl) {
    for name in state.refs.keys() {
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            println!("  branch {branch}");
        } else if let Some(tag) = name.strip_prefix("refs/tags/") {
            println!("  tag    {tag}");
        }
    }
    println!("URL: {url}");
    // Some shells treat the ? in the URL as a wildcard, so it needs quotes. The
    // folder needs a name, or git would use the whole URL. The name of the
    // founder's own folder could give something away, so this is a neutral one.
    let folder = &state.repo.to_string()[..8];
    println!("To clone it, run: git clone '{url}' repo-{folder}");
}
