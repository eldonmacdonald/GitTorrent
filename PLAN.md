# GitTorrent: anonymous, hostless git

## Context

Git hosting normally depends on one server and exposes contributors through IP addresses, accounts, names, emails and timestamps. The goal is git repos that live on no single host, with contributors who can't be tied to real people. There is no code yet, so this is a from-scratch build.

**Decisions made by the user:** extend real git; one protected identity per contributor, the same in every project (no personas); maintainer keys control official branches; Tor built in through Arti; a git hook resets the time of each new commit; a test peer lets the protections against bad peers be checked by hand.

**Default I chose:** Rust, because Arti is a Rust library and cargo 1.97 is already installed (Arti needs 1.92 or newer).

### What anonymity means here

| Protected by the software | Not fully preventable (documented and warned about) |
|---|---|
| IP address, from peers and observers of the swarm | Coding and writing style |
| Name, email, timezone, exact commit time, GPG/SSH signatures | Identifying text inside files (we scan and warn) |
| Which repos someone only downloads or seeds (not linked to their identity) | Clues adding up across everything done under one identity. Contributions are publicly linked to each other by design |
| | An observer who can watch both ends of Tor, or match online times across repos |
| | A compromised or seized computer |
| | What a URL gives away: its first address usually belongs to whoever shared it (for a new repo, the founder), and anyone can see when that node is online |

Arti is also younger than C Tor. The README must say so and must not promise absolute anonymity.

### Why not actual BitTorrent

Its DHT uses UDP, which Tor doesn't carry, and it publishes peer IPs. We keep its useful idea (hashed chunks fetched from many peers, with every cloner seeding) and use our own small protocol over onion services.

## Design

**User experience**
```
gittorrent identity create|show|export|import   # one-time setup, then used everywhere
gittorrent identity unlock           # enter the passphrase beforehand, such as for an editor
gittorrent init [--all]              # share the current branch (or everything), print the repo's URL
git clone 'gittorrent://<repo-id>?peer=<onion>' <folder>
git push origin main                 # maintainer: signs and publishes a new state
git push origin HEAD:refs/patches/new   # anyone: submits a patch under their GitTorrent identity
gittorrent patch list | fetch <id>   # maintainer reviews, then merges with normal git
git push origin HEAD:refs/patches/<id>  # contributor: revise a submitted patch
gittorrent patch send|status|withdraw <id>  # contributor: send now, check or withdraw a patch
gittorrent patch policy open|approved   # maintainer: who may submit patches
gittorrent patch allow|block <identity> # maintainer: approve or block a contributor
gittorrent scrub                     # rewrite unpublished commits to remove identity
gittorrent whois <identity>          # merged patches known to this node
gittorrent maintainer add|remove <identity> # founder: who may publish
gittorrent status [--verbose]        # Tor, repos, peers, syncing and recent problems
gittorrent config [<setting> <value>]   # list or change this node's settings
gittorrent unseed <repo-id>          # stop seeding a repo and delete its stored data
gittorrent daemon stop               # stop until a command next needs it
gittorrent daemon autostart on|off   # start at login (off by default)
```

**Processes.** One `gittorrent` binary with a background daemon that owns Tor, storage and seeding. `git-remote-gittorrent` is a thin helper that git starts automatically; it talks to the daemon over a user-only Unix socket and starts it if needed. The daemon keeps running after git exits so it can seed and sync; starting it at login is opt-in. It connects to Tor only once there is a repo to serve or to get. `gittorrent status` reports on the daemon without starting it. It reads the repos from disk. Peers, circuits and problems are kept only in the daemon's memory, because on disk they would record when the user did what. Data is kept in `~/.local/share/gittorrent`, or in the folder set with `GITTORRENT_HOME`.

