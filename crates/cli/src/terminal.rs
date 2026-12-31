//! Asks the user something in the terminal, even if git uses stdin and stdout.

use std::env;
use std::fs::File;
use std::io::{self, BufRead, Write};

use rustix::process::getpgrp;
use rustix::termios;

/// Opens the terminal that this program runs in, if the user can answer there.
pub(crate) fn open() -> Option<File> {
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

/// Asks whether to go on, such as with "To delete it anyway, type yes: ". Without an
/// answer, that is a no.
pub fn confirm(
    input: &mut impl BufRead,
    output: &mut impl Write,
    question: &str,
) -> io::Result<bool> {
    write!(output, "{question}")?;
    output.flush()?;
    let mut answer = Vec::new();
    input.read_until(b'\n', &mut answer)?;
    if answer.last() != Some(&b'\n') {
        // Otherwise, whatever comes next would be on the same line.
        writeln!(output)?;
    }
    Ok(answer.trim_ascii().eq_ignore_ascii_case(b"yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_gits_setting_for_prompts() {
        for off in ["0", "false", "FALSE", "no", "off"] {
            assert!(is_off(off), "{off}");
        }
        for on in ["1", "true", "yes", "on"] {
            assert!(!is_off(on), "{on}");
        }
    }

    #[test]
    fn only_a_clear_yes_counts() {
        for (answer, expected) in [
            ("yes\n", true),
            (" YES \r\n", true),
            ("yes", true),
            ("y\n", false),
            ("no\n", false),
            ("\n", false),
            ("\nyes\n", false),
            ("yes, no\n", false),
            ("", false),
        ] {
            let mut output = Vec::new();
            let confirmed = confirm(&mut answer.as_bytes(), &mut output, "Go on? ").unwrap();
            assert_eq!(confirmed, expected, "{answer:?}");
            let output = String::from_utf8(output).unwrap();
            assert!(output.starts_with("Go on? "), "{output}");
            assert_eq!(output.ends_with('\n'), !answer.contains('\n'), "{answer:?}");
        }
    }
}
