# GitTorrent user stories

The design is in [PLAN.md](PLAN.md). Stories are in build order.

**Ordering:** Tor is the biggest technical risk, so hosting and cloning over it come as early as possible. Every networking story must work over real Tor, fail with a clear error when Tor is unavailable, never connect directly, and still pass the leak checks in US-27, US-28 and US-44, and in US-47 once the DHT exists. Every story must pass the checks in US-42. Until milestone 3 is complete, use only made-up identities and throwaway repos, because the protections for names, emails and times in commits are not finished.

**Roles:** *founder* (creates a repo), *maintainer* (updates official branches), *contributor* (submits patches), *reader* (clones, fetches and seeds), *new user* (deciding whether to rely on GitTorrent), *security reviewer* (checks its claims), *developer* (builds and tests GitTorrent).

**AC** means acceptance criteria: a story is done when all of them pass.

## Testing by hand

Every criterion can be checked by hand, without reading or changing the code. Each one says what to do and what to look for. `docs/testing.md` says how to build GitTorrent and install the tools needed, then gives the exact commands and expected output for each criterion. A story isn't done until its steps are there.

- **Nodes:** A, B and C are separate nodes: the test nodes alice, bob and carol from US-43, or separate computers. "Another node" is any of them except the one in use. Before US-43, it is a second data folder.
- **Data folder:** `~/.local/share/gittorrent`, or the folder set with `GITTORRENT_HOME`.
- **Test peer:** a separate program (US-44) that shows everything it receives and misbehaves on request. A story that needs a new kind of misbehaviour adds it.
- **Waiting:** once sent, an update or patch reaches the other nodes at their next sync, within about 40 minutes (US-08), or as soon as `git fetch` is run on them.
- **Clear error:** the command stops within 3 minutes of the problem and says what went wrong and what to do. Right afterwards, `echo $?` prints a number other than 0.
- **`<identity>`** in a command is a key fingerprint.

## Milestone 1: Share a repo between two nodes

### US-42: Check every change automatically

As a developer, I want one command that runs the tests, lint and build checks, so that mistakes that could expose users are caught before they are merged.

**AC:**
- `scripts/check.sh` runs `cargo test`, `cargo clippy` and `cargo audit`, and prints pass or fail for each check. If any fails, `echo $?` prints a number other than 0.
- It fails if code outside the transport layer opens a socket or looks up a hostname, or if the release build contains the test transport, the test peer or shortened waiting times.
- `scripts/check.sh --self-test` plants one mistake for each check in a temporary copy of the project: a failing test, a lint warning, a crate with a known vulnerability, a vulnerability ignored without a reason, a direct connection, a hostname lookup, and test code in a release build. It prints that each one was caught, and `git status` shows that the project is unchanged.
- If a tool such as `cargo audit` is missing, it fails and says how to install it.
- A known vulnerability is ignored only if it is listed with a reason in `.cargo/audit.toml`. Every run prints the ignored ones with their reasons, or says that there are none.

### US-01: Create an identity

As a contributor, I want to generate an identity key with a nickname and fingerprint, so that I can sign work without using my real name.

**AC:**
- `gittorrent identity create` asks for a nickname and warns against reusing one from elsewhere.
- `gittorrent identity show` prints the nickname together with the key fingerprint. Before an identity exists, it says so and names the command that creates one.
- Creating an identity with the same nickname on another node gives a different fingerprint.
- Running `create` again says that an identity already exists, and `show` still prints the same fingerprint.
- A nickname has 1 to 32 characters: letters from `a` to `z` in either case, numbers, spaces, `-`, `_` and `.`. It starts and ends with a letter or number. Anything else is refused with the reason.

### US-02: Share a repo

As a founder, I want to run `gittorrent init` in a git repo and get a URL, so that others can find and verify it.

**AC:**
- `gittorrent init` prints a URL in the form `gittorrent://<repo-id>`. US-27 adds the onion address.
- `git remote -v` then shows the URL as `origin`. If the repo already has an `origin`, `init` leaves it alone, adds the URL as `gittorrent` and says so.
- `init` lists what it shares: the current branch and the tags in its history. `gittorrent init --all` shares every local branch and tag.
- Running it again in the same repo says that it is already shared and prints the same URL. Running it in a second repo prints a different repo ID.
- Running it outside a git repo, before the first commit, with no branch checked out, in a shallow clone (`git clone --depth 1`), or without an identity fails with a message saying what to do.

### US-43: Run several nodes on one computer

As a developer, I want to run several separate nodes on one computer, so that sharing between them can be checked by hand.