**Contributor identity**
- One randomly generated Ed25519 key per person, used in every repo for patches, maintainer signatures and founding repos. The user picks a nickname; it isn't unique, so it is always shown with a key fingerprint. Creation warns against reusing a nickname from elsewhere. Nicknames have 1 to 32 characters: letters from `a` to `z` in either case, numbers, spaces, `-`, `_` and `.`, starting and ending with a letter or number. Git silently drops some other characters, and some letters look alike or reorder text on screen.
- The fingerprint is the whole public key in base32 (52 characters), so commands that take an `<identity>` work even for someone this node has never seen.
- Commits use `nickname <fingerprint@gittorrent.invalid>`. Git author fields can be faked, so reputation counts only signed patch records whose commits were merged into a repo's official history. Peers keep the records of merged patches for this reason. Anyone can merge patches into their own repo, so `whois` groups them by repo and says so.
- The key now carries a person's whole reputation, so it is encrypted with a passphrase, unlocked in the daemon for 15 minutes at a time by default, and creation prompts for a backup. There is no recovery without one. A backup is a copy of the encrypted identity file, so it needs the same passphrase and also shows the nickname and fingerprint. Exporting never replaces a file, and importing never replaces an identity. The daemon signs, so the key never leaves it, and it forgets the key when the time is over. Everything but signing works without the key, because the nickname and fingerprint aren't encrypted. The passphrase is asked for in the terminal. If git has no terminal, as in some editors, the push fails and points to `gittorrent identity unlock`.

**Repo identity and official state**
- Repo ID = BLAKE3 hash of a genesis record containing the founder's Ed25519 public key and a random value, so that each of a founder's repos has its own ID. It is written as 64 hexadecimal characters.
- *Membership records*, signed only by the founder, list the maintainers, who always include the founder. Each has an increasing epoch number, and each change also signs a new state under the new epoch.
- *State records*, signed by a maintainer: repo ID, epoch, sequence number (which starts at 1), previous-state hash, branch/tag → commit map, default branch (the one checked out at `init`), list of packs, patch policy, approved contributors and blocklist. Without the default branch, git can check out the wrong one, so it can't be deleted. Git doesn't refuse a push from a clone that is missing official commits, but leaves that to `git-remote-gittorrent`.
- A maintainer can push from a computer that doesn't have the repo yet, such as after importing their identity there. The first push downloads the packs that this computer doesn't have yet, all of them unless the repo was cloned there, then publishes the new state from that computer, at an address of its own. Two computers that publish the same repo don't ask each other for newer states. The new one gives each push to the old one if that is online, but the old one misses what is pushed while it is off. So the push says to use only the new one.
- Selection rule: highest epoch, then highest sequence, then lowest hash. A removed maintainer therefore can't outrun their removal. The loser of a simultaneous push is told to fetch and push again, by `gittorrent status` and the next git command if the push had already finished.
- Clients remember the newest state seen, reject rollbacks, and ask several peers so that one stale peer can't hide updates. Once one peer has answered, the others get 20 more seconds.

