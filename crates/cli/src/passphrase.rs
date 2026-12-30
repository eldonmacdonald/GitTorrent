//! Asks for the passphrase, and signs with the key that it unlocks.

use std::env;
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use gittorrent_core::identity::Passphrase;
use gittorrent_core::records::{Genesis, Records, State};
use rustix::process::getpgrp;
use rustix::termios::{self, LocalModes, OptionalActions, Termios};
use zeroize::Zeroizing;

use crate::local;

/// Reads a passphrase from stdin. If that is a terminal, it doesn't show it.
pub fn read(prompt: &str) -> Result<Passphrase, Box<dyn Error>> {
    let stdin = io::stdin();
    let terminal = stdin.is_terminal().then(|| stdin.as_fd());
    read_from(&mut stdin.lock(), terminal, &mut io::stdout(), prompt)
}

/// Asks for the passphrase in the terminal, unless the key is already unlocked.
pub fn ensure_unlocked(data_dir: &Path) -> Result<(), Box<dyn Error>> {
    once_unlocked(data_dir, || Ok(local::is_unlocked(data_dir)?.then_some(())))
}

/// Does the same as `Records::new` with this node's key.
pub fn sign_new_repo(
    data_dir: &Path,
    genesis: &Genesis,
    state: &State,
) -> Result<Records, Box<dyn Error>> {
    once_unlocked(data_dir, || local::sign_new_repo(data_dir, genesis, state))
}

/// Does the same as `State::sign` with this node's key.
pub fn sign(data_dir: &Path, state: &State) -> Result<Vec<u8>, Box<dyn Error>> {
    once_unlocked(data_dir, || local::sign(data_dir, state))
}

/// Repeats an action that returns `None` if the key is locked, after asking for the
/// passphrase. The key can lock again at any time, even just after that.
fn once_unlocked<T>(
    data_dir: &Path,
    action: impl Fn() -> Result<Option<T>, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    loop {
        if let Some(result) = action()? {
            return Ok(result);
        }
        local::unlock(data_dir, ask()?)?;
    }
}

/// Reads a passphrase from the terminal, even if git uses stdin and stdout.
fn ask() -> Result<Passphrase, Box<dyn Error>> {
    let mut terminal = terminal().ok_or(
        "your key is locked, and there is no terminal to ask for the passphrase in. First run this in a terminal: gittorrent identity unlock",
    )?;
    let mut input = BufReader::new(terminal.try_clone()?);
    let shown = terminal.try_clone()?;
    let prompt = "Passphrase of your GitTorrent identity: ";
    read_from(&mut input, Some(shown.as_fd()), &mut terminal, prompt)
}

/// Opens the terminal that this program runs in, if the user can answer there.
fn terminal() -> Option<File> {
    // Git's own setting for this.
    if env::var("GIT_TERMINAL_PROMPT").is_ok_and(|value| is_off(&value)) {
        return None;
    }
    let options = File::options().read(true).write(true).open("/dev/tty");
    let terminal = options.ok()?;
    // Reading from the background would stop this program without a word, such as
    // when an editor was started in a terminal with `&`.
    (termios::tcgetpgrp(&terminal).ok()? == getpgrp()).then_some(terminal)
}

/// Whether git takes this value as a "no".
fn is_off(value: &str) -> bool {
    ["0", "false", "no", "off"].contains(&value.to_ascii_lowercase().as_str())
}

fn read_from(
    input: &mut impl BufRead,
    terminal: Option<BorrowedFd>,
    output: &mut impl Write,
    prompt: &str,
) -> Result<Passphrase, Box<dyn Error>> {
    // Before the prompt, so that nothing typed after it can be seen.
    let hidden = terminal.map(HiddenInput::start).transpose()?;
    write!(output, "{prompt}")?;
    output.flush()?;
    // It rarely has to grow, which would leave copies in memory.
    let mut line = Zeroizing::new(Vec::with_capacity(1024));
    let result = input.read_until(b'\n', &mut line);
    drop(hidden);
    // The terminal didn't show the Enter key either.
    writeln!(output)?;
    result?;
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(Passphrase::new(line)?)
}

/// While this exists, the terminal doesn't show what is typed. If Ctrl+C ends the
/// program, the shell puts the terminal's settings back.
struct HiddenInput<'a> {
    terminal: BorrowedFd<'a>,
    before: Termios,
}

impl<'a> HiddenInput<'a> {
    fn start(terminal: BorrowedFd<'a>) -> io::Result<Self> {
        let before = termios::tcgetattr(terminal)?;
        let mut hidden = before.clone();
        hidden.local_modes.remove(LocalModes::ECHO);
        termios::tcsetattr(terminal, OptionalActions::Flush, &hidden)?;
        Ok(Self { terminal, before })
    }
}

impl Drop for HiddenInput<'_> {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(self.terminal, OptionalActions::Now, &self.before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_passphrase_is_one_whole_line() {
        let read = |input: &str| {
            let mut output = Vec::new();
            let result = read_from(&mut input.as_bytes(), None, &mut output, "Prompt: ");
            assert_eq!(output, b"Prompt: \n");
            result.map_err(|error| error.to_string())
        };
        let expected = |text: &str| Passphrase::new(Zeroizing::new(text.into())).unwrap();
        for (input, passphrase) in [
            ("secret\n", "secret"),
            ("secret", "secret"),
            (" two words \nnext line\n", " two words "),
            ("pässwörd\n", "pässwörd"),
        ] {
            assert_eq!(read(input), Ok(expected(passphrase)), "{input:?}");
        }
        for empty in ["", "\n", "\nsecret\n"] {
            let error = read(empty).unwrap_err();
            assert_eq!(error, "the passphrase can't be empty", "{empty:?}");
        }
    }

    #[test]
    fn follows_gits_setting_for_prompts() {
        for off in ["0", "false", "FALSE", "no", "off"] {
            assert!(is_off(off), "{off}");
        }
        for on in ["1", "true", "yes", "on"] {
            assert!(!is_off(on), "{on}");
        }
    }
}
