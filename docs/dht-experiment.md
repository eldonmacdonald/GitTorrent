# Results of the DHT experiment

Before the DHT of milestone 6 is built, this experiment (US-45) measured whether lookups over Tor are fast and reliable enough. To repeat it, run `scripts/dht-experiment.sh`, as described in [testing.md](testing.md#us-45-try-the-dht-early).

**The goal is met.** At least 90 of 100 lookups had to succeed within 1 minute. In three runs, 100, 100 and 98 did, although a third of the nodes were stopped halfway. The design in [PLAN.md](../PLAN.md) stays as it is, with [four additions](#what-the-design-takes-from-this).

## What was measured

- 30 DHT nodes ran on one computer. Each had its own Tor client and onion address, and used the public Tor network.
- They formed a small Kademlia network. Every node remembered at most 2 others at each distance, which was 3 to 11 of the 29 others. A real node would remember 20 at each distance. With so few nodes, it would then know all of them, and every lookup would take one step.
- Each node announced one made-up repo to the 4 nodes closest to it.
- Random nodes looked up random repos, 4 lookups at a time. A node was chosen only if it didn't already remember one that had the entry, as is usual in a large network. So each lookup took at least two steps.
- After 50 lookups, 10 random nodes were stopped. The other 50 lookups followed at once. Nothing was announced again, and nobody was told who had stopped.
- A lookup asked 3 nodes at once. If one took more than 8 seconds, it also asked another. It succeeded once it had the right address, and was given up after 3 minutes. The number of steps is how many nodes had to be asked one after another.
- Since the third run, a node to which nobody answers when it joins or announces its repo tries again, up to 3 times in all. Lookups are never tried again.
- Every request used a new Tor connection with its own circuits, as the anonymity rules in PLAN.md require.

## Results

On 31 December 2026, with Arti 0.49:

| | Before the stop | After the stop | All |
|---|---|---|---|
| Lookups | 50 | 50 | 100 |
| Succeeded | 50 | 50 | 100 |
| Succeeded within 1 minute | 50 | 50 | 100 |
| Typical (median) time | 10.9 s | 11.8 s | 11.4 s |
| 9 of 10 took at most | 22.1 s | 24.2 s | 23.5 s |
| Slowest time | 37.3 s | 33.4 s | 37.3 s |
| Took 2 steps | 42 | 47 | 89 |
| Took 3 steps | 7 | 3 | 10 |
| Took 4 steps | 1 | 0 | 1 |
| Typical answer of a node | 5.1 s | 5.6 s | 5.3 s |

A second run right afterwards gave nearly the same result, although this project's other Tor tests were running on the same computer. Again, all 100 lookups succeeded within 1 minute:

| | Before the stop | After the stop | All |
|---|---|---|---|
| Typical (median) time | 10.3 s | 13.2 s | 11.5 s |
| 9 of 10 took at most | 18.6 s | 25.1 s | 23.0 s |
| Slowest time | 28.8 s | 43.3 s | 43.3 s |
| Took 2 steps | 47 | 44 | 91 |
| Took 3 steps | 3 | 6 | 9 |

In a third run later that day, Tor was slower. More nodes didn't answer in time, mostly after the stop, and one lookup failed:

| | Before the stop | After the stop | All |
|---|---|---|---|
| Succeeded | 50 | 49 | 99 |
| Succeeded within 1 minute | 50 | 48 | 98 |
| Typical (median) time | 11.4 s | 21.9 s | 13.9 s |
| 9 of 10 took at most | 21.2 s | 36.8 s | 36.1 s |
| Slowest time | 54.8 s | 61.1 s | 61.1 s |
| Took 2 steps | 41 | 31 | 72 |
| Took 3 steps | 8 | 16 | 24 |
| Took 4 or 5 steps | 1 | 2 | 3 |

Two runs shortly before that one ended before any lookup, because a node couldn't join. The fourth rule below comes from them.

## What the design takes from this

The first versions of the experiment lost many lookups after the stop, even without Tor. The nodes that had the entries were still running, but lookups didn't reach them. These rules fixed that, and the DHT in milestone 6 needs them too:

1. **An answer names up to 20 nodes, not just the few closest ones.** The closest can all have stopped. When answers named 4, about 1 in 8 lookups failed after the stop. In the same test with 20, none of 300 did.
2. **A node doesn't remember the starting nodes just because it joined through them.** Otherwise every node remembers the same few. In 2 of 26 runs without Tor, most of the later lookups failed, probably because too many of those had stopped. This matters for US-36, where lookups must work with every starting node stopped.
3. **A lookup doesn't wait for a slow node.** It asks another one after 8 seconds, while the first can still answer. Most answers take about 5 seconds, but a connection to a node that has stopped can take much longer to fail. The experiment gives up on one after a minute.
4. **A node to which nobody answers when it joins tries again.** While Tor was slow, 16 of 345 requests got no answer within a minute, although every node was running. Those of one node often failed together, so asking three starting nodes at once wasn't enough. With a single attempt, two runs ended because of such a node.

Even so, a few lookups can fail if a third of the nodes stop at once. In 60 runs without Tor, about 98 of 100 lookups succeeded on average, and 76 in the worst run. Nodes that remember 20 others at each distance should do better, and `scripts/dht-tests.sh` (US-46) will check that with 100 nodes.

## What this doesn't show

- **Larger networks.** Lookups there take more steps. In the first two runs, lookups with 2 steps typically took 11 seconds, and those with 3 steps 15 seconds. If each further step adds about 5 seconds, one with 6 steps would take about 30. In the slower third run, it was 12 and 24 seconds, so 6 steps could take about a minute. These are estimates, not measurements.
- **The time until a clone starts.** After a lookup, the node still has to connect to the address that it found.
- **Bad nodes.** Nobody lied or flooded the network. US-46 covers that.
- **Different internet connections.** All nodes shared one, and the times depend on it and on how busy Tor is.
- **Repair.** Real nodes will check regularly whether the ones they remember still run. These didn't, which made the lookups after the stop harder.
