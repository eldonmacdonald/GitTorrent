//! Makes a patch, like a contributor whose program doesn't check anything.

use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use gittorrent_core::chunks::Manifest;
use gittorrent_core::identity::Identity;
use gittorrent_core::records::{Patch, State};
use gittorrent_gitio::pack::Show;
use gittorrent_gitio::repo::Repo as GitRepo;

use crate::readable::split_signed;
use crate::{Pack, Repo};

/// Who made a commit, and when, as git writes it. Nothing in it is real.
pub const REVEALING: &str = "Real Name <real@example.com> 1700000001 +0530";

/// The first moment of 2026 in UTC.
const MIDNIGHT: u64 = 1_767_225_600;

/// The title of a patch in which something else is wrong.
pub const TITLE: &str = "Improve it";

/// What the commits of an honest contributor with this nickname say instead.
pub fn stamp(author: &Identity, nickname: &str) -> String {
    let email = author.public_key().email();
    format!("{nickname} <{email}> {MIDNIGHT} +0000")
}

/// Makes a commit with this stamp and title on top of the default branch, and adds its pack
/// to what the test peer serves. Returns the signed record of a patch with that commit.
pub fn add(
    repo: &mut Repo,
    author: &Identity,
    nickname: &str,
    stamp: &str,
    title: &str,
) -> Result<Vec<u8>, String> {
    let (_, state): (_, State) =
        split_signed(&repo.records.state).ok_or("can't read the repo's records")?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = dir.path();
    let base = &state.refs[&state.default_branch];
    let format = if base.len() == 64 { "sha256" } else { "sha1" };
    let init = ["init", "--quiet", "--bare", "--object-format", format];
    git(dir, &init, "")?;
    let make = || {
        let git_repo = GitRepo::open(dir)?;
        for pack in &repo.packs {
            let mut import = git_repo.import(Show::Problems)?;
            import.write(&pack.content)?;
            import.finish()?;
        }
        std::io::Result::Ok(git_repo)
    };
    let git_repo = make().map_err(|e| e.to_string())?;
    let tree = git(dir, &["rev-parse", &format!("{base}^{{tree}}")], "")?;
    let commit =
        format!("tree {tree}\nparent {base}\nauthor {stamp}\ncommitter {stamp}\n\n{title}\n");
    let head = git(
        dir,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        &commit,
    )?;
    let pack = || {
        let mut file = tempfile::tempfile()?;
        let published: Vec<_> = state.refs.values().map(String::as_str).collect();
        git_repo.write_new_pack(&[&head], &published, &file)?;
        let mut content = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut content)?;
        let manifest = Manifest::of(&content[..])?;
        std::io::Result::Ok(Pack {
            id: manifest.id(),
            manifest,
            content,
        })
    };
    let pack = pack().map_err(|e| e.to_string())?;
    let patch = Patch {
        repo: state.repo,
        author: author.public_key(),
        random: [7; 32],
        revision: 1,
        nickname: nickname.to_owned(),
        title: title.to_owned(),
        day: u32::try_from(MIDNIGHT / (24 * 60 * 60)).expect("it is small"),
        base: vec![base.clone()],
        head,
        pack: pack.id,
    };
    repo.packs.push(pack);
    Ok(patch.sign(author))
}

/// Runs git without the user's settings, and returns the line that it prints.
fn git(dir: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let run = || {
        let mut git = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = git.stdin.take() {
            stdin.write_all(input.as_bytes())?;
        }
        git.wait_with_output()
    };
    let output = run().map_err(|e| format!("can't run git: {e}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git says: {}", error.trim()));
    }
    let printed = String::from_utf8_lossy(&output.stdout);
    Ok(printed.trim().to_owned())
}