**AC:**
- `scripts/dev-net.sh start` starts nodes alice, bob and carol, each with its own home folder, git settings, GitTorrent data and private IP address. `scripts/dev-net.sh shell bob` opens a terminal as bob. After `scripts/dev-net.sh stop`, it says that bob isn't running.
- Nothing done in those terminals changes the developer's own setup: in a normal terminal, `gittorrent identity show` and `git config --global --list` print the same as before.
- The nodes can reach the internet but not each other: `ping` gets replies from a public address, but not from another node's private IP address.
- `scripts/dev-net.sh offline bob` cuts bob's internet connection until `online bob`. `block-tor bob` blocks only known Tor relays until `unblock-tor bob`, so ordinary websites still load.
- `scripts/dev-net.sh traffic bob` lists every address bob contacted, with the time, the protocol, and whether it is a known Tor relay.

### US-27: Host from an onion address

As a founder, I want each repo served from its own random onion address included in its URL, so that people can reach it without learning where I am or linking it to my other repos.

**AC:**
- `gittorrent init` prints the URL as `gittorrent://<repo-id>?peer=<onion>`, where `<onion>` is the repo's full address ending in `.onion`.
- It also prints a complete `git clone` command. The URL is in quotes, because some shells treat `?` as a wildcard. A folder name follows it, because git would otherwise name the folder after the whole URL.
- On another node, which can reach the first only through Tor, `git ls-remote '<url>'` prints the shared branch with the same commit hash as on the founder's node.
- Two repos on one node have different onion addresses.
- `scripts/dev-net.sh stop alice` stops only alice's daemon, and `git ls-remote` for alice's repo then ends with a clear error on another node. After `scripts/dev-net.sh start alice`, it works again, and `gittorrent init` on alice prints the same URL.
- `scripts/dev-net.sh traffic` shows that both nodes used only TCP connections to known Tor relays: no UDP, no DNS and no other address.

### US-03: Clone a repo

As a reader, I want to run `git clone 'gittorrent://...'`, so that I can get a verified copy using the git commands I know.

**AC:**
- The clone has the branch checked out that the founder was on at `init`. `git branch -r`, `git tag` and `git log` show the same branches, tags and commit hashes that `init` shared, and `git fsck` finds no problems.
- It shows progress while connecting and downloading, then a download summary: how much was downloaded and from how many peers.
- If the cloning node's daemon is stopped, `git clone` starts it and still works.
- Cloning works on a node without an identity.
- If one character of the repo ID is changed, or the `?peer=` part is missing, the clone ends with a clear error. US-36 makes the second one work.
- With Tor blocked, or with the founder's node stopped, the clone ends with a clear error and leaves no folder behind, and `scripts/dev-net.sh traffic` shows no direct connection.

### US-44: Test with a bad peer

As a developer, I want a test peer that shows everything it receives and misbehaves on request, so that protection against bad peers and leaks can be checked by hand.

**AC:**
- `scripts/dev-net.sh testpeer '<url>'` joins a repo as an ordinary peer and prints a URL for cloning from it. It prints every record and message it receives in readable form, and saves each one as a file in a folder that can be searched with `grep`.
- After it exchanges data with another node in both directions, the saved messages contain none of that node's IP address, username, hostname, operating system, software version or clock time. Only the protocol version appears.
- `scripts/dev-net.sh testpeer --list` names each kind of misbehaviour and the story that uses it, and `testpeer --misbehave <name> '<url>'` uses one. When one is used, the test peer prints what it sent, so the tester knows the attack happened.
- A clone from the test peer alone, while it sends a changed genesis record, membership record, state, manifest or chunk, ends with a clear error naming what didn't match, and leaves no folder behind.
- It refuses to contact anything except nodes started by `scripts/dev-net.sh`.

### US-13: See node status

As a reader, I want `gittorrent status` to show my repos, peers and sync state, so that I can tell whether things are working. *(Later stories add to its output.)*

**AC:**
- `gittorrent status` shows whether the daemon is running and whether Tor is connected. If the daemon is stopped, it says so and doesn't start it.
- For each repo, it shows the repo ID, the founder's fingerprint, the number of the current official state, the fingerprint that signed it, and the number of connected peers.
- For each repo, it also shows a URL that others can clone from. If this node serves the repo, the URL includes its address, and a note says that sharing it can link the user to that address.
- It lists recent problems, such as a rejected state or a dropped peer, with the time and reason.
- `gittorrent status --verbose` adds each peer's onion address, and each Tor circuit from the last hour with the repo and purpose it was used for.

### US-20: Commit safely by default

As a contributor, I want clone and init to set my GitTorrent name and email, hide the time and timezone of new commits, and turn off signing for that repo, so that my working hours and global git settings don't leak.

