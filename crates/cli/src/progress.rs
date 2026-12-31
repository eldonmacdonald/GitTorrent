//! What the user sees of a download, while it runs and afterwards.

use std::io::Write;

use gittorrent_net::swarm::{Progress, Summary};

/// A line that is replaced whenever there is more to tell, like those of git.
pub struct Line<W: Write> {
    output: W,
    /// How long the text is that it shows now.
    length: usize,
    is_done: bool,
}

impl<W: Write> Line<W> {
    pub fn new(output: W) -> Self {
        Self {
            output,
            length: 0,
            is_done: false,
        }
    }

    pub fn show(&mut self, progress: &Progress) {
        if self.is_done {
            return;
        }
        let text = describe_progress(progress);
        self.is_done = is_done(progress);
        // This covers the rest of a longer text.
        let old = self.length;
        self.write(&format!("\r{text:old$}"));
        self.length = text.len();
        if self.is_done {
            self.end();
        }
    }

    /// Makes room for what others print. The next progress shows the line again.
    pub fn clear(&mut self) {
        if self.length > 0 {
            let old = self.length;
            self.write(&format!("\r{:old$}\r", ""));
            self.length = 0;
        }
    }

    fn end(&mut self) {
        if self.length > 0 {
            self.write("\n");
            self.length = 0;
        }
    }

    fn write(&mut self, text: &str) {
        // The download matters more than what is shown of it.
        let _ = self.output.write_all(text.as_bytes());
        let _ = self.output.flush();
    }
}

impl<W: Write> Drop for Line<W> {
    /// Whatever is printed next, such as an error, gets its own line.
    fn drop(&mut self) {
        self.end();
    }
}

fn is_done(progress: &Progress) -> bool {
    progress.total == Some(progress.chunks)
}

fn describe_progress(progress: &Progress) -> String {
    let chunks = progress.chunks;
    let mut text = match progress.total {
        Some(total) => {
            let percent = (chunks * 100).checked_div(total).unwrap_or(100);
            format!("Downloading: {percent}% ({chunks}/{total} chunks)")
        }
        None => format!("Downloading: {}", count(chunks)),
    };
    text.push_str(&format!(", {}", size(progress.bytes)));
    match progress.peers {
        // It doesn't matter any more who is still connected.
        _ if is_done(progress) => text.push_str(", done."),
        0 => {}
        1 => text.push_str(", from 1 peer"),
        peers => text.push_str(&format!(", from {peers} peers at once")),
    }
    text
}

/// Says how much was downloaded, and how much of it each peer sent.
pub fn describe(summary: &Summary) -> String {
    let all = size(summary.bytes());
    match &summary.shares[..] {
        [] => "Downloaded nothing, because this computer already has the repo.".to_owned(),
        [_] => format!("Downloaded {all} from 1 peer."),
        shares => {
            let mut text = format!("Downloaded {all} from {} peers:", shares.len());
            for share in shares {
                let (chunks, size) = (count(share.chunks), size(share.bytes));
                text.push_str(&format!("\n  {chunks} ({size}) from {}", share.peer));
            }
            text
        }
    }
}

fn count(chunks: usize) -> String {
    match chunks {
        1 => "1 chunk".to_owned(),
        _ => format!("{chunks} chunks"),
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

#[cfg(test)]
mod tests {
    use gittorrent_core::onion::OnionAddress;
    use gittorrent_net::swarm::Share;

    use super::*;

    fn progress(chunks: usize, total: Option<usize>, peers: usize) -> Progress {
        Progress {
            chunks,
            bytes: chunks as u64 * 250_000,
            total,
            peers,
        }
    }

    /// Everything that is printed while `with` uses the line.
    fn printed(with: impl FnOnce(&mut Line<&mut Vec<u8>>)) -> String {
        let mut output = Vec::new();
        with(&mut Line::new(&mut output));
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn progress_says_how_much_has_arrived_and_from_how_many_peers_at_once() {
        for (progress, expected) in [
            (progress(0, None, 0), "0 chunks, 0 bytes"),
            (progress(1, None, 1), "1 chunk, 250.0 kB, from 1 peer"),
            (progress(0, Some(3), 0), "0% (0/3 chunks), 0 bytes"),
            (
                progress(2, Some(3), 2),
                "66% (2/3 chunks), 500.0 kB, from 2 peers at once",
            ),
            (
                progress(3, Some(3), 2),
                "100% (3/3 chunks), 750.0 kB, done.",
            ),
        ] {
            let expected = format!("Downloading: {expected}");
            assert_eq!(describe_progress(&progress), expected);
        }
    }

    #[test]
    fn each_progress_replaces_the_one_before() {
        let output = printed(|line| {
            line.show(&progress(2, Some(4), 2));
            line.show(&progress(3, Some(4), 0));
            line.show(&progress(4, Some(4), 1));
            // This is over, so it can't cover what others print now.
            line.show(&progress(4, Some(4), 0));
            line.clear();
        });
        let texts: Vec<_> = output.split('\r').collect();
        let [before, first, second, last] = texts[..] else {
            panic!("{output:?}")
        };
        assert_eq!(before, "");
        assert_eq!(second.len(), first.len());
        assert_eq!(second.trim_end(), "Downloading: 75% (3/4 chunks), 750.0 kB");
        assert!(last.ends_with(", 1.0 MB, done.\n"), "{last:?}");
    }

    #[test]
    fn what_others_print_gets_its_own_line() {
        assert_eq!(printed(|_| {}), "");
        // Such as an error, after this ended early.
        let output = printed(|line| line.show(&progress(1, None, 0)));
        assert_eq!(output, "\rDownloading: 1 chunk, 250.0 kB\n");
        let cleared = printed(|line| {
            line.show(&progress(1, None, 0));
            line.clear();
            line.clear();
        });
        let spaces = " ".repeat(output.len() - 2);
        assert_eq!(cleared, format!("{}\r{spaces}\r", output.trim_end()));
    }

    #[test]
    fn a_summary_says_how_much_came_from_each_peer() {
        let share = |key, chunks, bytes| Share {
            peer: OnionAddress::from_public_key([key; 32]),
            chunks,
            bytes,
        };
        let nothing = describe(&Summary::default());
        assert!(nothing.contains("already has the repo"));
        for (bytes, expected) in [
            (1, "1 byte"),
            (999, "999 bytes"),
            (1_000, "1.0 kB"),
            (999_949, "999.9 kB"),
            (999_950, "1.0 MB"),
            (20_440_000, "20.4 MB"),
            (999_950_000, "1.0 GB"),
        ] {
            let shares = vec![share(1, 1, bytes)];
            let expected = format!("Downloaded {expected} from 1 peer.");
            assert_eq!(describe(&Summary { shares }), expected);
        }

        let shares = vec![share(1, 41, 10_600_000), share(2, 1, 9_000)];
        let [first, second] = [shares[0].peer, shares[1].peer];
        let expected = format!(
            "Downloaded 10.6 MB from 2 peers:\n  41 chunks (10.6 MB) from {first}\n  1 chunk (9.0 kB) from {second}"
        );
        assert_eq!(describe(&Summary { shares }), expected);
    }
}