**Data transfer**
- Each push creates one incremental git pack, or none if it has no new objects. It can store a file as the difference to a version in an earlier pack. Packs are stored unchanged, split into 256 KiB chunks and listed in a BLAKE3 manifest. All peers hold identical bytes, so chunks can be fetched from many peers in parallel.
- Trust chain: repo ID → genesis record → founder-signed membership → maintainer-signed state → manifest hash → chunk hashes. For patches, the submitter's signature covers the manifest hash, which proves origin but not safety.
- Every chunk is checked against its manifest entry on arrival, before git sees it. On a mismatch, discard the chunk, drop that peer, and refetch from another. Manifest and chunk sizes are capped before download.
- Finished packs are imported with `git index-pack --stdin --strict --fix-thin`. This fails if part of the history is missing, as in a shallow or partial clone, or if it breaks git's rules, as some old repos do. `init` and push run the same check first, so they refuse to publish what nobody could clone.
- **Downloading:** a peer sends chunks one after another over a single connection, because a separate request for each would take a round trip through Tor every time. The daemon passes checked chunks straight on to the command, which feeds them to git. If a connection fails or brings nothing complete for a minute, another one continues from the first missing chunk. A download is given up after 2.5 minutes without progress.
- **Seeding:** while `git-remote-gittorrent` feeds a clone to git, it also keeps the packs unchanged. Once git has everything, it stores them in the data folder, and the daemon serves them at a random address for that repo, now and after every restart. If that fails, the clone still works, with a warning. A fetch does the same for new packs, and for the whole repo if the node doesn't have it. Packs of at least 1 MB take up space only once: after a clone or fetch, git's file is replaced with a hard link to the one in the data folder. Several clones on one node share it too, and deleting a clone or the stored repo leaves the other intact. A `.keep` file stops git from writing such a pack again when it cleans up. Git and the node each have a copy of everything else: smaller packs, those that git had to complete with older objects, and repos on another drive. `init` and `git push` build a new pack, so whoever publishes has the same objects in other files. They add a hard link to the new pack to the git repo, and the next `git gc` deletes git's own copies. Damage to a shared file affects both sides, but the hashes of its chunks keep it from spreading to other nodes. For each stored repo, the node remembers which peers it came from. There are none if this node publishes the repo; then it doesn't ask anyone else for newer states. Otherwise it does, and ignores states older than its own. It also remembers which others share the repo and whether they ever answered it, without any times.
- **Pushing to others:** a push is published once the node has it. Then the node offers the new state's number to up to 16 peers that it knows. A peer that has an older state accepts, and downloads what it lacks over that same connection, so the offer never says where it came from. The push ends once one peer offers the new state to others itself. If none can be reached, it says that only this computer has the update.
- **Fetching:** a git repo remembers, in its `.git/gittorrent` folder, the last state that it got completely. A fetch gets only the packs listed after that state's own, and downloads those that the node doesn't have. If git has deleted part of that history since, or `--refetch` is used, it gets all packs again. For this to work, a push lists its pack again if an earlier state already had the same one, such as when a deleted branch comes back.
- **Background sync:** for each repo, the daemon asks several peers for the newest signed state about every 30 minutes, verifies it, then stores and seeds the new chunks and patches. It never touches the user's repo: no changes to files, branches, the index or `origin/*`. `git fetch` and `git pull` use the local store after a check for anything newer. With no peer reachable, they still deliver what was already synced, with a warning, and fail only if the git repo has all of that. Everything else that asks for the official state, such as `git push`, still needs a peer. The times of syncs are kept only in the daemon's memory. `gittorrent status` shows how many new commits are available. For that, the store keeps the last state that git got while there is a newer one, and the commits are counted in the packs listed since. It can count too many after a forced push from a clone that was missing official commits. If the computer slept through a sync, the repo waits a new random time, so that several repos don't sync at once.
- **Unseeding:** `gittorrent unseed` stops serving and syncing a repo and deletes the daemon's copy, but not the user's working repo. It asks first if no other peer is known to have the newest state. Cloning, fetching or pushing the repo again resumes seeding.

**Patches.** A signed record (identity, nickname, base, head, title, UTC date, revision number, pack manifest) that peers pass along. The title is the first line of the newest commit's message. Only maintainers can change official branches; a patch stays separate until one of them merges it. Identities are free to create, so the main defence against flooding is a hard limit on what each peer stores (the numbers are starting defaults, to be tuned in testing):
- **Storage limit:** each peer keeps at most 100 MB of unmerged patches per repo, whoever sent them. Users can change this for their own node with `gittorrent config`.
- **Patch size:** at most 5 MB per patch. The signed record, proof of work, permission and available space are checked before any pack data is downloaded. The transfer stops if it exceeds the declared size.
- **Reserved space:** half the storage is kept for approved contributors and identities with a patch already merged in this repo, so new identities can't crowd them out.
- **Expiry:** unmerged patches are deleted 30 days after the date in their signed record. Every peer uses that date, so peers don't pass expired patches back to each other. A date more than a day ahead is refused; the margin allows for clocks that differ. Small signed records of merged patches are kept for reputation.
- **Extra friction:** proof of work and a quota of 10 unmerged patches per identity in each repo slow an attacker down but are not the main defence.
- **Who may submit:** `open` (default) or `approved`. The setting, approved list and blocklist are part of the maintainer-signed state record, so every peer enforces the same rules. These lists are public. Blocking an identity also deletes its unmerged patches, and `allow` lifts a block.
- **Known limit:** in `open` mode, an attacker with many identities can temporarily fill the newcomers' space. The maintainer can respond by switching to `approved`.
- **Revising and withdrawing:** both are records signed by the identity that submitted the patch, and the valid one with the highest revision number wins. A revision keeps the patch ID and replaces the old version within the same storage limits. Withdrawal is best effort, since peers can keep copies. Merged patches can't be revised or withdrawn.