**AC:**
- The global git settings hold a real name, email and signing key, and sign all commits and tags. In a cloned or initialized repo, `git cat-file -p` shows none of this in a new commit or tag. The global settings are not changed.
- Commits show `nickname <fingerprint@gittorrent.invalid>`, the same in every repo on that node.
- After a commit, an amend or a merge, `git log --format=fuller` shows midnight UTC for both dates. The message, the files and anything else that was staged are unchanged. *(The hash that `git commit` prints is out of date; `git log` shows the right one.)*
- Commits made by someone else, or already published, keep their hashes, such as after a fast-forward merge.
- In a repo cloned without an identity, new commits use a placeholder name and email. After `gittorrent identity create`, new commits there use the new identity.
- Git hooks that the user already had, in the repo or in their global settings, still run.

### US-04: Publish changes

As a maintainer, I want `git push origin main` to sign and publish a new official state, so that everyone can tell the update is genuine.

**AC:**
- After a push, a fresh clone on another node has the new commits. `gittorrent status` there shows a higher state number than before, signed with the maintainer's fingerprint.
- After a second branch and a tag are pushed, a fresh clone has them too, with the same hashes.
- A push to an official branch by anyone who isn't a maintainer is refused with a clear error, and `git ls-remote origin` prints the same hashes as before.
- When the test peer offers another node a forged or altered state, `git ls-remote origin` there prints the same hashes as before, and `gittorrent status` shows the rejection and the reason.
- As with any git remote, a push that would drop official commits is refused unless `--force` is used. `git push origin --delete <branch>` removes any branch except the default one, which is the one a clone checks out.

### US-05: Fetch updates

As a reader, I want `git fetch` and `git pull` to download only what is new, so that staying current is quick.

**AC:**
- After a maintainer pushes, `git fetch` on another node updates `origin/*` to the hashes that `git ls-remote origin` prints. `git pull` also updates the current branch.
- After a small change to a repo of about 20 MB, the download summary shows less than 1 MB, because stored chunks are not downloaded again.
- When there is nothing new, `git fetch` succeeds and says that nothing was downloaded.
- If no peer is reachable, `git fetch` ends with a clear error and leaves the repo unchanged. US-08 adds one exception.

### US-06: Protect my identity key

As a contributor, I want my key encrypted with a passphrase and unlocked only for a limited time, so that someone who gets my files can't act as me. *(Keys made before this story are unencrypted. Use them only for testing, and delete the data folder when this story is done.)*

**AC:**
- `gittorrent identity create` asks for a passphrase twice and refuses an empty one.
- `ls -lR` on the data folder shows that only the owner can read the key files or use the daemon's socket. With a copy of the whole data folder on another node, `git push` is refused without the passphrase.
- When the key is locked, `git push` asks for the passphrase. After a wrong one, the push fails, and `git ls-remote origin` on another node prints the same hashes as before.
- The key locks 15 minutes after the passphrase was entered, or when the daemon stops, and the next push asks for it again. `gittorrent config unlock-minutes <number>` changes the time, and `gittorrent config` lists the current settings.
- Cloning, fetching and serving the repo to other nodes work while the key is locked.
- If git has no terminal to ask in, as in some editors, the push fails and says to run `gittorrent identity unlock` first. After that, the same push works.

### US-25: Back up my identity

As a contributor, I want to export and import an encrypted backup, so that losing a computer doesn't cost me my reputation.

**AC:**
- `gittorrent identity create` prompts for a backup and says that a lost key can't be recovered without one.
- `gittorrent identity export <file>` writes a backup encrypted with the identity's passphrase, and `gittorrent identity import <file>` asks for that passphrase.
- After an import on another computer, `gittorrent identity show` prints the same nickname and fingerprint, and a push from there is accepted as the same maintainer.
- A wrong passphrase or damaged file is refused and leaves any existing identity unchanged.
- Importing on a node that already has a different identity is refused and leaves that identity unchanged.

## Milestone 2: Remove the single host

### US-07: Seed what I clone

As a reader, I want my node to seed the repos I clone automatically, so that they stay available when the founder is offline.

**AC:**
- A creates a repo and B clones it. After A shuts down, C can still clone it, using the URL that `gittorrent status` shows on B.
- A clone from B still works after B's own `git clone` has finished and its terminal is closed.
- When the test peer downloads the whole repo from B, its saved messages contain neither B's nickname nor B's fingerprint.
- After B clones a repo of about 20 MB, `du -shc` on the clone's `.git` and the data folder shows a total of about 20 MB, not 40. Deleting either one leaves the other working.
- After A shares a repo of about 20 MB and runs `git gc` in it, `du -shc` on its `.git` and the data folder also shows about 20 MB. The same holds for a push of 20 MB of new files.

### US-08: Keep seeded repos fresh

As a reader, I want my node to fetch and seed new official states about every 30 minutes without changing my working repo, so that the network has less stale data and my work isn't disturbed.

