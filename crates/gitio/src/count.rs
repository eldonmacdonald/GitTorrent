//! Counts and lists the commits in packs, without a git repo to add them to. New packs build
//! on older ones, so git itself could read them only together with all of those.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};

use data_encoding::HEXLOWER;
use flate2::bufread::ZlibDecoder;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::pack;

/// Commits and tags are far smaller. This keeps a bad pack from filling up the
/// memory.
const MAX_SIZE: u64 = 10_000_000;

/// Counts the commits in these packs that are in the history of the objects `new`,
/// but not in that of the objects `old`. The packs must contain what was added
/// since `old`. If whoever made them didn't have all of `old`, they can contain
/// some of that history again, which is then counted too.
pub fn count_commits(
    packs: impl IntoIterator<Item = io::Result<File>>,
    new: &[&str],
    old: &[&str],
) -> io::Result<usize> {
    let is_sha256 = new.iter().any(|hash| hash.len() == 64);
    let objects = Objects::read(packs, is_sha256)?;

    let mut commits = 0;
    let mut seen: HashSet<_> = old.iter().map(|&hash| hash.to_owned()).collect();
    let mut next: Vec<_> = new.iter().map(|&hash| hash.to_owned()).collect();
    while let Some(hash) = next.pop() {
        let Some(object) = objects.known.get(&hash) else {
            // It isn't new, or not a commit or tag.
            continue;
        };
        if seen.insert(hash) {
            commits += usize::from(object.kind == Kind::Commit);
            next.extend(object.links());
        }
    }
    Ok(commits)
}

/// Returns the hashes of all commits and tags in these packs. A pack can build on those
/// before it.
pub fn list_commits_and_tags(
    packs: impl IntoIterator<Item = io::Result<File>>,
    is_sha256: bool,
) -> io::Result<HashSet<String>> {
    Ok(Objects::read(packs, is_sha256)?.known.into_keys().collect())
}