**Finding peers.** The URL carries a few onion addresses as hints (`?peer=<onion>&peer=<onion>`), and peers then exchange further addresses. A node announces its own address to up to 8 peers when it gets a repo and after each sync, and asks them whom they know. Since anyone can claim anything, a node connects to an announced address before it names it to others, and it names at most 50. A list with anything but onion addresses in it is refused as a whole. A peer is forgotten after three failures in a row, unless nobody else could be reached either. Peers are kept apart for each repo, and a node names them only at the address of that repo. `gittorrent status` prints a URL that includes the node's own address, so a repo can still be shared after its founder goes offline. A Kademlia-style DHT over onion services (built last before the first release) lets a bare repo ID work after the original peers disappear. New nodes join it through a few starting addresses that ship with the program and can be changed. The project must keep those starting nodes running, ideally with different people and internet connections. If they all go offline, existing nodes keep working from the DHT nodes they remember, but new nodes can't join without another address. The first lookups are tried much earlier, in a throwaway experiment over real Tor right after peer-to-peer seeding works. The goal is at least 90 of 100 lookups within 1 minute; if it is missed, the DHT design changes before it is built. Bad DHT nodes can get in the way of lookups but can't forge content. Lookups ask several nodes, so one bad node can't hide a repo, and each node stores at most 10 MB of entries (a starting default). DHT entries map a repo ID to onion addresses and an expiry time. IP addresses are never stored, sent or accepted, and all DHT traffic uses the same Tor-only `Transport`. Peers must re-announce regularly, so dead addresses expire. DHT nodes can see which repo IDs are announced and looked up, but not by whom.

**Anonymity rules**
1. All networking goes through one `Transport` trait. Clippy `disallowed-types`/`disallowed-methods` bans direct sockets and DNS elsewhere. If Tor is unavailable, operations fail with a clear error within 3 minutes; there is never a direct-connection fallback. Git commands that GitTorrent runs itself get an empty `GIT_ALLOW_PROTOCOL`, because in a partial clone git otherwise downloads missing objects directly. The loopback transport used by tests is compiled only with a `test-transport` Cargo feature that is off by default. Release builds can't include it, the test peer or shortened waiting times. No setting or environment variable can turn them on, and a check confirms this.
2. The identity key is shared across repos, but each repo gets its own random onion address and isolated Tor circuits. Onion keys are never derived from or signed by the identity key. Patches and states are sent over fresh circuits and never name the sender's onion address, so seeding a repo doesn't reveal who is seeding it. A node doesn't offer its owner's new patch or state from its own address until another peer has offered it back, because the first node to offer it would otherwise be its author's. With no other peer reachable, a patch waits, but an official state is offered anyway, because nobody could get it otherwise. A push to an official branch finishes once another reachable peer has the update, so the maintainer can then go offline.
3. Clone and init set repo-local git config to the user's GitTorrent identity and disable signing of commits and of tags, which are separate git settings. In a repo cloned without an identity, they set a placeholder until one is created. They also add a hook that resets each new commit to midnight UTC, because git has no setting for this. The hook rebuilds only the commit itself (`git commit --amend` would pull in other staged files), changes only commits the user has just made, and lets the user's own hooks run. The hash that `git commit` prints is therefore out of date. The hook can't cover annotated tags, so they need `gittorrent scrub` before a push. Each repo includes one settings file from the data folder, so a new identity applies to all of them without a list of where they are. That file sets `core.hooksPath` to a folder with every hook that git knows, each of which then runs the user's own one. The repo also has a copy of the name, or deleting the data folder would bring back the global one. Tools that refuse to work when `core.hooksPath` is set, such as `pre-commit install`, don't work in these repos.
4. Push **rejects** new commits or tags with a foreign name/email, non-UTC timezone, a time other than midnight UTC, or a signature, and points to `gittorrent scrub`. It reads every commit header, because merging a signed tag hides the tagger's name, email and time in one that `git log` doesn't show. It accepts only branches, tags and patches. It doesn't silently rewrite, because that would change commit hashes behind the user's back. Already-published commits are exempt. So are commits from a contributor's patch, so that maintainers can merge them, and `scrub` leaves both alone. Nodes run the same check on every patch they receive, so a modified client can't use this exemption to get identifying details published.
5. Push warns about emails, the local username, hostname or home path found in messages, filenames or added lines, and about identity trailers such as `Co-authored-by`. It asks before sending anything, and stops if there is no terminal to ask in.
6. `init` on a repo with history lists the identities it contains and requires a choice: squash to a fresh commit, scrub, or publish as is. It also shows the warnings from rule 5. Squashing gives one commit for each shared branch and no tags. After squash or scrub, the original history stays in the local repo, outside its branches and tags, so that rule 4 stops even `git push --mirror` from publishing it.
7. Patches, revisions and withdrawals wait a random delay of 5 to 60 minutes (skippable). Peer messages carry no OS, version or clock details beyond the protocol version. Packs are built with fixed git settings, so they don't reflect the user's own. That means compressing everything again on a single processor core, which is slow for large repos: stored objects keep the settings that they were compressed with, and the number of cores also changes the result.
8. Clone and fetch warn when `.gitmodules` or LFS settings point to ordinary URLs, since fetching those would bypass Tor.
   - With Git LFS installed, an ordinary clone contacts the LFS server without being asked, so clone turns LFS downloads off for that repo (`lfs.fetchexclude`).
   - Push refuses if LFS would upload files, and names the command that skips it (`GIT_LFS_SKIP_PUSH=1`). The helper must refuse before it lists any branches, because LFS's upload hook runs straight afterwards.
   - Clone refuses `--recurse-submodules` if a submodule has an ordinary URL. Git blocks `gittorrent://` submodules by default, so clone prints the command that fetches them.
