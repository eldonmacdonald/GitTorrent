//! The addresses at which nodes reach each other through Tor.

use std::fmt;

use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_256};

const SUFFIX: &str = ".onion";
const VERSION: u8 = 3;

/// A version 3 onion address, which is the only kind of address that nodes use.
/// An IP address or hostname can't become one, so none is ever stored, sent or
/// connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OnionAddress([u8; 32]);

impl OnionAddress {
    pub fn from_public_key(key: [u8; 32]) -> Self {
        Self(key)
    }

    /// Accepts only what `to_string` gives, which includes a checksum.
    pub fn parse(text: &str) -> Option<Self> {
        let encoded = text.strip_suffix(SUFFIX)?.to_ascii_uppercase();
        let bytes = BASE32_NOPAD.decode(encoded.as_bytes()).ok()?;
        let address = Self(*bytes.first_chunk()?);
        (address.to_string() == text).then_some(address)
    }
}

/// Writes the address in full, as the Tor specification defines it.
impl fmt::Display for OnionAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let checksum = Sha3_256::new()
            .chain_update(b".onion checksum")
            .chain_update(self.0)
            .chain_update([VERSION])
            .finalize();
        let bytes = [&self.0[..], &checksum[..2], &[VERSION]].concat();
        let encoded = BASE32_NOPAD.encode(&bytes).to_ascii_lowercase();
        write!(f, "{encoded}{SUFFIX}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Tor Project's website.
    const TOR_PROJECT: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";

    #[test]
    fn a_real_address_gives_back_the_same_text() {
        let address = OnionAddress::parse(TOR_PROJECT).unwrap();
        assert_eq!(address.to_string(), TOR_PROJECT);
        assert_eq!(OnionAddress::from_public_key(address.0), address);
    }

    #[test]
    fn refuses_an_address_with_a_typo() {
        let name = TOR_PROJECT.strip_suffix(SUFFIX).unwrap();
        for i in 0..name.len() {
            let other = if &name[i..=i] == "a" { "b" } else { "a" };
            let typo = format!("{}{other}{}{SUFFIX}", &name[..i], &name[i + 1..]);
            assert_eq!(OnionAddress::parse(&typo), None, "{typo}");
        }
    }

    #[test]
    fn refuses_everything_else() {
        let name = TOR_PROJECT.strip_suffix(SUFFIX).unwrap();
        for text in [
            "",
            ".onion",
            name,
            &TOR_PROJECT.to_uppercase(),
            &format!("www.{TOR_PROJECT}"),
            &format!("{TOR_PROJECT}:80"),
            &format!("{name}aaaaaaaa{SUFFIX}"),
            // An address of the old version 2.
            "expyuzz4wqqyqhjn.onion",
            "192.0.2.1",
            "192.0.2.1.onion",
            "[2001:db8::1]",
            "localhost",
            "example.com",
        ] {
            assert_eq!(OnionAddress::parse(text), None, "{text}");
        }
    }
}