**AC:**
- A pushes while B is offline. Within about 40 minutes of B coming back, and with no git command run there, `gittorrent status` on B shows the new state. After A shuts down, a clone from B has the new commits.
- In a repo with uncommitted changes, `git status`, `git diff` and `git for-each-ref` print the same before and after a sync.
- When the test peer offers B a state that fails verification, `gittorrent status` on B shows the reason and the same state number as before, and a clone from B still gets the valid state.
- `gittorrent status` shows each repo's last sync, its next one, and how many new commits are ready to fetch. If the last sync failed, it shows why.
- Commits that are already synced can be fetched with `git fetch` even when no peer is reachable.
- `scripts/dev-net.sh start --fast` shortens the time between syncs and prints the times used. `gittorrent status` then shows syncs that far apart.

### US-28: Keep repos unlinkable

As a reader, I want isolated circuits and independently randomized sync times for each repo, so that nobody can link the repos I seed to each other or to my identity.

**AC:**
- While two repos sync, `gittorrent status --verbose` lists no Tor circuit under both of them.
- Over several syncs, the gap between the last and next sync in `gittorrent status` varies between about 20 and 40 minutes, and the times differ for each repo. After the daemon restarts, each repo waits a random time before its first sync.
- One node seeds two repos by different founders. With the URLs that `gittorrent status` shows there, `scripts/dev-net.sh testpeer --compare '<url-1>' '<url-2>'` finds no address or identifier that appears in what it receives from both.
- No record or message that the test peer saves contains both an onion address and an identity.

### US-09: Discover more peers

As a reader, I want my node to learn about other peers from those it knows, so that I don't depend on the addresses in the original URL.

**AC:**
- C clones with a URL that names only A, while B also seeds the repo. `gittorrent status --verbose` on C then lists B's onion address too.
- After A shuts down, `git fetch` on C still succeeds through B.
- When the test peer sends C an entry with an IP address, `gittorrent status --verbose` on C doesn't list it, and `scripts/dev-net.sh traffic` shows no connection to it.
- When the test peer asks for one repo's peers at another repo's address, it gets none.
- With another peer online, `git push` finishes once that peer has the update. The maintainer can then shut down right away, and a third node still gets the new commits. With no other peer online, the push succeeds and says that only this node has the update.

### US-10: Download from many peers

As a reader, I want chunks fetched from several peers in parallel, so that clones are faster and survive a peer dropping out.

**AC:**
- When C clones a repo of about 20 MB that A and B both seed, the progress shows chunks arriving from two peers at once, and the download summary says how many came from each.
- If B is stopped partway through, the clone still completes, and `git fsck` finds no problems.
- If A and B are both stopped partway through, the clone ends with a clear error and leaves no folder behind.

### US-11: Survive bad peers

As a reader, I want corrupt or oversized data rejected and refetched elsewhere, so that a malicious peer can't damage my copy.

**AC:**
- When the test peer sends corrupted chunks and an honest peer is also online, the clone completes, `git log` shows the official hashes, and `git fsck` finds no problems.
- `gittorrent status` then shows that the test peer was dropped, and why.
- When the test peer offers a manifest or chunk over the size limit, `gittorrent status` shows that it was refused and names the limit. The test peer shows that none of it was downloaded.

### US-12: Detect stale or rolled-back state

As a reader, I want my node to compare several peers and refuse older states, so that nobody can hide updates from me.

**AC:**
- When the test peer offers an old state and an honest peer offers the newest, `git fetch` gets the newest, and `gittorrent status` shows its number.
- When only the test peer is reachable and offers a state older than one already seen, `git fetch` says so and changes nothing. The same happens after the daemon restarts.

### US-39: Stop seeding a repo

As a reader, I want to stop seeding a repo and delete its stored data, so that I control my disk space and what I share.

**AC:**
- After `gittorrent unseed <repo-id>`, `gittorrent status` no longer lists the repo, and cloning it from this node's address fails. Both are still true after the daemon restarts.
- `du -sh` on the data folder shows that the repo's disk space is freed.
- The user's working repo and other seeded repos are unchanged.
- The command says that copies held by other peers remain. If no other peer is known to have the newest state, it warns that the repo may be lost and asks before going on.
- Seeding resumes only if the user clones, fetches or pushes the repo again.

### US-40: Control the background process

As a reader, I want to stop the daemon and choose whether it starts at login, so that it runs only when I want.

