use std::env;
use std::error::Error;
use std::path::Path;

use gittorrent_gitio::repo::Repo;

/// Hides the time of the commit that git has just made. Git runs this through
/// the hook with this name.
pub fn run(name: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    hide_time(name, args).map_err(|error| {
        format!("the time of this commit isn't hidden: {error}. To try again, run: git commit --amend --no-edit").into()
    })
}

fn hide_time(name: &str, args: &[String]) -> Result<(), Box<dyn Error>> {
    let repo = Repo::open(Path::new("."))?;
    let is_new = match name {
        "post-commit" | "post-applypatch" => true,
        // `git merge --squash` leaves the commit to the user.
        "post-merge" => args.first().is_some_and(|squash| squash == "0") && is_new_merge(&repo)?,
        _ => return Err(format!("the hook '{name}' doesn't follow a new commit").into()),
    };
    if is_new && repo.hide_time_of_newest_commit()? {
        eprintln!("note: removed the signature of this commit, because it would show who you are");
    }
    Ok(())
}

/// Whether `git merge` made a commit. Otherwise it only moved the branch to one
/// that already existed, which can be someone else's, or published.
fn is_new_merge(repo: &Repo) -> Result<bool, Box<dyn Error>> {
    // Git tells its hooks which commits it merged, through the names of variables.
    // They are the parents of a commit that it made. If it only moved the branch,
    // the one that it merged is the newest commit itself.
    let parents = repo.parents()?;
    Ok(parents
        .iter()
        .any(|parent| env::var_os(format!("GITHEAD_{parent}")).is_some()))
}
