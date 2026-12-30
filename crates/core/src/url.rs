//! The URL of a repo: its ID, and the addresses of nodes to get it from.

use std::fmt;

use crate::onion::OnionAddress;
use crate::records::RepoId;

pub const URL_SCHEME: &str = "gittorrent://";

/// Written as `gittorrent://<repo-id>?peer=<onion>&peer=<onion>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoUrl {
    pub repo: RepoId,
    pub peers: Vec<OnionAddress>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UrlError {
    BadScheme,
    BadRepoId(String),
    BadPeer(String),
    BadOption(String),
}

impl RepoUrl {
    pub fn parse(url: &str) -> Result<Self, UrlError> {
        let rest = url.strip_prefix(URL_SCHEME).ok_or(UrlError::BadScheme)?;
        let (id, options) = match rest.split_once('?') {
            Some((id, options)) => (id, options.split('&').collect()),
            None => (rest, Vec::new()),
        };
        let repo = RepoId::parse(id).ok_or_else(|| UrlError::BadRepoId(id.to_owned()))?;
        let peers = options
            .into_iter()
            .map(|option| {
                let peer = option
                    .strip_prefix("peer=")
                    .ok_or_else(|| UrlError::BadOption(option.to_owned()))?;
                OnionAddress::parse(peer).ok_or_else(|| UrlError::BadPeer(peer.to_owned()))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { repo, peers })
    }
}

impl fmt::Display for RepoUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{URL_SCHEME}{}", self.repo)?;
        for (i, peer) in self.peers.iter().enumerate() {
            write!(f, "{}peer={peer}", if i == 0 { '?' } else { '&' })?;
        }
        Ok(())
    }
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "this isn't a complete GitTorrent URL: ")?;
        // {:?} escapes characters that could change the terminal display.
        match self {
            Self::BadScheme => write!(f, "it must start with {URL_SCHEME}"),
            Self::BadRepoId(id) => write!(
                f,
                "after {URL_SCHEME} comes a repo ID, which has 64 characters from 0 to 9 and a to f, not {id:?}"
            ),
            Self::BadPeer(peer) => write!(
                f,
                "after 'peer=' comes an onion address, which has 56 characters and then .onion, not {peer:?}. Check it for typos"
            ),
            Self::BadOption(option) => write!(
                f,
                "after the repo ID there can only be '?peer=' with an onion address, and '&peer=' for each further one, not {option:?}"
            ),
        }
    }
}

impl std::error::Error for UrlError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(byte: u8) -> OnionAddress {
        OnionAddress::from_public_key([byte; 32])
    }

    #[test]
    fn a_url_gives_back_the_repo_id_and_every_peer() {
        let id = "ab".repeat(32);
        let repo = RepoId::parse(&id).unwrap();
        let (a, b) = (peer(1), peer(2));
        for (peers, text) in [
            (vec![], format!("gittorrent://{id}")),
            (vec![a], format!("gittorrent://{id}?peer={a}")),
            (vec![a, b], format!("gittorrent://{id}?peer={a}&peer={b}")),
        ] {
            let url = RepoUrl { repo, peers };
            assert_eq!(url.to_string(), text);
            assert_eq!(RepoUrl::parse(&text), Ok(url));
        }
    }

    #[test]
    fn refuses_a_url_without_a_repo_id() {
        let id = "ab".repeat(32);
        for url in ["", &id, &format!("https://{id}"), "gittorrent:"] {
            assert_eq!(RepoUrl::parse(url), Err(UrlError::BadScheme), "{url}");
        }
        for bad in ["", &id[1..], &format!("{id}/"), &id.to_uppercase()] {
            assert_eq!(
                RepoUrl::parse(&format!("gittorrent://{bad}")),
                Err(UrlError::BadRepoId(bad.to_owned()))
            );
        }
    }

    #[test]
    fn refuses_a_peer_that_isnt_an_onion_address() {
        let url = format!("gittorrent://{}?peer={}", "ab".repeat(32), peer(1));
        for bad in ["", "192.0.2.1", "[2001:db8::1]:80", "example.com"] {
            assert_eq!(
                RepoUrl::parse(&format!("{url}&peer={bad}")),
                Err(UrlError::BadPeer(bad.to_owned()))
            );
        }
    }

    #[test]
    fn refuses_other_options() {
        let url = format!("gittorrent://{}", "ab".repeat(32));
        for bad in ["", "peer", "Peer=x", "key=value"] {
            assert_eq!(
                RepoUrl::parse(&format!("{url}?{bad}")),
                Err(UrlError::BadOption(bad.to_owned()))
            );
        }
    }

    #[test]
    fn refusal_reasons_dont_print_control_characters() {
        let bad = "\u{1b}[2J".to_owned();
        for error in [
            UrlError::BadRepoId(bad.clone()),
            UrlError::BadPeer(bad.clone()),
            UrlError::BadOption(bad.clone()),
        ] {
            assert!(!error.to_string().contains('\u{1b}'), "{error:?}");
        }
    }
}