**AC:**
- After `gittorrent daemon stop`, `gittorrent status` says that the daemon isn't running, and a clone from this node fails.
- After it starts again, `gittorrent status` lists the same repos, and a clone from this node works.
- The daemon stays off until a command needs it: `git fetch` starts it, but `gittorrent status` doesn't.
- `scripts/dev-net.sh stop` stops the test nodes' daemons, but not one that was started outside them. After `gittorrent daemon stop` in a normal terminal too, `pgrep gittorrent` prints nothing.
- With `gittorrent daemon autostart on`, the daemon is running after the computer restarts and the user logs in. With `gittorrent daemon autostart off`, which is the default, it isn't. *(Logging out isn't enough for this test, because some systems keep background programs running.)*

### US-45: Try the DHT early

As a developer, I want a throwaway experiment that measures DHT lookups over real Tor, so that a design that is too slow or unreliable is found before anything is built on it.

**AC:**
- `scripts/dht-experiment.sh` starts 30 simple DHT nodes over real Tor on one computer. Each remembers only a few others, so that lookups take several steps.
- It runs 100 lookups, some of them after a third of the nodes have been stopped. It prints how many succeeded, how many steps they took, and the typical and slowest times.
- `docs/dht-experiment.md` records the results and says whether they meet the goal: at least 90 of 100 lookups succeed within 1 minute. If they don't, it says what will change in the design, and PLAN.md is updated before milestone 6 starts.
- The experiment's code is in its own `experiments/dht/` folder, and `scripts/check.sh` fails if the release build contains it.

## Milestone 3: Keep real identities out of git data

### US-30: Warn about links that bypass Tor

As a reader, I want a warning when submodules or LFS point to ordinary URLs, so that fetching them doesn't reveal my IP address.

**AC:**
- Cloning a repo whose `.gitmodules` or LFS settings contain any URL that isn't `gittorrent://` shows a warning naming the URL and the risk. So does a `git fetch` that brings in a new one.
- The clone itself does not contact those URLs, even with Git LFS installed: `scripts/dev-net.sh traffic` shows no connection to them, and LFS files stay as small text pointers. With `--recurse-submodules`, a clone with such a submodule stops with a clear error instead.
- In a repo that uses Git LFS, `gittorrent init` says that the LFS files themselves are not shared. With Git LFS installed, `git push` stops with a clear error before LFS uploads anything. It names the command that pushes without LFS, and that command works.
- In a partial clone of an ordinary repo (`git clone --filter=blob:none`), `gittorrent init` never downloads missing files. It stops with a clear error if it needs them, and `scripts/dev-net.sh traffic` shows no new connection to that repo's server.
- `gittorrent://` submodules cause no warning. The clone prints the command that fetches them, and that command works. *(Git blocks unusual URL types in submodules by default.)*

### US-21: Block identifying commits

As a contributor, I want push to reject new commits with a foreign identity, exact time, timezone or signature, so that I can't expose myself by accident.

**AC:**
- Push rejects new commits and tags with another name or email, a non-UTC timezone, a time other than midnight UTC, or a signature. This includes the details that git hides in a merge commit when a signed tag is merged, which only `git cat-file commit HEAD` shows. *(New annotated tags always carry an exact time, so they need a scrub first.)*
- The error names each affected commit or tag and the reason, and points to `gittorrent scrub`.
- After a rejected push, `git log` and `git ls-remote origin` print the same hashes as before, and the test peer has received nothing.
- Commits that are already published are exempt: in a repo shared with its original history, a push of new, clean commits is accepted.
- Anything that isn't a branch, tag or patch is refused, such as a stash or notes.

### US-22: Scrub commits

As a contributor, I want `gittorrent scrub` to clean my unpublished commits and tags, so that I can fix a rejected push easily.

**AC:**
- After a scrub, a push that was rejected for its commits or tags is accepted.
- Only identity, time, timezone and signature change: `git diff <old> <new>` prints nothing, and commit messages stay the same.
- Published commits keep their hashes.
- Uncommitted changes stay as they are.
- The command lists the old and new hash of each rewritten commit and tag, or says that there is nothing to scrub.

### US-23: Warn about identifying content

As a contributor, I want warnings when messages, filenames or added lines contain emails or my username, hostname or home path, so that I can remove them before publishing.

**AC:**
- Push warns about each of these in new commits, showing the commit and whether it was found in the message, a filename or an added line, with the file and line number.
- Push also warns about identity trailers such as `Co-authored-by`.
- The warning appears before anything is sent and asks whether to go on. After "no", `git ls-remote origin` on another node prints the same hashes as before. With no terminal to ask in, the push stops.
- GitTorrent addresses, which end in `@gittorrent.invalid`, cause no warning.

### US-24: Handle existing history

As a founder, I want `init` to list the identities in existing history and make me choose squash, scrub or publish as is, so that I never expose past authors unknowingly.