/// Returns the commits and tags in this pack, in any order. One that is stored as the
/// difference to something outside of the pack is left out, because nothing tells that it is
/// a commit. Git doesn't make such packs.
pub fn read_commits_and_tags(pack: File, is_sha256: bool) -> io::Result<Vec<pack::Object>> {
    let known = Objects::read([Ok(pack)], is_sha256)?.known;
    let objects = known.into_iter().map(|(hash, object)| pack::Object {
        hash,
        is_tag: object.kind == Kind::Tag,
        content: object.content,
    });
    Ok(objects.collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Commit,
    Tag,
}

struct Object {
    kind: Kind,
    content: Vec<u8>,
}

impl Object {
    /// The parents of a commit, or what a tag is for.
    fn links(&self) -> impl Iterator<Item = String> {
        let start: &[u8] = match self.kind {
            Kind::Commit => b"parent ",
            Kind::Tag => b"object ",
        };
        // An empty line ends the headers.
        let lines = self.content.split(|&byte| byte == b'\n');
        let headers = lines.take_while(|line| !line.is_empty());
        headers.filter_map(move |line| {
            let hash = line.strip_prefix(start)?;
            Some(String::from_utf8_lossy(hash).into_owned())
        })
    }
}

/// The commits and tags in some packs, by their hash.
struct Objects {
    is_sha256: bool,
    known: HashMap<String, Object>,
}

/// What an object in a pack is stored as.
enum Stored {
    Whole(Kind),
    /// The difference to the object with this hash.
    Difference(String),
    /// Nothing that matters here.
    Other,
}

impl Objects {
    fn read(
        packs: impl IntoIterator<Item = io::Result<File>>,
        is_sha256: bool,
    ) -> io::Result<Self> {
        let mut objects = Self {
            is_sha256,
            known: HashMap::new(),
        };
        for pack in packs {
            objects.read_pack(BufReader::new(pack?))?;
        }
        Ok(objects)
    }

    /// Reads a pack, whose format `git help format-pack` describes.
    fn read_pack(&mut self, pack: impl BufRead) -> io::Result<()> {
        let mut pack = Counted { pack, position: 0 };
        let header: [u8; 12] = read_array(&mut pack)?;
        let (start, count) = header.split_at(8);
        if start != b"PACK\0\0\0\x02" {
            return Err(damaged());
        }
        let count = u32::from_be_bytes(count.try_into().expect("four bytes are left"));
        // Where each commit and tag starts.
        let mut positions = HashMap::new();
        for _ in 0..count {
            let start = pack.position;
            let (stored, size) = self.read_header(&mut pack, start, &positions)?;
            let mut content = ZlibDecoder::new(&mut pack);
            let matters = !matches!(stored, Stored::Other) && size <= MAX_SIZE;
            if !matters {
                io::copy(&mut content, &mut io::sink())?;
                continue;
            }
            let mut bytes = Vec::new();
            (&mut content).take(size).read_to_end(&mut bytes)?;
            // Reads the checksum after it too.
            if io::copy(&mut content, &mut io::sink())? > 0 || bytes.len() as u64 != size {
                return Err(damaged());
            }
            let object = match stored {
                Stored::Whole(kind) => Object {
                    kind,
                    content: bytes,
                },
                Stored::Difference(base) => {
                    // `read_header` found it.
                    let base = &self.known[&base];
                    Object {
                        kind: base.kind,
                        content: apply(&bytes, &base.content).ok_or_else(damaged)?,
                    }
                }
                Stored::Other => unreachable!("it doesn't matter"),
            };
            let hash = hash_object(object.kind == Kind::Tag, &object.content, self.is_sha256);
            positions.insert(start, hash.clone());
            self.known.insert(hash, object);
        }
        Ok(())
    }

    /// Reads what comes before the content of the object at `start`, and the size of
    /// that content.
    fn read_header(
        &self,
        pack: &mut impl Read,
        start: u64,
        positions: &HashMap<u64, String>,
    ) -> io::Result<(Stored, u64)> {
        let first = read_byte(pack)?;
        let mut size = u64::from(first & 0x0f);
        if first & 0x80 != 0 {
            let rest = read_size(pack)?;
            size |= rest.checked_mul(16).ok_or_else(damaged)?;
        }
        let base = match (first >> 4) & 7 {
            1 => return Ok((Stored::Whole(Kind::Commit), size)),
            4 => return Ok((Stored::Whole(Kind::Tag), size)),
            2 | 3 => return Ok((Stored::Other, size)),
            // How far back in the pack the base is.
            6 => {
                let mut byte = read_byte(pack)?;
                let mut distance = u64::from(byte & 0x7f);
                while byte & 0x80 != 0 {
                    byte = read_byte(pack)?;
                    let shifted = (distance + 1).checked_mul(128).ok_or_else(damaged)?;
                    distance = shifted | u64::from(byte & 0x7f);
                }
                let base = start.checked_sub(distance).ok_or_else(damaged)?;
                positions.get(&base).cloned()
            }
            7 => {
                let hash = if self.is_sha256 {
                    HEXLOWER.encode(&read_array::<32>(pack)?)
                } else {
                    HEXLOWER.encode(&read_array::<20>(pack)?)
                };
                self.known.contains_key(&hash).then_some(hash)
            }
            _ => return Err(damaged()),
        };
        // Git writes the base first, so an unknown one is a file or folder.
        Ok((base.map_or(Stored::Other, Stored::Difference), size))
    }
}

/// The hash that git gives a commit or tag with this content.
pub(crate) fn hash_object(is_tag: bool, content: &[u8], is_sha256: bool) -> String {
    let kind = if is_tag { "tag" } else { "commit" };
    let header = format!("{kind} {}\0", content.len());
    let parts = [header.as_bytes(), content];
    if is_sha256 {
        HEXLOWER.encode(&Sha256::digest(parts.concat()))
    } else {
        HEXLOWER.encode(&Sha1::digest(parts.concat()))
    }
}

/// Creates an object from its difference to another one.
fn apply(mut difference: &[u8], base: &[u8]) -> Option<Vec<u8>> {
    let from = &mut difference;
    if read_size(from).ok()? != base.len() as u64 {
        return None;
    }
    let size = read_size(from).ok().filter(|&size| size <= MAX_SIZE)?;
    let size = usize::try_from(size).ok()?;
    let mut object = Vec::new();
    while !from.is_empty() {
        let instruction = read_byte(from).ok()?;
        if instruction & 0x80 == 0 {
            // These bytes are new.
            let (new, rest) = from.split_at_checked(instruction.into())?;
            if new.is_empty() {
                return None;
            }
            object.extend(new);
            *from = rest;
        } else {
            // These are copied. Of the four bytes of the position and the three of
            // the length, only those that aren't zero are there.
            let mut numbers = [0; 8];
            for (index, byte) in numbers.iter_mut().take(7).enumerate() {
                if instruction & (1 << index) != 0 {
                    *byte = read_byte(from).ok()?;
                }
            }
            let [a, b, c, d, length @ ..] = numbers;
            let position = u32::from_le_bytes([a, b, c, d]) as usize;
            let length = match u32::from_le_bytes(length) {
                0 => 0x10000,
                length => length as usize,
            };
            object.extend(base.get(position..position.checked_add(length)?)?);
        }
        if object.len() > size {
            return None;
        }
    }
    (object.len() == size).then_some(object)
}

/// Knows how much of a pack was read.
struct Counted<R> {
    pack: R,
    position: u64,
}

impl<R: BufRead> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.pack.read(buffer)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl<R: BufRead> BufRead for Counted<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.pack.fill_buf()
    }

    fn consume(&mut self, count: usize) {
        self.pack.consume(count);
        self.position += count as u64;
    }
}