9. Background sync intervals are random (about 20-40 minutes) and scheduled independently for each repo, with a random delay after startup, so that timing doesn't link a user's repos.
10. The DHT node has its own random onion address, unrelated to any repo address or the identity key. Each repo is announced and looked up separately, over its own isolated circuit. Announcements happen at independent random times and contain only that repo's onion address, never the DHT node's address or an identity. This stops the DHT from linking the repos a user seeds.

## Files to create

Cargo workspace:
- `crates/core/`: `identity.rs`, `onion.rs` (onion addresses), `url.rs`, `records.rs` (genesis, membership, state, patch), `select.rs`, `chunks.rs`, `store.rs`, `config.rs` (the settings of a node)
- `crates/gitio/`: `repo.rs`, `pack.rs`, `count.rs` (counts the commits in packs without a git repo), `settings.rs` (settings and hooks for the user's repos), `run-hook.sh` (what each hook runs), `sanitize.rs`, `scan.rs`; calls the system `git` for pack work
- `crates/net/`: `transport.rs`, `tor.rs` (Arti), `loopback.rs` (tests only), `protocol.rs`, `swarm.rs`, `monitor.rs` (peers, circuits and problems for `status`), `pex.rs` (which peers are known for each repo), `dht.rs`
- `crates/cli/`: binaries `gittorrent` and `git-remote-gittorrent`, plus `daemon.rs`, `local.rs` (how commands talk to the daemon), `passphrase.rs` (asks for the passphrase), `unlocked.rs` (keeps the key in the daemon while it is unlocked), `push.rs` (publishes a new state), `seed.rs` (stores and serves what was cloned), `sync.rs` (regularly gets the newest state), `fast.rs` (tests only: shorter times between syncs), `fetch.rs` (which packs a git repo still needs), `commits.rs` (what new commits show), `backup.rs` (exports and imports the identity) and `hook.rs` (hides their time); multi-node tests in `crates/cli/tests/`
- `crates/testpeer/`: the test peer, never part of a release
- `experiments/dht/`: the early DHT experiment, outside the workspace and never part of a release; run with `scripts/dht-experiment.sh`
- `scripts/dev-net.sh`: starts alice, bob and carol over real Tor for trying things by hand, and stops only those three daemons. It can also start or stop one node, cut its internet or block Tor, list the addresses it contacted, shorten long waits (`--fast`, with programs built in `target/fast`, so that they are never taken for a release), start extra DHT nodes (`--dht <number>`) and run the test peer. With `testpeer --compare`, that looks for anything that links two repos on one node. The test nodes use only each other as DHT starting addresses
- `scripts/check.sh`: runs the checks required on every change
- `scripts/tor-tests.sh`: runs the automated real Tor suite
- `scripts/dht-tests.sh`: runs the large DHT test without Tor
- `clippy.toml`, `.cargo/audit.toml`, `README.md`, `docs/protocol.md`, `docs/threat-model.md`, `docs/testing.md`, `docs/dht-experiment.md`

Main libraries: `arti-client` (default features off, because they add a second TLS library; features `tokio`, `rustls`, `compression`, `static-sqlite`, `onion-service-client`, `onion-service-service`, `vanguards`, `experimental-api`), `tor-proto` (feature `stream-ctrl`, for listing circuits), `tor-hsservice`, `rustls` (Arti leaves the choice of its cryptography library to us: `aws-lc-rs`, because `ring` has no post-quantum key exchange), `tokio`, `ed25519-dalek`, `blake3`, `sha3` (checksums in onion addresses), `serde` + `postcard`, `clap`. Signatures cover the exact bytes received, avoiding re-encoding bugs. Key files have 0600 permissions; the identity key is also encrypted (`argon2` + `chacha20poly1305`), with 64 MiB of memory and 3 passes for each guess at the passphrase.

Notes on Arti:
- Check its current docs while implementing, since its APIs still change. Read the limitations in its `doc/OnionService.md` before hosting anything.
- Use "full" vanguards. The Tor Project recommends them for services that stay up for more than a month, and the default is "lite".
- Launching an onion service doesn't connect to Tor by itself, so the daemon also has to call `bootstrap`, and try again if that fails.
- It says that a new onion service is reachable only after all relays that it publishes the address to have answered. One that never answers delays this by 5 minutes, so after 20 seconds the daemon also tries to connect to the address itself.
- One attempt to connect to an onion service can take 2 minutes if it begins just before the service comes online, so the daemon starts another one alongside it every 20 seconds.
- It first contacts relays from a list in its source code. Some of them have left the network, so `scripts/dev-net.sh` counts that list as known relays too.
- Once it has connected, its status never says that the connection was lost. So `gittorrent status` also asks a directory relay for a stream, which needs its `experimental-api` feature.
- It tells which circuit a connection uses, but gives no access to the circuits that it opens for itself, such as to publish or look up addresses. `status --verbose` says that it leaves these out.
- Removing a service leaves its key behind, because Arti has no way to delete one yet. Unseeding a repo has to deal with this.
- It can end the whole program when the Tor network drops support for its version, so the next command must say to update GitTorrent.

## Scope notes

**Not in the first version:** issues and comments, web interface, private/encrypted repos, M-of-N signatures, history compaction, replacing or revoking a stolen identity key, changing a nickname, passphrase or default branch, sharing Git LFS files, systems other than Linux.

**Name note:** an inactive 2015 project, `cjb/GitTorrent`, uses the same name and `gittorrent://` scheme. Worth renaming before any public release.

## Verification

### Testing on one computer

- **Separate nodes:** `GITTORRENT_HOME` selects a node's data folder, identity, daemon and socket. Git passes it on to `git-remote-gittorrent`. Tests also give each node its own `HOME` and git config, so the developer's real settings aren't used.
- **Real Tor tests:** several daemons using the public Tor network. An automated suite (`scripts/tor-tests.sh`) covers the hostless, linkability, identity leak and network leak tests. It runs before merging networking changes and before every release, retries connection setup, and keeps traffic small. A networking feature is finished only after passing here.
- **Separate IPs:** in the real Tor tests and `scripts/dev-net.sh`, each node runs in its own Linux network namespace with its own private IP. Direct traffic between nodes is blocked, each node's traffic is captured, and no node's IP may appear in anything another node receives. Cutting one node's internet must make it fail cleanly. `pasta` sets up the namespaces and their internet access without root. Nodes have no IPv6 internet, but attempts to use it are recorded, so that a leak over IPv6 shows up.
- **Fast local tests:** the same daemons and real `git` over the loopback transport (Unix sockets), run on every change. This transport can delay, drop and corrupt data, for the bad-peer, stale-state and flood tests. Test builds can shorten timers such as background sync, on this transport and on real Tor. Where practical, one test runs on either transport.
- **What one computer can't show:** nodes still share one public IP and clock, so leak tests use distinctive fake values. Before a release, repeat the hostless test, and a clone by repo ID using the real starting nodes, once with a node on another internet connection. The DHT's behaviour with thousands of real users can't be tested before release. No test here shows resistance to someone watching the network and matching traffic.

### Testing by hand

Every acceptance criterion can be checked without reading or changing the code. `docs/testing.md` gives the steps, using `scripts/dev-net.sh`, `gittorrent status` and the test peer.

The test peer joins a repo, shows everything it receives, and misbehaves on request: forged or old records, corrupted or oversized chunks, IP addresses, floods of patches. It contacts only nodes started by `scripts/dev-net.sh`.

Tools to install first: `cargo-audit` (with `cargo install`), `git-lfs`, `b3sum`, `pasta` (Ubuntu's `passt` package), `nftables`, `tcpdump` and `curl`.

### Tests

- **Unit and property tests:** forged, replayed and rolled-back records are rejected; the selection rule gives the same result in any arrival order; corrupted chunks are refused; a patch revision or withdrawal signed by another identity is rejected; onion keys are random and never come from the identity key.
- **Hostless test (loopback and real Tor):** A creates a repo, B clones, **A shuts down**, C clones from B, C submits a patch, A returns and merges it, B fetches the result. All use the real `git` command.
- **Background sync test:** after a sync, a repo with uncommitted changes has identical files, index and refs, and its node serves the new state to another peer.
- **Flood test:** thousands of new identities submit patches. Storage stays under the limit, a known contributor's patch still gets through, oversized patches are refused before download, and switching to `approved` makes peers refuse unapproved identities.
- **Identity leak test:** set a distinctive name, email, hostname, timezone and signing key; commit and push; then search all decompressed objects, records and captured protocol messages for any of them. With `--self-test`, it proves that it finds values planted on purpose.
- **Linkability test:** the test peer downloads two repos from one node, asks each address for the other repo and its peers, and finds nothing that is in both. It does find the founder of two repos, which shows that the comparison works. one user in two repos shows the same identity on contributions but different onion addresses, and no record or peer message ties an onion address to an identity. A user who only seeds never exposes their identity key. One user seeding two repos produces DHT announcements that share no address, circuit or identity, and entries containing an IP address are refused.
- **DHT test (`scripts/dht-tests.sh`):** 100 nodes over the loopback transport, while a quarter leave and others misbehave. At least 95 of 100 lookups must succeed. It runs before merging DHT changes and before every release. Small test networks use a lower limit on how many nodes each one remembers; otherwise every node knows all the others and lookups are never really tested.
- **Network leak test:** run the daemon under `strace -f -e trace=network`. Expect no UDP or DNS, only Tor relay connections and the local socket; with Tor blocked, expect a clean failure.
- **Real Tor suite (automated):** the hostless, linkability, identity leak and network leak tests on real Tor, with each node in its own network namespace.
- `scripts/check.sh` runs `cargo test --workspace --all-features`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo audit` and the check that release builds exclude test code. With `--self-test`, it proves that each check catches a planted mistake. Without `--all-features`, cargo skips every test that uses the loopback transport.
- `.cargo/audit.toml` ignores two vulnerabilities that come with Arti. RUSTSEC-2023-0071 is in `rsa` 0.9, which Arti uses only to check signatures. RUSTSEC-2026-0387 is in a crate that `Cargo.lock` lists but that is never compiled. Remove both entries once Arti moves to `rsa` 0.10 and newer elliptic curve crates.
- An independent security review should come before anyone relies on this for safety.
