//! Which other nodes a node remembers, as in Kademlia: a few at each distance.

use std::fmt::Display;

use gittorrent_core::onion::OnionAddress;

/// How many nodes a node remembers at each distance. This is far fewer than the 20
/// in a real network. Otherwise, each of 30 nodes would know all the others, and
/// every lookup would take a single step.
const PER_DISTANCE: usize = 2;

/// Where a node or a repo is in the DHT. A repo's entry is kept by the nodes that are
/// closest to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key([u8; 32]);

impl Key {
    /// The place of an onion address or a repo ID.
    pub fn of(name: impl Display) -> Self {
        Self(blake3::hash(name.to_string().as_bytes()).into())
    }

    pub fn distance(&self, other: &Self) -> [u8; 32] {
        std::array::from_fn(|i| self.0[i] ^ other.0[i])
    }

    /// How many bits at the start are the same. Half of all nodes share none with this
    /// one, a quarter share one, and so on.
    fn shared_bits(&self, other: &Self) -> u32 {
        let distance = self.distance(other);
        let same = distance.iter().take_while(|&&byte| byte == 0).count();
        let next = distance.get(same).map_or(0, |byte| byte.leading_zeros());
        same as u32 * 8 + next
    }
}

pub struct Table {
    own: Key,
    known: Vec<OnionAddress>,
}

impl Table {
    pub fn new(own: OnionAddress) -> Self {
        Self {
            own: Key::of(own),
            known: Vec::new(),
        }
    }

    /// Remembers a node, unless there are already enough at the same distance.
    pub fn add(&mut self, node: OnionAddress) {
        let key = Key::of(node);
        if key == self.own || self.known.contains(&node) {
            return;
        }
        let bits = self.own.shared_bits(&key);
        let same = |known: &&OnionAddress| self.own.shared_bits(&Key::of(known)) == bits;
        if self.known.iter().filter(same).count() < PER_DISTANCE {
            self.known.push(node);
        }
    }

    pub fn remove(&mut self, node: OnionAddress) {
        self.known.retain(|&known| known != node);
    }

    /// The known nodes that are closest to `target`, closest first.
    pub fn closest(&self, target: &Key, count: usize) -> Vec<OnionAddress> {
        let mut nodes = self.known.clone();
        nodes.sort_by_key(|node| Key::of(node).distance(target));
        nodes.truncate(count);
        nodes
    }

    pub fn contains(&self, node: OnionAddress) -> bool {
        self.known.contains(&node)
    }

    pub fn count(&self) -> usize {
        self.known.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(number: u8) -> OnionAddress {
        OnionAddress::from_public_key([number; 32])
    }

    #[test]
    fn shared_bits_count_from_the_start() {
        let zero = Key([0; 32]);
        let key = |index: usize, byte| {
            let mut key = [0; 32];
            key[index] = byte;
            Key(key)
        };
        assert_eq!(zero.shared_bits(&key(0, 0x80)), 0);
        assert_eq!(zero.shared_bits(&key(0, 0x01)), 7);
        assert_eq!(zero.shared_bits(&key(2, 0x10)), 19);
        assert_eq!(zero.shared_bits(&zero), 256);
    }

    #[test]
    fn remembers_only_a_few_nodes_at_each_distance_and_never_itself() {
        let own = address(0);
        let mut table = Table::new(own);
        for number in 0..=255 {
            table.add(address(number));
            table.add(address(number));
        }
        let own = Key::of(own);
        let mut counts = std::collections::BTreeMap::new();
        for node in table.closest(&own, usize::MAX) {
            assert_ne!(Key::of(node), own);
            *counts.entry(own.shared_bits(&Key::of(node))).or_insert(0) += 1;
        }
        assert!(counts.len() > 4, "{counts:?}");
        assert!(counts.values().all(|&count| count <= PER_DISTANCE));
        assert_eq!(counts.values().sum::<usize>(), table.count());
    }

    #[test]
    fn the_closest_come_first_and_a_removed_node_leaves_room() {
        let mut table = Table::new(address(0));
        (1..=255).for_each(|number| table.add(address(number)));
        let target = Key::of("a repo");
        let all = table.closest(&target, usize::MAX);
        assert_eq!(all.len(), table.count());
        assert!(all.is_sorted_by_key(|node| Key::of(node).distance(&target)));
        assert_eq!(table.closest(&target, 3), all[..3]);

        table.remove(all[0]);
        assert!(!table.closest(&target, usize::MAX).contains(&all[0]));
        table.add(all[0]);
        assert_eq!(table.closest(&target, usize::MAX), all);
    }
}