fn read_array<const N: usize>(from: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    from.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_byte(from: &mut impl Read) -> io::Result<u8> {
    read_array(from).map(|[byte]| byte)
}

/// Reads a number with seven bits in each byte, the lowest ones first.
fn read_size(from: &mut impl Read) -> io::Result<u64> {
    let mut size = 0;
    for shift in (0..63).step_by(7) {
        let byte = read_byte(from)?;
        size |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(size);
        }
    }
    Err(damaged())
}

fn damaged() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "a pack is damaged")
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};

    use tempfile::TempDir;

    use super::*;
    use crate::repo::Repo;
    use crate::repo::tests::{commit, empty_repo, git};

    /// The pack that a push would publish.
    fn new_pack(dir: &Path, wanted: &[&str], published: &[&str]) -> File {
        let mut pack = tempfile::tempfile().unwrap();
        let repo = Repo::open(dir).unwrap();
        repo.write_new_pack(wanted, published, &pack).unwrap();
        pack.rewind().unwrap();
        pack
    }

    fn head(dir: &Path) -> String {
        git(dir, &["rev-parse", "HEAD"])
    }

    /// Makes commits that are so similar that git stores only their differences.
    fn commit_many(dir: &Path, count: usize) {
        for number in 0..count {
            let message = format!("{}\n\n{number}", "The same long message. ".repeat(20));
            git(dir, &["commit", "--allow-empty", "--message", &message]);
        }
    }

    /// How many commits in a pack are stored as a difference.
    fn differences(dir: &Path, pack: &mut File) -> usize {
        let path = dir.join("test.pack");
        let mut bytes = Vec::new();
        pack.read_to_end(&mut bytes).unwrap();
        pack.rewind().unwrap();
        std::fs::write(&path, bytes).unwrap();
        git(dir, &["index-pack", "test.pack"]);
        let listed = git(dir, &["verify-pack", "-v", "test.pack"]);
        // Those lines have two more columns.
        let columns =
            |line: &&str| line.contains(" commit ") && line.split_whitespace().count() == 7;
        listed.lines().filter(columns).count()
    }

    #[test]
    fn reads_the_commits_and_tags_in_a_pack() {
        let dir = empty_repo();
        let dir = dir.path();
        commit(dir, "one");
        let first = head(dir);
        commit_many(dir, 30);
        let args = ["tag", "--annotate", "v1", "--message=v1"];
        git(dir, &args);
        let tag = git(dir, &["rev-parse", "v1"]);
        let mut pack = new_pack(dir, &[&tag], &[&first]);
        assert!(differences(dir, &mut pack) > 0);

        let objects = read_commits_and_tags(pack, false).unwrap();
        assert_eq!(objects.len(), 31);
        for object in &objects {
            assert_eq!(object.is_tag, object.hash == tag);
            let kind = if object.is_tag { "tag" } else { "commit" };
            let expected = git(dir, &["cat-file", kind, &object.hash]);
            assert_eq!(String::from_utf8_lossy(&object.content).trim(), expected);
        }

        let mut noise = tempfile::tempfile().unwrap();
        noise.write_all(b"not a pack").unwrap();
        noise.rewind().unwrap();
        assert!(read_commits_and_tags(noise, false).is_err());
    }

    #[test]
    fn counts_only_the_commits_since_the_old_ones() {
        let dir = empty_repo();
        let dir = dir.path();
        commit(dir, "one");
        let first = head(dir);
        let mut packs = vec![new_pack(dir, &[&first], &[])];
        commit_many(dir, 30);
        let second = head(dir);
        packs.push(new_pack(dir, &[&second], &[&first]));
        assert!(differences(dir, &mut packs[1]) > 0);

        // A merge has two parents, one of which is old.
        git(dir, &["switch", "--create", "side", &first]);
        commit(dir, "side");
        git(dir, &["merge", "--no-edit", &second]);
        let third = head(dir);
        packs.push(new_pack(dir, &[&third], &[&second]));

        let count = |range: std::ops::Range<usize>, new: &[&str], old: &[&str]| {
            let packs = packs[range].iter().map(|pack| {
                let mut pack = pack.try_clone()?;
                pack.rewind()?;
                Ok(pack)
            });
            count_commits(packs, new, old).unwrap()
        };
        assert_eq!(count(0..1, &[&first], &[]), 1);
        assert_eq!(count(1..2, &[&second], &[&first]), 30);
        assert_eq!(count(2..3, &[&third], &[&second]), 2);
        assert_eq!(count(1..3, &[&third], &[&first]), 32);
        assert_eq!(count(0..3, &[&third], &[]), 33);
        // Two branches can share commits, or be at an old one.
        assert_eq!(count(1..3, &[&third, &second, &first], &[&first]), 32);
        assert_eq!(count(0..0, &[&first], &[&second]), 0);
        // What was dropped again doesn't count.
        assert_eq!(count(1..3, &[&second], &[&first]), 30);
    }

    #[test]
    fn lists_everything_that_was_ever_in_the_packs() {
        for format in ["sha1", "sha256"] {
            let dir = TempDir::new().unwrap();
            let dir = dir.path();
            git(dir, &["init", "--object-format", format]);
            commit(dir, "one");
            let first = head(dir);
            let mut packs = vec![new_pack(dir, &[&first], &[])];
            commit_many(dir, 30);
            git(dir, &["tag", "--annotate", "v1", "--message=v1"]);
            let tag = git(dir, &["rev-parse", "v1"]);
            packs.push(new_pack(dir, &[&tag], &[&first]));
            assert!(differences(dir, &mut packs[1]) > 0);
            // Nobody has this one.
            commit(dir, "new");

            let listed = list_commits_and_tags(packs.into_iter().map(Ok), format == "sha256");
            let expected = git(dir, &["rev-list", "v1"]);
            let mut expected: HashSet<_> = expected.lines().map(str::to_owned).collect();
            expected.insert(tag);
            assert_eq!(listed.unwrap(), expected);
        }
        assert!(list_commits_and_tags([Err(damaged())], false).is_err());
    }

    #[test]
    fn finds_commits_that_only_a_tag_has() {
        let dir = empty_repo();
        let dir = dir.path();
        commit(dir, "one");
        let main = head(dir);
        git(dir, &["switch", "--detach"]);
        commit(dir, "two");
        git(dir, &["tag", "--annotate", "inner", "--message=inner"]);
        git(
            dir,
            &["tag", "--annotate", "outer", "--message=outer", "inner"],
        );
        let tag = git(dir, &["rev-parse", "outer"]);
        let pack = new_pack(dir, &[&main, &tag], &[&main]);
        let count = count_commits([Ok(pack)], &[&main, &tag], &[&main]).unwrap();
        assert_eq!(count, 1);
    }

    /// Git can also name the base by how far back in the pack it is.
    #[test]
    fn reads_every_way_in_which_git_stores_differences() {
        for format in ["sha1", "sha256"] {
            let temp = TempDir::new().unwrap();
            let dir = temp.path();
            git(dir, &["init", "--object-format", format]);
            commit(dir, "one");
            commit_many(dir, 30);
            let head = head(dir);
            for by_distance in [false, true] {
                let mut pack = tempfile::tempfile().unwrap();
                let mut command = Command::new("git");
                command.args(["pack-objects", "--revs", "--stdout", "--quiet"]);
                if by_distance {
                    command.arg("--delta-base-offset");
                }
                let mut child = command
                    .current_dir(dir)
                    .stdin(Stdio::piped())
                    .stdout(pack.try_clone().unwrap())
                    .spawn()
                    .unwrap();
                writeln!(child.stdin.take().unwrap(), "{head}").unwrap();
                assert!(child.wait().unwrap().success());
                pack.rewind().unwrap();
                assert!(differences(dir, &mut pack) > 0);
                let count = count_commits([Ok(pack)], &[&head], &[]).unwrap();
                assert_eq!(count, 31, "{format} {by_distance}");
            }
        }
    }

    #[test]
    fn a_damaged_pack_is_an_error() {
        let dir = empty_repo();
        commit(dir.path(), "one");
        let head = head(dir.path());
        let mut good = Vec::new();
        let mut pack = new_pack(dir.path(), &[&head], &[]);
        pack.read_to_end(&mut good).unwrap();
        let count = |bytes: &[u8]| {
            let mut pack = tempfile::tempfile().unwrap();
            pack.write_all(bytes).unwrap();
            pack.rewind().unwrap();
            count_commits([Ok(pack)], &[&head], &[])
        };
        assert_eq!(count(&good).unwrap(), 1);
        for length in [0, 5, 12, 13, good.len() / 2] {
            assert!(count(&good[..length]).is_err(), "{length}");
        }
        for position in [0, 7, 11, 12, 20] {
            let mut bad = good.clone();
            bad[position] ^= 0x7f;
            assert!(count(&bad).is_err(), "{position}");
        }
        assert!(count_commits([Err(damaged())], &[&head], &[]).is_err());
    }

    #[test]
    fn a_difference_that_doesnt_fit_is_refused() {
        let base = b"0123456789";
        // The sizes, then: copy 3 bytes from position 2, and add "ab".
        let good = [10, 5, 0x91, 2, 3, 2, b'a', b'b'];
        assert_eq!(apply(&good, base).unwrap(), b"234ab");
        for (position, wrong) in [(0, 9), (1, 4), (1, 6), (3, 8), (4, 9), (5, 3), (5, 0)] {
            let mut bad = good;
            bad[position] = wrong;
            assert_eq!(apply(&bad, base), None, "{position} {wrong}");
        }
        for length in 0..good.len() {
            assert_eq!(apply(&good[..length], base), None, "{length}");
        }
    }
}