**AC:**
- `init` lists every author, committer and tagger name and email found in the history it is about to share.
- Nothing is published until the user chooses, and there is no default choice: pressing Enter asks again.
- After squash or scrub, a clone on another node shows none of the listed names or emails as author, committer or tagger. After squash, it has one commit for each shared branch and no tags.
- Publishing as is leaves all commit hashes unchanged.
- `init` also shows the warnings from US-23 for what it is about to share.
- After squash or scrub, the original history stays in the founder's repo under a name that `init` prints, and is not in the clone. Pushing that name is refused.

## Milestone 4: Accept contributions

### US-14: Submit a patch

As a contributor, I want to push to `refs/patches/new`, so that I can propose a change for a maintainer to review without being able to alter the official repo.

**AC:**
- `git push origin HEAD:refs/patches/new` prints a patch ID, and `gittorrent status` on another node then shows one more stored patch.
- When the test peer sends an altered patch, or one with commits that US-21 would reject, other nodes don't store it, and their `gittorrent status` shows the reason.
- Official branches are unchanged by a submission: `git ls-remote origin` prints the same hashes as before.
- The checks and warnings from US-21 and US-23 apply.
- Without an identity, the push fails and names the command that creates one.

### US-15: List patches

As a maintainer, I want to list submitted patches with their title and author fingerprint, so that I can decide what to review.

**AC:**
- `gittorrent patch list` shows each unmerged patch's ID, title, nickname and fingerprint. The title is the first line of the newest commit's message.
- Two authors with the same nickname can be told apart by fingerprint.
- A patch submitted while the maintainer's node is off appears in the list after it comes back, even if the contributor's node is off by then, because a third node passes it on.
- Control characters in a title, or in a nickname sent by the test peer, are shown as plain text and don't change the terminal display.

### US-29: Hide when and where I publish

As a contributor or maintainer, I want what I publish sent over fresh circuits, and patches also after a random, skippable delay, so that it is harder to match to my node or online times.

**AC:**
- The push says when the patch will be sent, 5 to 60 minutes later, and that `gittorrent patch send <id>` sends it now. After a `git fetch` on another node, `gittorrent patch list` there shows the patch only once it has been sent.
- A push to an official branch is sent at once, without a delay, and says that others can see when it was published.
- `gittorrent status --verbose` shows that each patch, and each push to an official branch, used its own new Tor circuit that isn't shared with seeding or syncing.
- What the test peer saves when it receives a patch doesn't contain the sender's onion address.
- When the test peer asks the sender's node directly, the node doesn't offer its own new patch or official update until another peer has offered it back. If no other peer can be reached, it offers an official update anyway, because nobody could get it otherwise, but a patch waits.
- If the daemon is stopped or no peer is reachable when the patch is due, it is sent once that changes.

### US-16: Review and merge a patch

As a maintainer, I want to fetch a patch as a normal git ref, so that I can review and merge it with my usual tools.

**AC:**
- `gittorrent patch fetch <id>` creates a local ref and prints its name. The ref works with `git diff`, `git log` and `git merge`.
- Fetching does not change the current branch or files.
- After the maintainer merges the patch, `git push` is accepted although the merged commits carry the contributor's identity, and `gittorrent scrub` doesn't change those commits.
- Other nodes then get the contributor's commits with `git fetch`, and their `gittorrent patch list` no longer shows the patch.
- `patch fetch` says that squashing or rebasing means the contributor gets no reputation credit.

### US-41: Follow up on a patch

As a contributor, I want to revise or withdraw my patch and see whether it was merged, so that I can respond to review.

**AC:**
- `git push origin HEAD:refs/patches/<id>` replaces the patch's contents and keeps its ID, even after an amend or rebase, and without `--force`. `gittorrent patch fetch <id>` on the maintainer's node then gets the new version.
- `gittorrent patch withdraw <id>` removes the patch from the maintainer's list and says that some peers may keep a copy.
- `gittorrent patch status <id>` shows whether the patch is waiting to be sent, open, merged or withdrawn, as far as this node knows.
- Revising or withdrawing someone else's patch is refused. When the test peer sends a revision or withdrawal signed by another identity, `gittorrent patch status` on other nodes doesn't change.
- Revising or withdrawing a merged patch is refused with a clear error.
- A revision or withdrawal waits like a new patch, and `gittorrent patch send <id>` sends it now.

### US-17: Limit patch storage

As a reader, I want my node to cap the size, total storage and lifetime of unmerged patches, so that nobody can fill my disk.

