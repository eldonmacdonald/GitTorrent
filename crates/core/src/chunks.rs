//! Splits a pack, which is a file with git objects, into chunks that are small
//! enough to be checked one at a time as they arrive.

use std::fmt;
use std::io::{self, Read};

use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};

use crate::records::{decode, encode};

/// The size of every chunk but the last one of a pack.
pub const CHUNK_SIZE: usize = 256 * 1024;

/// The BLAKE3 hash of a pack's manifest. A repo's state lists its packs by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PackId([u8; 32]);

/// Writes the ID as 64 hexadecimal characters.
impl fmt::Display for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
    }
}

/// The BLAKE3 hash of each of a pack's chunks, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest(Vec<[u8; 32]>);

impl Manifest {
    /// Reads a whole pack and lists its chunks.
    pub fn of(mut pack: impl Read) -> io::Result<Self> {
        let mut chunks = Vec::new();
        loop {
            let chunk = read_chunk(&mut pack)?;
            if chunk.is_empty() {
                return Ok(Self(chunks));
            }
            chunks.push(blake3::hash(&chunk).into());
        }
    }

    pub fn id(&self) -> PackId {
        PackId(blake3::hash(&self.encode()).into())
    }

    pub fn encode(&self) -> Vec<u8> {
        encode(self)
    }

    /// Returns `None` unless `bytes` are the manifest of the pack `id`.
    pub fn decode(bytes: &[u8], id: PackId) -> Option<Self> {
        decode(bytes).filter(|manifest: &Self| manifest.id() == id)
    }

    /// How many chunks the pack has.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Checks that `chunk` is the one at `index`, counted from 0.
    pub fn matches(&self, index: usize, chunk: &[u8]) -> bool {
        let expected = self.0.get(index);
        expected.is_some_and(|&expected| blake3::hash(chunk) == expected)
    }
}

/// Reads the next chunk, which is empty at the end of the pack.
pub(crate) fn read_chunk(pack: impl Read) -> io::Result<Vec<u8>> {
    let mut chunk = Vec::new();
    pack.take(CHUNK_SIZE as u64).read_to_end(&mut chunk)?;
    Ok(chunk)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pack with two full chunks and a short one, which all differ.
    fn pack() -> Vec<u8> {
        let numbers = (0u32..).flat_map(u32::to_le_bytes);
        numbers.take(2 * CHUNK_SIZE + 10).collect()
    }

    /// Returns at most 1000 bytes at a time, as a pipe could.
    struct Slow<'a>(&'a [u8]);

    impl Read for Slow<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let length = buffer.len().min(1000);
            self.0.read(&mut buffer[..length])
        }
    }

    #[test]
    fn a_manifest_has_the_hash_of_every_chunk() {
        let pack = pack();
        let manifest = Manifest::of(&pack[..]).unwrap();
        assert_eq!(manifest.len(), 3);
        for (index, chunk) in pack.chunks(CHUNK_SIZE).enumerate() {
            assert!(manifest.matches(index, chunk), "{index}");
        }
        assert_eq!(Manifest::of(Slow(&pack)).unwrap(), manifest);

        let full = Manifest::of(&pack[..CHUNK_SIZE]).unwrap();
        assert_eq!(full.len(), 1);
        assert!(Manifest::of(&[][..]).unwrap().is_empty());
    }

    #[test]
    fn only_the_right_chunk_matches() {
        let pack = pack();
        let manifest = Manifest::of(&pack[..]).unwrap();
        let first = &pack[..CHUNK_SIZE];
        let mut changed = first.to_owned();
        changed[1000] ^= 1;
        assert!(!manifest.matches(0, &changed));
        assert!(!manifest.matches(0, &first[1..]));
        assert!(!manifest.matches(0, &[]));
        assert!(!manifest.matches(1, first));
        assert!(!manifest.matches(3, first));
    }

    #[test]
    fn a_manifest_must_match_the_pack_id() {
        let manifest = Manifest::of(&pack()[..]).unwrap();
        let bytes = manifest.encode();
        assert_eq!(Manifest::decode(&bytes, manifest.id()), Some(manifest));

        let id = Manifest::of(&pack()[..]).unwrap().id();
        for i in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[i] ^= 1;
            assert_eq!(Manifest::decode(&changed, id), None, "byte {i}");
        }
        assert_eq!(Manifest::decode(&bytes[..bytes.len() - 1], id), None);
        assert_eq!(Manifest::decode(&[&bytes[..], &[0]].concat(), id), None);
        assert_eq!(id.to_string().len(), 64);
    }
}