**AC:**
- `gittorrent status` shows the space used by each repo's unmerged patches and the limit, which is 100 MB by default. `gittorrent config patch-storage-mb <number>` changes it for this node.
- `git push` refuses a patch over 5 MB with a clear error. When the test peer offers one that is too large or lacks valid proof of work, it shows that nothing was downloaded. When it sends more than it declared, it shows that the transfer was cut off.
- On a node with the limit set to 20 MB, two patches of just under 5 MB from a new identity fill the half open to newcomers. `gittorrent status` there shows that its third is refused, but one from an identity with a merged patch is accepted. The same happens when the test peer submits patches from thousands of new identities.
- An identity can have at most 10 unmerged patches per repo. The next one is refused with a clear error.
- Unmerged patches are deleted 30 days after their date, and `gittorrent patch status <id>` then shows them as expired. Merged patches still show as merged. `scripts/dev-net.sh start --fast` shortens the wait.
- When the test peer sends a patch dated more than a day ahead, nodes refuse it, and `gittorrent status` shows the reason.

### US-18: Block an abuser

As a maintainer, I want to block an identity from submitting to my repo, so that I can stop repeat abuse.

**AC:**
- After `gittorrent patch block <identity>` with the test peer's identity, nodes with the new official state refuse its patches, and their `gittorrent status` shows the reason. The test peer shows that nothing was downloaded.
- That identity's unmerged patches disappear from `gittorrent patch list` on those nodes.
- Only a maintainer can change the blocklist. For anyone else, the command is refused.
- The command says that the blocklist is public.
- The blocked identity can still clone and fetch.

### US-37: Choose who can submit

As a maintainer, I want to switch my repo between open and approved-only patches and approve contributors, so that I can stop a flood without shutting out people I trust.

**AC:**
- New repos start as `open`, as `gittorrent status` shows.
- After `gittorrent patch policy approved`, nodes with the new official state refuse patches from identities that aren't approved, and the contributor's push says why.
- After `gittorrent patch allow <identity>`, that identity's patches are accepted in approved-only mode and can use the reserved half of the storage in US-17. The command also lifts a block.
- `gittorrent patch policy open` accepts new identities again, except blocked ones.
- The commands say that the policy and approved list are public, and are refused for anyone who isn't a maintainer.

### US-19: Build a reputation

As a contributor, I want `gittorrent whois <identity>` to show verified merged patches, so that others can check my work instead of taking my word for it.

**AC:**
- It lists the identity's merged patches known to this node, grouped by repo.
- A patch merged with its original commits counts. A squashed or rebased one doesn't.
- Commits that merely use someone's name or email in the author field don't count, and neither does a merged-patch record forged by the test peer.
- The output says that it covers only what this node knows, and that anyone can merge patches into their own repo.

## Milestone 5: Share control of a repo

### US-31: Add a maintainer

As a founder, I want to add a maintainer by identity, so that official updates don't depend on me alone.

**AC:**
- After `gittorrent maintainer add <identity>`, `gittorrent status` on other nodes lists that identity as a maintainer. That person can push to official branches, and other nodes get the commits with `git fetch`.
- The new maintainer can publish while the founder is offline.
- A maintainer who has pushed before still gets what another maintainer pushed while their node was off, as long as some node that has it is online. Once their node is back, a push without those commits is refused, and `git fetch` gets them. After a merge, the push is accepted. This works for the founder too.
- Only the founder can add a maintainer. For anyone else, the command is refused. When the test peer sends a membership change signed by someone else, the maintainers that other nodes list don't change.

### US-32: Remove a maintainer

As a founder, I want to remove a maintainer so that peers stop accepting their updates, even if they keep publishing.

**AC:**
- After `gittorrent maintainer remove <identity>`, that person's pushes are refused. If the removed identity is the test peer's, and it still publishes a state with a higher sequence number, nodes that have seen the removal keep the official one.
- A node that hasn't seen the removal yet may accept that state. Once it learns of the removal, `git fetch` moves `origin/main` back to the valid one.
- Official history published before the removal stays available: a fresh clone still has the commits that person published earlier.
- Only the founder can remove a maintainer, and the founder can't be removed.

### US-33: Resolve simultaneous pushes

As a maintainer, I want every node to choose the same winner and tell the loser to fetch and push again, so that official history never splits.

**AC:**
- Two maintainers each push a different commit while all other nodes are stopped, so each node sees its own state first. Once every node is running again, `gittorrent status` shows the same official state on all of them, and `git ls-remote origin` prints the same hashes.
- The losing maintainer is told that their push was not accepted and to fetch and push again: by the push itself if the conflict is known by then, otherwise by `gittorrent status` and the next `git fetch` or `git push`.
- The losing maintainer's local commits are kept, and pushing succeeds after they fetch and merge.

## Milestone 6: Find repos by ID alone

The repo ID is looked up in a DHT: a shared directory spread across the nodes themselves, with no central server. The test nodes use only each other as starting addresses, never the ones that ship with the program.

### US-36: Clone from a bare repo ID

As a reader, I want to find peers' onion addresses through a DHT using only the repo ID, so that a repo stays reachable after its original peers disappear.

**AC:**
- `scripts/dev-net.sh start --dht 20` starts 20 extra DHT nodes besides alice, bob and carol. `gittorrent status` on each of the three shows that it has joined the DHT and how many DHT nodes it knows.
- `git clone gittorrent://<repo-id>` works after every peer in the original URL is offline, as long as another peer is seeding. The progress shows more than one lookup step.
- With the full URL, `git clone 'gittorrent://<repo-id>?peer=<onion>'` does the same when every peer in it is offline: it says that it couldn't reach them, then looks up the repo by its ID alone. The clone works as long as another peer is seeding. `git fetch` in a repo whose `origin` is such a URL does the same.
- It also works on a brand-new node. `gittorrent config` lists the starting addresses and can change them. Before release, this passes once on another internet connection with the addresses that ship with the program.
- With every starting node stopped, a node that joined earlier can still clone by repo ID. A brand-new node gets a clear error that says how to change the starting addresses.
- After a node unseeds a repo or stops for good, its entry expires, and the test peer no longer gets it from a lookup. `scripts/dev-net.sh start --fast --dht 20` shortens the wait.
- If nobody is seeding the repo, the clone ends with a clear error and leaves no folder behind.

### US-46: Resist bad DHT nodes

As a reader, I want lookups to survive DHT nodes that lie or flood, so that nobody can give me a forged repo or easily hide a real one.

**AC:**
- When the test peer, acting as a DHT node, sends an entry with an IP address, `gittorrent status` shows that it was refused, and `scripts/dev-net.sh traffic` shows no connection to that address.
- When the test peer leads a lookup to a node with forged repo content, the clone gets the official commits from another peer or ends with a clear error.
- When the test peer answers lookups with false addresses or none at all, a clone by repo ID still finds the real peer through other DHT nodes.
- When the test peer announces thousands of false entries, `gittorrent status` on other nodes shows that the space used for DHT entries stays under its limit, which is 10 MB by default.
- `scripts/dht-tests.sh` runs 100 nodes on one computer without Tor, while a quarter of them leave and others misbehave. It prints how many lookups succeeded, and fails if fewer than 95 in 100 did.

### US-47: Keep DHT use unlinkable

As a reader, I want announcements and lookups kept separate for each repo, so that DHT nodes can't link the repos I use to each other, to my identity or to my IP address.

**AC:**
- One node seeds two repos by different founders. The test peer, acting as a DHT node, sees them announced with no shared address or identity, at different random times.
- `gittorrent status --verbose` on that node shows a separate Tor circuit for each repo's announcements and lookups.
- `gittorrent status --verbose` also shows the node's own DHT address, which differs from all its repo addresses. No announcement that the test peer saves contains it.
- When another node looks up a repo, what the test peer saves contains none of that node's onion addresses, nickname or fingerprint.
- During lookups and announcements, `scripts/dev-net.sh traffic` shows only TCP connections to known Tor relays. With Tor blocked, a clone by repo ID ends with a clear error and makes no direct connection.

## Milestone 7: First release

### US-34: Understand the limits

As a new user, I want a README and threat model that state what is and isn't protected, so that I can judge the risk before relying on it.

**AC:**
- The README says what is protected and what isn't, links to the threat model and doesn't promise absolute anonymity.
- It says that Arti is younger than C Tor and that all contributions under one identity are publicly linked.
- The threat model covers writing style, identifying file contents, observers who can match Tor traffic or online times, and seized computers. It also covers what a URL gives away: its first address usually belongs to whoever shared it, and anyone can see when that node is online. It says that the time of a push to an official branch isn't hidden, which matters most for maintainers whose address isn't in the URL. It says that DHT nodes can see which repo IDs are announced and looked up, but not by whom.
- Following the README on a clean Linux computer is enough to install GitTorrent and clone a repo, both from a full URL and from a bare repo ID.

### US-35: Verify the protocol

As a security reviewer, I want a written protocol specification and leak tests I can rerun, so that I can check the anonymity claims independently.

**AC:**
- `docs/protocol.md` describes every kind of record and message that the test peer prints, with the order, size and meaning of each field, and gives the signature and selection rules.
- It has a worked example of each record. `b3sum` on the example genesis record prints the example repo ID, and `openssl` accepts the example signatures.
- `scripts/tor-tests.sh` runs the hostless, linkability, identity leak and network leak tests over real Tor, and prints pass or fail for each.
- The identity leak test lists the distinctive name, email, hostname, timezone and signing key it searched for, and finds none of them in published objects, records or messages. `scripts/tor-tests.sh --self-test` finds copies planted on purpose.
- Before release, the hostless test passes once with a node on another internet connection.
