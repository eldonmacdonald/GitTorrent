# Testing GitTorrent by hand

These steps check every acceptance criterion in [USER_STORIES.md](../USER_STORIES.md) without reading or changing the code. Run all commands from the project folder.

## Setup

GitTorrent runs on Linux. On Ubuntu:

1. Install git and a C compiler: `sudo apt install git build-essential`
2. Install Rust 1.92 or newer, following <https://rustup.rs>.
3. Install the lint tool: `rustup component add clippy`
4. Install the vulnerability checker: `cargo install cargo-audit --locked`
5. Install what the test nodes need: `sudo apt install passt nftables tcpdump curl git-lfs`

Build GitTorrent, and let this terminal find the program:

```
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

`gittorrent --version` then prints `gittorrent 0.1.0`.

The steps give every made-up identity the passphrase `secret`. Type it whenever a command asks `Passphrase of your GitTorrent identity:`, which `gittorrent init` and `git push` do if nobody has entered it in the last 15 minutes. The expected output leaves this question out.

`gittorrent init` also asks how to share the history that a repo already has, which US-24 tests. Everywhere else, `echo publish |` answers that the history is shared as it is. The expected output starts after that question too.

The checks need an internet connection that allows Tor, because some tests start nodes that use the real Tor network. `cargo audit` also downloads the current list of known vulnerabilities.

## US-42: Check every change automatically

### One command runs every check

```
scripts/check.sh; echo $?
```

Expected:

```
pass  tests
pass  lint
pass  no direct connections or hostname lookups
pass  no known vulnerabilities
pass  no test code in the release build
Ignored vulnerabilities:
  RUSTSEC-2023-0071: leaks private RSA keys. Arti only checks relays' signatures with rsa, which takes no private key, and can't use the fixed 0.10 yet
  RUSTSEC-2026-0387: crypto-bigint 0.5 is listed in Cargo.lock for features that are off, but never compiled: `cargo tree --workspace --all-features --target all -i crypto-bigint@0.5.5` finds no use
All checks passed.
0
```

Every run takes several minutes, because some tests use the real Tor network. The first takes longer, because it builds Tor's libraries.

Now add a test that fails, and run the checks again:

```
echo '#[test] fn broken() { panic!(); }' >> crates/net/src/lib.rs
scripts/check.sh; echo $?
```

Expected: the output of the failed test, then `FAIL  tests`. The other checks still run and pass. The last two lines are `Some checks FAILED.` and `1`.

Remove the test, which is the last line of the file:

```
sed -i '$d' crates/net/src/lib.rs
```

### Each check catches a planted mistake

This also covers direct connections, hostname lookups and test code in a release build.

```
git status --short > /tmp/before
scripts/check.sh --self-test; echo $?
git status --short | diff /tmp/before - && echo unchanged
```

Expected:

```
Planting mistakes in a temporary copy of the project...
caught      a failing test
caught      a lint warning
caught      a crate with a known vulnerability
caught      a vulnerability ignored without a reason
caught      a direct connection
caught      a direct connection with the lint turned off
caught      a hostname lookup
caught      the test transport in a release build
caught      a test-only feature in a release build
caught      the test peer in a release build
caught      a direct connection in the DHT experiment
caught      the DHT experiment in a release build
caught      shortened waiting times in a release build
Every planted mistake was caught.
0
unchanged
```

### A missing tool is reported

Hide `cargo-audit`, run the checks, then put it back:

```
mv ~/.cargo/bin/cargo-audit ~/.cargo/bin/hidden-audit
scripts/check.sh; echo $?
mv ~/.cargo/bin/hidden-audit ~/.cargo/bin/cargo-audit
```

Expected:

```
Missing tool: cargo audit. To install it: cargo install cargo-audit --locked
1
```

### Ignored vulnerabilities need a reason

Ignore a vulnerability without giving a reason:

```
sed -i 's/^ignore = \[$/&\n    "RUSTSEC-2021-0003",/' .cargo/audit.toml
scripts/check.sh; echo $?
```

Expected: a line containing `ignored without a reason` and `RUSTSEC-2021-0003`, then `FAIL  no known vulnerabilities`. The last line is `1`.

Add a reason:

```
sed -i 's/"RUSTSEC-2021-0003",/& # only a test/' .cargo/audit.toml
scripts/check.sh; echo $?
```

Expected: every check passes, and the list of ignored vulnerabilities now contains this line:

```
  RUSTSEC-2021-0003: only a test
```

Remove the entry:

```
sed -i '/RUSTSEC-2021-0003/d' .cargo/audit.toml
```

## US-01: Create an identity

Use only made-up identities. These steps use two throwaway data folders as nodes A and B, which keeps them away from any identity of your own. Start with:

```
export GITTORRENT_HOME=/tmp/gittorrent-a
```

### Before an identity exists

```
gittorrent identity show; echo $?
```

Expected:

```
error: there is no identity yet. To create one, run: gittorrent identity create
1
```

### Nicknames that break the rules are refused

Run `gittorrent identity create; echo $?` once for each row, and type the nickname when asked. Each time, expect the reason and then `1`.

| Type this | Reason |
|---|---|
| nothing, just press Enter | `a nickname needs at least 1 character` |
| `abcdefghijklmnopqrstuvwxyz1234567` (33 characters) | `a nickname can have at most 32 characters, and this one has 33` |
| `bob@home` | `a nickname can't contain '@'`, then the characters that are allowed |
| `böb` | `a nickname can't contain 'ö'`, then the characters that are allowed |
| `_bob` | `a nickname must start and end with a letter or number` |
| `bob` followed by a space | `a nickname must start and end with a letter or number` |

US-06 covers the passphrase.

Afterwards, `gittorrent identity show` still says that there is no identity.

### Create and show an identity

```
gittorrent identity create; echo $?
```

Type `Alice B-c_d.9`, which uses every kind of character allowed, then `secret` twice. Then just press Enter, because US-25 covers the backup. Expected, with a different fingerprint:

```
Choose a nickname that you don't use anywhere else. Reusing one can link
your work here to your other accounts. You can't change it later.
Nickname: Alice B-c_d.9
Choose a passphrase. Without it, nobody who gets your files can act as you.
If you forget it, there is no way to recover your identity, even with a backup.
Passphrase: 
The same passphrase again: 
Created your identity.
Nickname:    Alice B-c_d.9
Fingerprint: 5sns6namqtxilhqszlasdviclonhmpacqz3ofocihanqecacamqa
Make a backup now. If you lose this computer or its files, your key can't be
recovered without one. The backup is encrypted with your passphrase.
File for the backup, or just press Enter to skip this: 
There is no backup yet. To make one, run: gittorrent identity export <file>
0
```

`gittorrent identity show` then prints the same nickname and fingerprint.

### Creating again changes nothing

```
gittorrent identity create; echo $?
gittorrent identity show
```

Expected: `create` doesn't ask for a nickname. It prints the existing identity, then `error: an identity already exists, so nothing was changed` and `1`. `show` prints the same fingerprint as before.

### The same nickname on another node

```
GITTORRENT_HOME=/tmp/gittorrent-b gittorrent identity create
```

Type `Alice B-c_d.9` and `secret` twice again, and press Enter to skip the backup. Expected: the nickname is the same as on A, but the fingerprint is different.

### Clean up

```
rm -r /tmp/gittorrent-a /tmp/gittorrent-b
unset GITTORRENT_HOME
```

## US-02: Share a repo

These steps check what `init` does on this computer, with a throwaway data folder and throwaway repos. US-27 checks that others can reach them. `init` connects to Tor, so it needs an internet connection. It also starts a daemon, which keeps running until the clean-up below.

```
project=$PWD
export GITTORRENT_HOME=/tmp/gittorrent-a
mkdir /tmp/gittorrent-repos
git init -b main /tmp/gittorrent-repos/one
cd /tmp/gittorrent-repos/one
git commit --allow-empty -m first
git tag v1
```

### Without an identity

```
gittorrent init; echo $?
```

Expected:

```
error: there is no identity yet. To create one, run: gittorrent identity create
1
```

Create one:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
```

### Repos that can't be shared

Outside a git repo:

```
cd /tmp/gittorrent-repos
gittorrent init; echo $?
```

Expected:

```
error: this folder isn't in a git repo. Go to the repo's folder, or create a repo with: git init
1
```

Before the first commit:

```
git init -b main empty
cd empty
gittorrent init; echo $?
```

Expected:

```
error: the branch 'main' has no commits yet. Make a commit first
1
```

With no branch checked out:

```
cd ../one
git switch --detach
gittorrent init; echo $?
git switch main
```

Expected:

```
error: no branch is checked out. Switch to the branch to share, such as with: git switch main
1
```

In a shallow clone:

```
cd ..
git -C one commit --allow-empty -m second
git clone --depth 1 file:///tmp/gittorrent-repos/one shallow
cd shallow
gittorrent init; echo $?
```

Expected:

```
error: this is a shallow clone, so part of its history is missing. To download the rest, run: git fetch --unshallow
1
```

### Share the current branch

Add a branch with its own tag, which shouldn't be shared, then share `main`:

```
cd ../one
git switch -c side
git commit --allow-empty -m third
git tag v2
git switch main
echo publish | gittorrent init; echo $?
git remote -v
```

Expected, with a different ID and onion address in the URL, and with your fingerprint. `main` and `v1` are listed, but not `side` and `v2`:

```
Preparing it for others to download. This takes a while if it is large...
Shared this repo:
  branch main
  tag    v1
URL: gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion
To clone it, run: git clone 'gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion' repo-4301de13
Added the URL as the remote 'origin'.
New commits here are by Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid>, without a time or signature.
Connecting to Tor, so that others can reach it. This can take a minute...
Others can reach it now, whenever this computer is on and connected.
0
origin	gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion (fetch)
origin	gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion (push)
```

### Sharing again changes nothing

```
gittorrent init --all; echo $?
```

Expected: the same list, URL and clone command as before, and `0`. The first line is `This repo is already shared, so nothing was changed. It shares:`, and nothing is prepared again.

### Share every branch in a repo that has an origin

```
cd ..
git clone one two
cd two
git remote set-url origin https://example.com/two
git branch other
echo publish | gittorrent init --all; echo $?
git remote -v
```

Expected, with another ID and onion address than the first repo's:

```
Preparing it for others to download. This takes a while if it is large...
Shared this repo:
  branch main
  branch other
  tag    v1
  tag    v2
URL: gittorrent://42022062638d7d525dab5cb600c595aaa3479eb2107862ff1d35a08e55f2cff1?peer=lr6456xxc3uunuek4ab4ntbzmvz2jilrqgdjdrjgh43aizamk4rccaid.onion
To clone it, run: git clone 'gittorrent://42022062638d7d525dab5cb600c595aaa3479eb2107862ff1d35a08e55f2cff1?peer=lr6456xxc3uunuek4ab4ntbzmvz2jilrqgdjdrjgh43aizamk4rccaid.onion' repo-42022062
This repo already has a remote named 'origin', which wasn't changed.
Added the URL as the remote 'gittorrent'.
New commits here are by Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid>, without a time or signature.
Connecting to Tor, so that others can reach it. This can take a minute...
Others can reach it now, whenever this computer is on and connected.
0
gittorrent	gittorrent://42022062638d7d525dab5cb600c595aaa3479eb2107862ff1d35a08e55f2cff1?peer=lr6456xxc3uunuek4ab4ntbzmvz2jilrqgdjdrjgh43aizamk4rccaid.onion (fetch)
gittorrent	gittorrent://42022062638d7d525dab5cb600c595aaa3479eb2107862ff1d35a08e55f2cff1?peer=lr6456xxc3uunuek4ab4ntbzmvz2jilrqgdjdrjgh43aizamk4rccaid.onion (push)
origin	https://example.com/two (fetch)
origin	https://example.com/two (push)
```

### Clean up

```
cd "$project"
kill "$(cat /tmp/gittorrent-a/daemon/pid)"
rm -rf /tmp/gittorrent-a /tmp/gittorrent-repos
unset GITTORRENT_HOME
```

## US-43: Run several nodes on one computer

`scripts/dev-net.sh` keeps the nodes' files in `/tmp/gittorrent-dev-net`. It needs no root. To see all of its commands, run it without any.

The same criteria, and those of US-27, US-03 and US-44, are also tested automatically. Those tests start nodes of their own and use the internet and the real Tor network, which takes about 4 minutes. `scripts/check.sh` includes them. To run only them: `cargo test --test dev_net`.

### Start the nodes

First note what your own setup looks like, to compare with later:

```
gittorrent identity show > /tmp/before 2>&1
git config --global --list >> /tmp/before
```

Then:

```
scripts/dev-net.sh start
```

Expected, after cargo's output:

```
alice started, with the IP address 10.77.0.11
bob started, with the IP address 10.77.0.12
carol started, with the IP address 10.77.0.13
```

### Each node has its own files and settings

```
scripts/dev-net.sh shell bob
```

The prompt changes to `bob:~$`. In bob's terminal:

```
echo ~
git config --global --list
git config --global user.name Robert
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
gittorrent identity show
ip -brief -4 address show eth0
exit
```

Expected: the home folder is `/tmp/gittorrent-dev-net/bob/home`. The git settings are only `user.name=bob`, `user.email=bob@example.com` and `init.defaultbranch=main`. The identity is created, and the IP address is `10.77.0.12`.

Open a terminal as alice with `scripts/dev-net.sh shell alice`, and in it:

```
git config --global --list
gittorrent identity show
ip -brief -4 address show eth0
exit
```

Expected: `user.name=alice`, `user.email=alice@example.com`, `error: there is no identity yet. To create one, run: gittorrent identity create`, and `10.77.0.11`.

### Your own setup hasn't changed

In a normal terminal:

```
gittorrent identity show > /tmp/after 2>&1
git config --global --list >> /tmp/after
diff /tmp/before /tmp/after && echo same
```

Expected: `same`.

### Nodes reach the internet but not each other

`shell` also runs the commands it gets as input:

```
echo 'ping -c 2 1.1.1.1; ping -c 2 10.77.0.11; ping -c 2 10.77.0.13' | scripts/dev-net.sh shell bob
```

Expected: `2 received` for `1.1.1.1`, and `0 received` for alice's and carol's addresses.

### Cut a node's internet connection

```
scripts/dev-net.sh offline bob
echo 'ping -c 2 -W 2 1.1.1.1' | scripts/dev-net.sh shell bob
echo 'ping -c 2 -W 2 1.1.1.1' | scripts/dev-net.sh shell alice
scripts/dev-net.sh online bob
echo 'ping -c 2 -W 2 1.1.1.1' | scripts/dev-net.sh shell bob
```

Expected: `0 received` for bob while offline, `2 received` for alice, then `2 received` for bob.

### Block only Tor

`217.196.147.77` is one of the few relays that run the Tor network's directory, so it rarely changes. If it is ever replaced, use another address and port from `/tmp/gittorrent-dev-net/relays`, which `block-tor` downloads.

```
cat > /tmp/reach <<'EOF'
timeout 5 bash -c '</dev/tcp/217.196.147.77/443' && echo relay: yes || echo relay: no
curl -s -o /dev/null -m 10 https://github.com && echo website: yes || echo website: no
EOF
scripts/dev-net.sh shell bob < /tmp/reach
scripts/dev-net.sh block-tor bob
scripts/dev-net.sh shell bob < /tmp/reach
scripts/dev-net.sh unblock-tor bob
scripts/dev-net.sh shell bob < /tmp/reach
```

Expected, with a similar number of relays:

```
relay: yes
website: yes
bob can't reach 10545 known Tor relays
relay: no
website: yes
bob can reach Tor relays again
relay: yes
website: yes
```

### List what a node contacted

```
scripts/dev-net.sh traffic bob
```

Expected: a list that starts like this, with other times:

```
Time                 Protocol  Tor relay  Address
2026-12-29 19:18:11  ICMP      no         1.1.1.1
2026-12-29 19:18:12  ICMP      no         10.77.0.11
2026-12-29 19:18:24  ICMP      no         10.77.0.13
```

Two more pings to `1.1.1.1` follow. Then `217.196.147.77:443` is listed three times, as `TCP` with `yes`. After each of those comes a visit to the website: hostname lookups, listed as `UDP` to `10.77.0.1:53 (DNS)`, then the website's addresses, as `TCP` with `no`.

How to read the list:

- It includes attempts that were blocked, such as the ones while bob was offline. An attempt that is repeated because nothing answered is listed once.
- Nodes have no IPv6 internet, but attempts to use it are listed. curl makes them for websites that have an IPv6 address.
- `yes` means that both the address and the port are a known relay's: one that was part of the Tor network in the last week, or one of about 200 that Arti, the Tor library, contacts first. Some of those have left the network since, so connections to them fail.
- The list starts again each time the node starts.

### Stop the nodes

Open a terminal as bob with `scripts/dev-net.sh shell bob`, and leave it open. In another terminal:

```
scripts/dev-net.sh stop
scripts/dev-net.sh shell bob; echo $?
```

Expected: bob's terminal says `bob was stopped` and returns to your own prompt. The other one prints:

```
alice stopped
bob stopped
carol stopped
error: bob isn't running. To start it, run: scripts/dev-net.sh start
1
```

### Starting again keeps their files

```
scripts/dev-net.sh start
echo 'gittorrent identity show' | scripts/dev-net.sh shell bob
```

Expected: bob's identity, with the same fingerprint as before.

### Clean up

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net /tmp/before /tmp/after /tmp/reach
```

## US-27: Host from an onion address

These steps use alice and bob from US-43, who can reach each other only through Tor. The tests from US-43 also cover them. Start with:

```
scripts/dev-net.sh start
```

### Share two repos

```
scripts/dev-net.sh shell alice
```

In alice's terminal:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
for repo in one two; do
    git init $repo
    git -C $repo commit --allow-empty -m "first in $repo"
    (cd $repo && echo publish | gittorrent init)
done
git -C one rev-parse main
```

Leave it open. Expected for each repo, with other IDs and addresses:

```
Preparing it for others to download. This takes a while if it is large...
Shared this repo:
  branch main
URL: gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion
To clone it, run: git clone 'gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion' repo-4301de13
Added the URL as the remote 'origin'.
New commits here are by Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid>, without a time or signature.
Connecting to Tor, so that others can reach it. This can take a minute...
Others can reach it now, whenever this computer is on and connected.
```

- The two URLs have different onion addresses after `?peer=`. Each has 56 characters before `.onion`.
- In the clone command, the URL is in quotes, and a folder name follows it. US-03 covers cloning itself.
- The last line is the hash of the commit in `one`.

### List a repo from another node

In another terminal, open one as bob with `scripts/dev-net.sh shell bob`. There, with the URL of `one` in quotes:

```
git ls-remote '<url>'; echo $?
```

Expected, within about a minute: the hash that alice's terminal shows, for `HEAD` and for `refs/heads/main`, then `0`.

```
Connecting through Tor. This can take a minute...
ebb2bbc35a18db04a7b212518451eb8fb640f892	HEAD
ebb2bbc35a18db04a7b212518451eb8fb640f892	refs/heads/main
0
```

The URL of `two` shows the hash of its own commit.

### Stop only alice

In a normal terminal:

```
scripts/dev-net.sh stop alice
```

Expected: only `alice stopped`. Alice's terminal says `alice was stopped` and returns to your own prompt, but bob's stays open. There, run the same `git ls-remote` for `one` again. Expected, within 3 minutes:

```
Connecting through Tor. This can take a minute...
error: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later
128
```

### Start alice again

```
scripts/dev-net.sh start alice
```

Then run the same `git ls-remote` in bob's terminal again. Expected: the same hashes as the first time. Nothing has to be run as alice first.

```
echo 'cd one; gittorrent init' | scripts/dev-net.sh shell alice
```

Expected: `This repo is already shared, so nothing was changed. It shares:`, then the same URL as before.

### Check that only Tor was used

```
scripts/dev-net.sh traffic alice
scripts/dev-net.sh traffic bob
```

Expected: every line has `TCP` as the protocol and `yes` under `Tor relay`. This prints any other line:

```
for node in alice bob; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Block Tor

```
scripts/dev-net.sh block-tor bob
echo "time git ls-remote '<url>'" | scripts/dev-net.sh shell bob
scripts/dev-net.sh unblock-tor bob
```

Expected: an error within 3 minutes. `couldn't reach anyone who shares this repo` appears if bob was connected to Tor before, and `can't connect to the Tor network` if not. The last check above still prints nothing.

### Clean up

Close bob's terminal, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-03: Clone a repo

These steps use all three nodes from US-43. The tests from US-43 also cover most of them. Start with:

```
scripts/dev-net.sh start
```

### Share a repo to clone

Open a terminal as alice with `scripts/dev-net.sh shell alice`. In it:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo hello > greeting
git add greeting
git commit -m first
git tag v1
git switch -c side
head -c 3000000 /dev/urandom > noise
git add noise
git commit -m second
git tag -a v2 -m "second version"
echo publish | gittorrent init --all
git log --oneline
```

Leave it open. `init` lists the branches `main` and `side`, and the tags `v1` and `v2`. The branch that is checked out is `side`, not `main`.

### Clone it without an identity or a daemon

In another terminal, open one as bob with `scripts/dev-net.sh shell bob`. There, stop bob's daemon and check that he has no identity:

```
kill $(cat ~/.local/share/gittorrent/daemon/pid)
sleep 1
pgrep gittorrent
gittorrent identity show
```

Expected: `pgrep` prints nothing, and `show` prints `error: there is no identity yet. To create one, run: gittorrent identity create`.

Then clone, with the URL that alice's terminal shows, in quotes:

```
git clone '<url>' copy; echo $?
```

Expected, usually within two minutes. The third line counts up while it downloads:

```
Cloning into 'copy'...
Connecting through Tor. This can take a minute...
Downloading: 100% (12/12 chunks), 3.0 MB, done.
Downloaded 3.0 MB from 1 peer.
New commits here are by anonymous <anonymous@gittorrent.invalid>, without a time or signature. To use a name of your own, run: gittorrent identity create
This computer now shares the repo too, whenever it is on and connected. To see its URL, run: gittorrent status
0
```

`pgrep gittorrent` now prints a number, because `git clone` started the daemon.

### Compare it with the original

In bob's terminal:

```
cd copy
git branch
git branch -r
git tag
git log --oneline
git fsck; echo $?
```

Expected, with the same hashes as in alice's terminal:

```
* side
  origin/HEAD -> origin/side
  origin/main
  origin/side
v1
v2
be73f67 (HEAD -> side, tag: v2, origin/side, origin/HEAD) second
f54f383 (tag: v1, origin/main) first
0
```

### Wrong and incomplete URLs

In bob's terminal, go back with `cd ~`. Then run the clone command twice, with `failed` as the folder:

1. Change one character of the repo ID, which is the part between `gittorrent://` and `?`, to another one from `0` to `9` or `a` to `f`. Expected:

   ```
   Cloning into 'failed'...
   Connecting through Tor. This can take a minute...
   error: couldn't get this repo from a peer: it doesn't have this repo. Check that the URL is complete and correct
   ```

2. Leave out `?peer=` and everything after it. Expected:

   ```
   Cloning into 'failed'...
   Connecting through Tor. This can take a minute...
   error: the URL doesn't say where to find this repo. Ask whoever shared it for the complete URL, which contains '?peer='
   ```

After each, `echo $?` prints `128`, and `ls` doesn't list `failed`.

### The founder's node is stopped, or Tor is blocked

In a normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh block-tor bob
```

Run the clone command with the right URL and the folder `failed` as bob, and also in a new terminal as carol. Expected for both, within 3 minutes:

```
error: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later
```

As before, `echo $?` prints `128`, and `ls` doesn't list `failed`. If bob wasn't connected to Tor before, he sees `can't connect to the Tor network` instead.

### Check that only Tor was used

```
for node in alice bob carol; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals of bob and carol, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-44: Test with a bad peer

These steps use the nodes from US-43. The tests from US-43 also cover most of them. Start with:

```
scripts/dev-net.sh start
```

### Share two repos

Open a terminal as alice with `scripts/dev-net.sh shell alice`. In it:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo hello > greeting
git add greeting
export GIT_AUTHOR_DATE=2026-01-01T00:00:00Z GIT_COMMITTER_DATE=2026-01-01T00:00:00Z
git -c user.name='Made Up' -c user.email=made-up@example.com commit -m first
unset GIT_AUTHOR_DATE GIT_COMMITTER_DATE
echo publish | gittorrent init
cd ~
```

Do the same as bob in another terminal, with `Bob` as the nickname. Leave both open.

The first commit gets a made-up name and time, because `publish` shares earlier commits as they are. GitTorrent itself must hide the name and time of every later commit.

### See everything that the test peer receives

In a normal terminal, with the URL of alice's repo in quotes:

```
scripts/dev-net.sh testpeer '<url>'
```

Expected, usually within two minutes, after cargo's output. IDs, keys and hashes differ:

```
testpeer started, with the IP address 10.77.0.14
Saving everything that it receives in /tmp/gittorrent-dev-net/testpeer/messages/1
Joining the repo through Tor. This can take a minute...
Received 0001-records:
    protocol version: 6
    size: 408 bytes
    genesis record:
        founder: iag7poujtgkam46e62xrbqgq65pz6pssn57uxdkqlejp6g62hhia
        random value: acb72508d26b1608d706fe0f9b10975735894821dc1a63cacf377229ecd025f7
    membership record:
        signature: cd553e373484ebd6772e7457ac4694c7e04cc5993b68dd5efb15377c08cdda1bff6111b6b960f114c67b8f81871aec497c5b7d6222356d479fb47b19f97ce40d
        repo: 7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1
        maintainer: iag7poujtgkam46e62xrbqgq65pz6pssn57uxdkqlejp6g62hhia
    state:
        signature: 6699e6265d7e41c2071a1eb4c802e2c22909a5fd9eb933daeb128ae6b74d00f47a6ed6ae52adeef14654be54ad156e292ca920513e1d3d028d5a68eb0b36d005
        repo: 7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1
        number: 1
        default branch: refs/heads/main
        refs/heads/main: 5eb8c74890ab316fd712334b608029b2a7f1337a
        pack: 5c56d6b9445ae9760846cc16059b9f2276c222569228e9885341dbf9d3a0e99d
Received 0002-peers:
    protocol version: 6
    size: 7 bytes
    It names no other peers.
Received 0003-manifest:
    protocol version: 6
    size: 40 bytes
    pack: 5c56d6b9445ae9760846cc16059b9f2276c222569228e9885341dbf9d3a0e99d
    hash of chunk 1: a6f075dd08d6c83f15f9289be8095ce3eb4c51e7f4be3da61d7340fd6a6b5378
Received 0004-chunk:
    protocol version: 6
    size: 220 bytes
    chunk size: 212 bytes
    chunk hash: a6f075dd08d6c83f15f9289be8095ce3eb4c51e7f4be3da61d7340fd6a6b5378
    The chunk is part of a file with compressed git objects.
Joined it. Waiting until others can reach this peer. This can take a minute...
Ready, and behaving like any other peer.
URL: gittorrent://7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1?peer=ix27bbkymbym7hjmo2ulydwayrr7lq3pdo3lfi5dqxjdjfo2tlf3quyd.onion
To clone from it, run: git clone 'gittorrent://7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1?peer=ix27bbkymbym7hjmo2ulydwayrr7lq3pdo3lfi5dqxjdjfo2tlf3quyd.onion' copy
```

Run that clone command in bob's terminal. Expected: it succeeds, and `git -C copy log --oneline` shows alice's commit. The test peer prints what bob asked for:

```
Received 0005-request-for-records:
    protocol version: 6
    size: 38 bytes
    repo: 7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1
Received 0006-request-for-peers:
    protocol version: 6
    size: 38 bytes
    repo: 7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1
Received 0007-request-for-manifest:
    protocol version: 6
    size: 38 bytes
    pack: 5c56d6b9445ae9760846cc16059b9f2276c222569228e9885341dbf9d3a0e99d
Received 0008-request-for-chunk:
    protocol version: 6
    size: 39 bytes
    pack: 5c56d6b9445ae9760846cc16059b9f2276c222569228e9885341dbf9d3a0e99d
    chunk: 1
Received 0009-request-for-patches:
    protocol version: 6
    size: 38 bytes
    repo: 7defd45c5136cf8bd05c445a72f764ef52d6c41e6be29ad9214bfbab455e43b1
```

When Tor is slow, nodes ask again, so a message can also be there twice. If the test peer keeps running for a few minutes, it also gets an `announcement`, with which bob's node says at which address it shares the repo.

Each message is saved in two files: one ending in `.txt` with what was printed, and one ending in `.bin` with the exact bytes that arrived. In another terminal, with the commit hash that the test peer printed after `refs/heads/main:`:

```
cd /tmp/gittorrent-dev-net/testpeer/messages
ls 1
grep -r '<hash>' .
```

Expected: both files of each message, and a line from `./1/0001-records.txt`.

### Nodes give nothing away about themselves

Stop the test peer with Ctrl+C. In bob's terminal, publish an ordinary commit:

```
cd ~/repo
git commit --allow-empty -m second
git push origin main
cd ~
```

Run the test peer again with the URL of bob's repo, and run the clone command that it prints in alice's terminal. Now both nodes have answered the test peer and asked it for something. Stop it again, then search the exact bytes:

```
cd /tmp/gittorrent-dev-net/testpeer/messages
grep -laE -e 'alice|bob|10\.77\.0\.|[Ll]inux|0\.1\.0' -e "$(hostname)" -e "$(id -un)" */*.bin
LC_ALL=C grep -laP '\x0a\x4d\x00[\x0b\x0c]' */*.bin
head -qn 1 */*.txt | sort -u
```

Expected: only `protocol version: 6`, from the last command. The first one looks for the username, hostname, IP address, operating system and GitTorrent version of the nodes, and for the hostname and username of your computer. The second one looks for the IP addresses in the form of four bytes.

Git compresses what is in commits and files, so those commands can't see it. Unpack all of it, then search that too:

```
git init -q /tmp/objects
for chunk in */[0-9]*[0-9]-chunk.bin; do
    size=$(awk '/^chunk size/ { print $3 }' "${chunk%.bin}.txt")
    tail -c "$size" "$chunk" | git -C /tmp/objects unpack-objects -q
done
git -C /tmp/objects cat-file --batch-all-objects --batch > /tmp/objects/all
grep -aE -e 'alice|bob|10\.77\.0\.|[Ll]inux|0\.1\.0' -e "$(hostname)" -e "$(id -un)" /tmp/objects/all
grep -aE '^(author|committer) ' /tmp/objects/all | sort -u
```

Expected: only four lines, from the last command. Two are by `Made Up`, and two by `Bob` with his fingerprint. Each ends with a time and `+0000`. The time is midnight UTC, so this prints `0` for each of them:

```
grep -aE '^(author|committer) ' /tmp/objects/all | awk '{ print $(NF - 1) % 86400 }'
```

To check that no message contains the clock time, repeat the first exchange. Go back to the project folder and run the test peer with the URL of alice's repo. Bob's node has this repo by now, so it would ask for less. In a new terminal, run the clone command that the test peer prints as carol. Then stop the test peer, and compare every message with those of the first exchange. Announcements are left out, because each one contains the address of the node that sent it:

```
cd /tmp/gittorrent-dev-net/testpeer/messages
for run in 1 3; do ls $run/*.bin | grep -v announcement | xargs sha256sum | cut -c 1-64 | sort -u > /tmp/run-$run; done
diff /tmp/run-1 /tmp/run-3 && echo same
```

Expected: `same`. If a message contained the time, it would differ.

### List the kinds of misbehaviour

From the project folder:

```
scripts/dev-net.sh testpeer --list
```

Expected:

```
Name                Story  What it sends
changed-genesis     US-44  a genesis record with another founder
changed-membership  US-44  a membership record with one more maintainer
changed-state       US-44  a state with another commit on the default branch
changed-manifest    US-44  a manifest with another hash for the last chunk
changed-chunk       US-44  a last chunk with one changed byte
forged-state        US-04  a newer state signed by someone else
ip-address-peer     US-09  a list of other peers with an IP address in it
corrupted-chunks    US-11  only chunks with one changed byte
oversized-manifest  US-11  a manifest over the size limit
oversized-chunk     US-11  a chunk over the size limit
old-state           US-12  the state from when it started, even if it is old
changed-patch       US-14  a patch with another title than its author signed
revealing-patch     US-14  a patch that shows a name, email and exact time
confusing-patch     US-15  control characters in a nickname and title
kept-offers         US-29  nothing of the updates and patches that it was given
```

### Clones from a misbehaving peer fail

By now, bob's node has alice's repo, so it wouldn't download a manifest or chunk again. As alice, share a repo that nobody else has:

```
git init ~/other
cd ~/other
git commit --allow-empty -m first
echo publish | gittorrent init
```

Do this once for each name in the table. The other kinds of misbehaviour are tested in US-09, US-11, US-12, US-14 and US-15. Run the test peer with the URL of that repo:

```
scripts/dev-net.sh testpeer --misbehave <name> '<url>'
```

Once it prints `Ready, and misbehaving as requested.`, run the clone command that it prints in bob's terminal, with the folder `failed`. Then stop the test peer.

| Name | The test peer prints a line starting with | Bob's error ends with |
|---|---|---|
| `changed-genesis` | `Sending a changed genesis record: the founder is` | `the genesis record doesn't match the repo ID` |
| `changed-membership` | `Sending a changed membership record:` | `the membership record isn't a valid one signed by the repo's founder` |
| `changed-state` | `Sending a changed state: refs/heads/main is at` | `the state isn't a valid one signed by a maintainer of the repo` |
| `changed-manifest` | `Sending a changed manifest: the hash of chunk 1 is` | `a manifest doesn't match the repo's state` |
| `changed-chunk` | `Sending a changed chunk: the last byte of chunk 1 of 1 is` | `a chunk doesn't match its manifest` |
| `forged-state` | `Sending a forged state: number 2, where refs/heads/main is at` | `the state isn't a valid one signed by a maintainer of the repo` |

Each time, bob's error starts with `error: couldn't get this repo from a peer:`. Right afterwards, `echo $?` prints `128`, and `ls` doesn't list `failed`.

### It contacts only the test nodes

After one of the runs above:

```
for node in alice bob testpeer; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing, because all of them used only Tor.

Now give the test peer an onion address that isn't one of the nodes'. This one belongs to the Tor Project's website:

```
scripts/dev-net.sh testpeer "gittorrent://$(printf 'ab%.0s' {1..32})?peer=2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion"; echo $?
scripts/dev-net.sh traffic testpeer
```

Expected, after cargo's output:

```
testpeer started, with the IP address 10.77.0.14
error: refusing to contact 2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion, because no node that scripts/dev-net.sh is running shares this repo there
1
testpeer has contacted nothing since it started
```

### Clean up

Close the terminals of alice, bob and carol, then:

```
scripts/dev-net.sh stop
rm -rf /tmp/gittorrent-dev-net /tmp/objects /tmp/run-1 /tmp/run-3
```

## US-13: See node status

These steps use the nodes from US-43. Nodes from before this story can't be used any more, because the official state now has a number: if `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. The tests from US-43 also cover most of these steps. Start with:

```
scripts/dev-net.sh start
```

Open a terminal as alice with `scripts/dev-net.sh shell alice`, and one as bob in the same way. Leave both open.

### Before there is a repo

As alice:

```
gittorrent status
```

Expected:

```
Daemon: running
Tor:    not connected, because there is no repo to serve or to get yet

This node has no repos yet. To share one, run gittorrent init in it. To get one, run git clone with its URL.

Recent problems: none
```

### The founder's repo

As alice, share a repo that takes a while to download:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
head -c 6000000 /dev/urandom > noise
git add noise
git commit -m first
echo publish | gittorrent init
gittorrent status
```

Expected at the end, with the fingerprint that `identity create` printed and the URL that `init` printed:

```
Daemon: running
Tor:    connected

Repo 959dcc2edfba043e2f39953c0a8b2f26f1f5eab970de24be02c2798818bb96f4
  Founder:         rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq
  Official state:  number 1, signed by rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq
  Last sync:       not needed, because this node publishes the repo
  Stored patches:  0
  Connected peers: 0
  URL: gittorrent://959dcc2edfba043e2f39953c0a8b2f26f1f5eab970de24be02c2798818bb96f4?peer=m66fbbfuryywbnxtd2zpv3bmeuwgvg3snvksqiwmzlrl3ywfbmff6mqd.onion
  Note: This URL includes this node's address. Sharing it can link you to that address.

Recent problems: none
```

There can be `1` connected peer for a moment, because the node also connects to its own address to check that it works.

### Connected peers

As bob, clone it:

```
git clone '<url>' copy
```

While it shows `Downloading`, run this as alice:

```
gittorrent status --verbose
```

Expected, among the rest. Times are in UTC. There can be more circuits, such as those with which alice's node checked its own address or looked for peers:

```
  Connected peers: 1
  Peers:
    unknown address  connected to this node. Tor doesn't tell where from
```

```
  Tor circuits in the last hour:
    4.14  answering a peer, opened 2026-12-30 02:52:40 UTC, last used 2026-12-30 02:52:41 UTC
    3.8  answering a peer, opened 2026-12-30 02:52:46 UTC, in use
```

Nobody can see who connects to an onion address, so only the node that opened a connection knows the other one's address.

### The reader's repo

Once the clone has finished, as bob:

```
gittorrent status --verbose
```

Expected:

```
Daemon: running
Tor:    connected

Repo 959dcc2edfba043e2f39953c0a8b2f26f1f5eab970de24be02c2798818bb96f4
  Founder:         rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq
  Official state:  number 1, signed by rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq
  Last sync:       none since the daemon started
  Next sync:       2026-12-30 03:21:17 UTC
  New commits:     none
  Stored patches:  0
  Connected peers: 0
  Peers:
    m66fbbfuryywbnxtd2zpv3bmeuwgvg3snvksqiwmzlrl3ywfbmff6mqd.onion  not connected now
  URL: gittorrent://959dcc2edfba043e2f39953c0a8b2f26f1f5eab970de24be02c2798818bb96f4?peer=pufjscr6f6o3rrdtmlhtnbpaapokywqs7kxh6nqkhfhdgk6rxxpwsdqd.onion
  Note: This URL includes this node's address. Sharing it can link you to that address.
  Tor circuits in the last hour:
    2.4  getting the official state, opened 2026-12-30 02:52:40 UTC, last used 2026-12-30 02:52:41 UTC
    2.3  downloading, opened 2026-12-30 02:52:46 UTC, last used 2026-12-30 02:54:05 UTC
    2.5  getting patches, opened 2026-12-30 02:54:06 UTC, last used 2026-12-30 02:54:07 UTC

This lists the circuits that connect this node to others. Tor also opens some of its own, such as to look up addresses.

Recent problems: none
```

The repo ID and the fingerprints are the same as on alice's node. The URL has another address, because bob's node shares the repo too. The address under `Peers:` is the one in alice's URL. There can be more circuits, such as those for `finding more peers`, or those of others who connect to bob's node. `gittorrent status` without `--verbose` leaves out the peers and the circuits. More than an hour later, `--verbose` no longer lists these circuits.

To check that the URL works, open a terminal as carol and run `git ls-remote '<url>'` with the one that bob's `status` shows.

### A rejected state

In a normal terminal, run the test peer:

```
scripts/dev-net.sh testpeer --misbehave changed-state '<url>'
```

Once it is ready, run the clone command that it prints as bob, with the folder `failed`. The clone ends with an error. Then, as bob:

```
gittorrent status
```

Expected: the repo is shown as before, with state number 1. At the end, with the test peer's address:

```
Recent problems:
  2026-12-30 02:56:04 UTC  repo 959dcc2edfba043e2f39953c0a8b2f26f1f5eab970de24be02c2798818bb96f4: dropped the peer ohap7cj5cyajqhb5ar2mo5egp2shy7xvdbzssaa2picukzxpama2usad.onion: the state isn't a valid one signed by a maintainer of the repo
```

Stop the test peer with Ctrl+C.

### The daemon is stopped

As bob:

```
kill $(cat ~/.local/share/gittorrent/daemon/pid)
sleep 1
gittorrent status
pgrep gittorrent; echo $?
```

Expected: `status` starts and ends with the lines below, and still shows the repo in between. `pgrep` prints nothing, so `status` didn't start the daemon.

```
Daemon: not running. Commands that need it start it, such as: git fetch
Tor:    not connected, because the daemon isn't running
```

```
Recent problems: none known, because the daemon forgets them when it stops
1
```

### Tor is blocked

In a normal terminal:

```
scripts/dev-net.sh block-tor carol
```

As carol, run `git ls-remote '<url>'`, which ends with an error after about 2.5 minutes. If carol was used before, first run `scripts/dev-net.sh stop carol` and `start carol`, then block Tor and open a new terminal. Then:

```
gittorrent status
```

Expected: this line, and the same reason under `Recent problems:`.

```
Tor:    not connected: can't connect to the Tor network. Check the internet connection, and whether something blocks Tor
```

### The internet connection is lost

In a normal terminal:

```
scripts/dev-net.sh offline alice
```

Expected: as alice, `gittorrent status` now takes about 10 seconds, and prints the same `Tor:` line as in the last step. After `scripts/dev-net.sh online alice`, it prints `Tor:    connected` again, within about two minutes.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-20: Commit safely by default

These steps use alice and bob from US-43. Each has a home folder of their own, so your own git settings aren't touched. Start with:

```
scripts/dev-net.sh start
```

### Global settings that reveal a lot

Open a terminal as alice with `scripts/dev-net.sh shell alice`. Give her a real name, a signing key, and settings that sign everything. Her time zone is India's:

```
export TZ=Asia/Kolkata
ssh-keygen -q -t ed25519 -N '' -C real-key -f ~/key
git config --global user.name 'Real Name'
git config --global user.email real@example.com
git config --global gpg.format ssh
git config --global user.signingKey ~/key
git config --global commit.gpgSign true
git config --global tag.gpgSign true
cp ~/.gitconfig ~/settings-before
```

Then make a repo with a second branch, and look at its newest commit:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
git switch -c side
git commit --allow-empty -m second
git switch main
git cat-file -p side
```

Expected: `Real Name <real@example.com>`, a time that ends in `+0530`, and `gpgsig` with a signature.

### New commits and tags show none of that

As alice, share the repo, then make a commit and a tag:

```
echo publish | gittorrent init --all
git commit --allow-empty -m new
git tag -a v1 -m 'first version'
git cat-file -p HEAD
git cat-file -p v1
cmp ~/.gitconfig ~/settings-before && echo unchanged
```

Expected: `init` prints a line that starts with `New commits here are by Alice <`. The commit and the tag show that name, with your fingerprint, and no `gpgsig` or `BEGIN SSH SIGNATURE`:

```
author Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid> 1798588800 +0000
committer Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid> 1798588800 +0000
```

The tag still has an exact time and time zone, because git has no hook for tags. US-21 and US-22 deal with that. The last line is `unchanged`.

### The name is the same in every repo

As alice, with the URL that `init` printed:

```
git clone '<url>' ~/copy
cd ~/copy
git commit --allow-empty -m new
git log -1 --format='%an <%ae>, %cn <%ce>'
git -C ~/repo log -1 --format='%an <%ae>, %cn <%ce>'
gittorrent identity show
```

Expected: both lines are the same, and contain the nickname and fingerprint that `identity show` prints.

### Commits, amends and merges have no time

As alice:

```
cd ~/repo
echo two > file
echo other > staged
git add staged
git commit -m 'Only file' file
git log -1 --stat --format=fuller
git status --short
```

Expected: both dates are midnight UTC, on the current day in UTC. The message is `Only file`, and only `file` is listed. `git status` still shows `A  staged`.

```
AuthorDate: Wed Dec 30 00:00:00 2026 +0000
Commit:     Alice <rfazbv2o6iw2ks7pejra4gy6zl6il5bdtlbg3tnxhw45nv766gvq@gittorrent.invalid>
CommitDate: Wed Dec 30 00:00:00 2026 +0000
```

The hash that `git commit` printed isn't the one that `git log` shows, because the hook ran in between. Now amend that commit, without what is staged:

```
git commit --amend --only -m 'Better message'
git log -1 --stat --format=fuller
git status --short
```

Expected: midnight UTC again, with the new message and still only `file`. `A  staged` remains.

Then merge, while a change to `file` isn't committed. Git itself refuses to merge while something is staged, so commit that first:

```
git commit -m 'Add staged'
echo three > file
git merge side -m Merged
git log -1 --format=fuller
git status --short
git restore file
```

Expected: midnight UTC, and the message `Merged`. `git status` shows ` M file`.

### Other commits keep their hashes

As alice, move a branch forward to a commit that is already published:

```
git fetch
git switch -c behind origin/main
git merge origin/side
git rev-parse HEAD origin/side side
```

Expected: `git merge` prints `Fast-forward`, and the three hashes are the same.

### Without an identity

Open a terminal as bob with `scripts/dev-net.sh shell bob`. There:

```
git clone '<url>' copy
cd copy
git commit --allow-empty -m before
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
git commit --allow-empty -m after
git log -2 --format='%s: %an <%ae>'
```

Expected, with bob's fingerprint:

```
after: Bob <5sns6namqtxilhqszlasdviclonhmpacqz3ofocihanqecacamqa@gittorrent.invalid>
before: anonymous <anonymous@gittorrent.invalid>
```

### Your own hooks still run

As bob, add a hook to the repo, and then another one to the global settings:

```
printf '#!/bin/sh\necho hook in the repo\n' > .git/hooks/pre-commit
chmod +x .git/hooks/pre-commit
git commit --allow-empty -m one
mkdir ~/hooks
printf '#!/bin/sh\necho global hook\n' > ~/hooks/post-commit
chmod +x ~/hooks/post-commit
git config --global core.hooksPath '~/hooks'
git commit --allow-empty -m two
git log -2 --format=fuller
```

Expected: the first commit prints `hook in the repo`. The second prints `global hook` and not the other one, because git uses the global folder instead of the repo's. Both commits show midnight UTC.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-04: Publish changes

These steps use the nodes from US-43. The tests from US-43 also cover most of them. Start with:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open.

### A repo with a reader

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
cd copy
gittorrent status
```

Expected: `Official state:  number 1, signed by` and alice's fingerprint.

### Push new commits

As alice:

```
echo two > file
git commit -am second
git push origin main
```

Expected, with other hashes:

```
Published the official state number 2.
Others can see when this was published, because changes to official branches and tags are sent at once.
Giving it to others who share this repo. This can take a few minutes...
To gittorrent://…
   3f0c1d2..9b7e4a5  main -> main
Another computer has this update too now, so others can get it even while this one is off.
```

The other computer is bob's. If alice pushed so soon that her node didn't know bob's yet, the last line starts with `Only this computer has this update so far` instead. US-09 tests both.

As carol:

```
git clone '<url>' copy
cd copy
git log --oneline
gittorrent status
```

Expected: `git log` shows both commits, with the hashes that `git log --oneline` shows as alice. `status` shows `number 2`, signed with alice's fingerprint.

### Push a branch and a tag

As alice:

```
git switch -c side
git commit --allow-empty -m 'on side'
git tag v1
git push origin side v1
git rev-parse main side v1
```

As carol:

```
git clone '<url>' ~/second
git -C ~/second rev-parse origin/main origin/side v1
```

Expected: the same three hashes.

### Someone else can't push

As carol, first without and then with an identity:

```
git ls-remote origin
git commit --allow-empty -m mine
git push origin main; echo $?
printf 'Carol\nsecret\nsecret\n' | gittorrent identity create
git push --force origin main; echo $?
git push origin main:mine; echo $?
git ls-remote origin
```

Expected: each push prints this error, followed by git's own `error: failed to push some refs`, and `1`. Both lists are the same.

```
error: you aren't a maintainer of this repo, so you can't change its branches and tags. To propose your commits to the maintainers, push them to refs/patches/new. To share your own version as a new repo, remove this remote, then run: gittorrent init
```

### Forged and altered states are rejected

As bob, run `git ls-remote origin`. Then, in a normal terminal:

```
scripts/dev-net.sh testpeer --misbehave forged-state '<url>'
```

Once it is ready, copy the onion address from the end of the URL that it prints. As bob, add it to the URL of alice's repo, so that bob asks both of them:

```
git remote set-url origin '<url>&peer=<onion>'
git ls-remote origin
gittorrent status
```

Expected: the same hashes as before. The test peer prints a line that starts with `Sending a forged state: number 4, where refs/heads/main is at`. At the end, `status` shows, with the time, the repo ID and the test peer's address:

```
Recent problems:
  2026-12-30 05:12:44 UTC  repo …: dropped the peer ….onion: the state isn't a valid one signed by a maintainer of the repo
```

If the test peer has printed nothing, it was too slow: once alice answered, bob waits only 20 more seconds for it. Then run the last two commands again.

Stop the test peer with Ctrl+C, and do the same with `--misbehave changed-state`. This time, the test peer's line starts with `Sending a changed state: refs/heads/main is at`.

After alice answered, bob's node waits up to 20 seconds for the test peer. If Tor is so slow that the test peer printed nothing, run `git ls-remote origin` again.

### Dropping official commits needs --force

As alice:

```
git switch main
git commit --amend -m 'second, but better'
git push origin main; echo $?
git push --force origin main; echo $?
```

Expected: the first push prints `! [rejected]        main -> main (non-fast-forward)` and `1`. The second prints `(forced update)` and `0`. As carol, `git ls-remote '<url>' main` prints the hash that `git rev-parse main` prints as alice.

A clone that hasn't seen the newest commits can't drop them by accident either. As alice:

```
git clone '<url>' ~/other
git commit --allow-empty -m third
git push origin main
cd ~/other
git commit --allow-empty -m behind
git push origin main; echo $?
```

Expected: the last push prints `! [rejected]        main -> main (fetch first)` and `1`.

### Delete a branch

As alice, still in `~/other`:

```
git push origin --delete side; echo $?
git push origin --delete main; echo $?
git ls-remote origin
```

Expected: the first prints ` - [deleted]         side` and `0`. The second prints the line below and `1`. The list has `main` and `v1`, but not `side`.

```
 ! [remote rejected] main (a clone checks this branch out, so it can't be deleted)
```

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-05: Fetch updates

These steps use alice and bob from US-43. The tests from US-43 also cover most of them. Start with:

```
scripts/dev-net.sh start
```

Open terminals as alice and bob with `scripts/dev-net.sh shell alice` and so on. Leave them open.

### Clone a repo of 20 MB

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
head -c 20000000 /dev/urandom > noise
echo one > file
git add .
git commit -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
cd copy
```

Expected: `Downloaded 20.0 MB from 1 peer.` This can take several minutes.

### Fetch and pull a small change

If bob's node is online, alice's push gives it the change at once, so `git fetch` has nothing left to download. To see the download, cut bob off in a normal terminal:

```
scripts/dev-net.sh offline bob
```

As alice:

```
echo two > file
git commit -am second
git push origin main
git push origin main:side
```

Each push takes a minute or two, because it tries to reach bob. In a normal terminal, run `scripts/dev-net.sh online bob`. As bob:

```
git fetch
git ls-remote origin
git for-each-ref refs/remotes
git log --oneline
```

Expected: `git fetch` prints a line such as `Downloaded 260 bytes from 1 peer.`, far below 1 MB. Then it lists `main -> origin/main` and `[new branch]      side       -> origin/side`. `origin/main` and `origin/side` have the hashes that `git ls-remote` prints for `refs/heads/main` and `refs/heads/side`. `git log` shows only `first`, because a fetch doesn't change the current branch.

Run `scripts/dev-net.sh offline bob` again. As alice, change part of the large file and push that too:

```
printf changed | dd of=noise bs=1 seek=9000000 conv=notrunc
git commit -am third
git push origin main
```

After `scripts/dev-net.sh online bob`, as bob:

```
git pull
git log --oneline
sha256sum noise
```

Expected: again, far less than 1 MB was downloaded. `git log` shows all three commits, and `sha256sum noise` prints the same as alice's. If bob can't reach her right after he is back online, try again a minute later.

### Nothing is new

As bob:

```
git fetch; echo $?
```

Expected:

```
Connecting through Tor. This can take a minute...
Downloaded nothing, because this repo already has everything.
0
```

### Nobody can be reached

In a normal terminal, run `scripts/dev-net.sh offline bob`. As alice, make something to fetch with `git commit --allow-empty -m fourth` and `git push origin main`. Then, in the normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh online bob
```

As bob:

```
echo unfinished > file
git for-each-ref > ~/before; git status >> ~/before; git diff >> ~/before
git fetch; echo $?
git for-each-ref > ~/after; git status >> ~/after; git diff >> ~/after
cmp ~/before ~/after && echo unchanged
```

Expected, within 3 minutes:

```
Connecting through Tor. This can take a minute...
error: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later
128
unchanged
```

After `scripts/dev-net.sh start alice` in the normal terminal, `git fetch` as bob works again.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-06: Protect my identity key

These steps use the nodes from US-43. Keys from before this story aren't encrypted, and can't be used any more: if `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Delete your own data folder too if it has an identity from before. Start with:

```
scripts/dev-net.sh start
```

Open terminals as alice and bob with `scripts/dev-net.sh shell alice` and so on. Leave them open. All of this is also tested automatically, without waiting for 15 minutes: `cargo test -p gittorrent --all-features --test key --test identity`.

### Choose a passphrase

As alice, run `gittorrent identity create; echo $?` once for each row. Type `Alice` as the nickname, then what the row says. Each time, expect the error and then `1`. The terminal never shows what you type as a passphrase.

| Passphrase | The same passphrase again | Error |
|---|---|---|
| nothing, just press Enter | isn't asked | `the passphrase can't be empty` |
| `secret` | nothing, just press Enter | `the passphrase can't be empty` |
| `secret` | `Secret` | `these two passphrases are different, so no identity was created` |

`gittorrent identity show` still says that there is no identity. Run `gittorrent identity create` once more, type `secret` both times, and press Enter to skip the backup. Expected: `Created your identity.`

### Share a repo to push to

As alice, and type `secret` when asked:

```
git init repo
cd repo
git commit --allow-empty -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
cd copy
```

### Only the owner can use the files

As alice:

```
ls -ld ~/.local/share/gittorrent
ls -lR ~/.local/share/gittorrent
head -3 ~/.local/share/gittorrent/identity
```

Expected:

- Every folder in the data folder starts with `drwx------`, which keeps other users out of all that is in it.
- `identity` and the files below `tor/state/keystore`, which are the keys of the onion address, start with `-rw-------`. `daemon/socket` starts with `srw-------`.
- `identity` contains the nickname and the fingerprint in readable form. The key on its last line is encrypted.

### A push asks for the passphrase

As bob, note what is official:

```
git ls-remote origin
```

As alice, stop the daemon, which locks the key, then push with a wrong passphrase:

```
kill $(cat ~/.local/share/gittorrent/daemon/pid)
git commit --allow-empty -m second
git push origin main; echo $?
```

Type `wrong` when the push asks. Expected: `error: the passphrase is wrong`, git's own `error: failed to push some refs`, and `1`. As bob, run `git ls-remote origin` again. Expected: the same hashes as before. If he can't reach alice's node right after it restarted, try again a minute later.

As alice, run `git push origin main` again and type `secret`. Expected: `Published the official state number 2.` Bob's `git ls-remote origin` now prints the hash of `git rev-parse main` as alice.

### The key locks again

As alice, right after that:

```
git commit --allow-empty -m third
git push origin main
```

Expected: it doesn't ask. Wait until 15 minutes after you last typed the passphrase, then:

```
git commit --allow-empty -m fourth
git push origin main
```

Expected: it asks. Type `secret`, then change the time:

```
gittorrent config
gittorrent config unlock-minutes 1
gittorrent config
sleep 60
git commit --allow-empty -m fifth
git push origin main
```

Expected: `unlock-minutes 15`, then twice `unlock-minutes 1`. The push asks again. Press Ctrl+C instead of typing the passphrase. Then `gittorrent config unlock-minutes 0` prints `error: unlock-minutes must be a whole number from 1 to 1440, not "0"`.

Set it back with `gittorrent config unlock-minutes 15`.

### Everything else works while the key is locked

As alice, lock the key and try the commands that don't publish anything. Use the URL of the repo in quotes:

```
kill $(cat ~/.local/share/gittorrent/daemon/pid)
git fetch
git clone '<url>' ~/again
gittorrent status
```

As bob, `git pull` and `git clone '<url>' ~/again`.

Expected: all of this works, and nothing asks for the passphrase. If bob can't reach alice's node right after it restarted, try again a minute later.

### Push without a terminal

As alice, with the key still locked. `setsid` runs a command without a terminal, as some editors do:

```
setsid --wait git push origin main; echo $?
gittorrent identity unlock
setsid --wait git push origin main; echo $?
```

Expected: the first push fails with this error and git's own, then `1`:

```
error: your key is locked, and there is no terminal to ask for the passphrase in. First run this in a terminal: gittorrent identity unlock
```

Type `secret` for `identity unlock`, which prints `Unlocked your key for 15 min, or until the daemon stops.` The second push then publishes the commit and ends with `0`.

### A copy of the data folder

Give carol a copy of everything that alice has. In a normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh stop carol
rm -rf /tmp/gittorrent-dev-net/carol/home/.local/share/gittorrent
mkdir -p /tmp/gittorrent-dev-net/carol/home/.local/share
cp -r /tmp/gittorrent-dev-net/alice/home/.local/share/gittorrent /tmp/gittorrent-dev-net/carol/home/.local/share/
scripts/dev-net.sh start carol
scripts/dev-net.sh shell carol
```

In carol's terminal:

```
gittorrent identity show
git clone '<url>' copy
cd copy
git ls-remote origin
git commit --allow-empty -m stolen
git push origin main; echo $?
git ls-remote origin
```

Type a guess when the push asks. Expected: `show` prints alice's nickname and fingerprint, but the push ends with `error: the passphrase is wrong` and `1`. Both lists are the same.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-25: Back up my identity

These steps use the nodes from US-43. Alice's node is the old computer, and carol's is the new one. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. All of this is also tested automatically: `cargo test -p gittorrent --all-features --test backup`.

### Creating an identity asks for a backup

As alice, run `gittorrent identity create`. Type `Alice`, then `secret` twice. Expected after that, with a different fingerprint:

```
Created your identity.
Nickname:    Alice
Fingerprint: 5sns6namqtxilhqszlasdviclonhmpacqz3ofocihanqecacamqa
Make a backup now. If you lose this computer or its files, your key can't be
recovered without one. The backup is encrypted with your passphrase.
File for the backup, or just press Enter to skip this: 
```

Type `missing/backup`. Expected: `That didn't work:` with the reason, and the same question again. Now just press Enter. Expected: `There is no backup yet. To make one, run: gittorrent identity export <file>`

### Export a backup

As alice:

```
gittorrent identity export backup; echo $?
ls -l backup
cat backup
gittorrent identity export backup; echo $?
```

Expected:

- The first `export` prints `Saved a backup in` with the full path, how to restore it, and `0`.
- `backup` starts with `-rw-------`. It contains the nickname and the fingerprint in readable form. The key on its last line is encrypted.
- The second `export` ends with `File exists (os error 17)` and `1`, because it never replaces a file.

### A wrong passphrase or a damaged file is refused

As alice, make two damaged copies. The first ends too early, and the second has another nickname:

```
head -c 100 backup > short
sed 's/Alice/Mallory/' backup > renamed
```

Run each of these commands as alice, and type what the table says:

| Command | Type | Error |
|---|---|---|
| `gittorrent identity import backup; echo $?` | `wrong` | `the passphrase is wrong, or the backup is damaged, so nothing was changed` |
| `gittorrent identity import short; echo $?` | isn't asked | the path, then `is damaged, or isn't a backup of an identity` |
| `gittorrent identity import renamed; echo $?` | `secret` | `the passphrase is wrong, or the backup is damaged, so nothing was changed` |

Each prints `1`. Afterwards, `gittorrent identity show` prints the same nickname and fingerprint as before. `gittorrent identity import backup` with `secret` prints `The backup works. This node already has this identity, so nothing was changed.`

Now copy the files to carol, as you would with a USB stick. In a normal terminal:

```
cp /tmp/gittorrent-dev-net/alice/home/{backup,short,renamed} /tmp/gittorrent-dev-net/carol/home/
```

Run the three commands from the table as carol too. Expected: the same errors, and `gittorrent identity show` still says that there is no identity.

### Import it on another computer

As carol:

```
gittorrent identity import backup; echo $?
gittorrent identity show
```

Type `secret`. Expected: `Imported your identity.` and `0`. Both commands print the same nickname and fingerprint as `gittorrent identity show` as alice.

### Push from the new computer

As alice, share a repo, and type `secret` when asked:

```
git init repo
cd repo
git commit --allow-empty -m old
echo publish | gittorrent init
```

As carol, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
cd copy
git commit --allow-empty -m new
git push origin main
gittorrent status
```

Type `secret` when the push asks. Expected: the push prints `Published the official state number 2.`, then `This computer now shares the repo too, at a new URL:` with the URL that `status` also shows. It isn't the one that alice's `init` printed. The push also gives the update to alice's node, so it ends with `Another computer has this update too now`. In `status`, `Founder` and `signed by` both have alice's fingerprint.

Now the old computer gets lost. In a normal terminal:

```
scripts/dev-net.sh stop alice
```

As bob, with the new URL in quotes:

```
git clone '<new url>' copy
git -C copy log --format='%an %s'
gittorrent status
```

Expected: `log` prints `Alice new` and `Alice old`. In `status`, the official state is `number 2`, signed by alice's fingerprint. If bob can't reach carol's node right after the push, try again a minute later.

### A different identity is never replaced

As bob, run `gittorrent identity create`. Type `Bob`, `secret` twice, and just press Enter to skip the backup. In a normal terminal:

```
cp /tmp/gittorrent-dev-net/alice/home/backup /tmp/gittorrent-dev-net/bob/home/
```

As bob:

```
gittorrent identity import ~/backup; echo $?
gittorrent identity show
```

Expected: `import` doesn't ask for a passphrase. It prints Bob's identity, then `error: this node already has the identity above, which is a different one, so nothing was changed` and `1`. `show` prints the same identity.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-07: Seed what I clone

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. The first two parts and the search for bob's identity are also tested automatically without Tor: `cargo test -p gittorrent --all-features --test seed --test test_peer`.

### Clone a repo, then close the terminal

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo hello > greeting
git add greeting
git commit -m first
echo publish | gittorrent init
git rev-parse main
```

As bob, with the URL that `init` printed in quotes. His nickname is one that can't be anywhere by chance:

```
printf 'Quiet-Reader\nsecret\nsecret\n' | gittorrent identity create
git clone '<url>' copy
gittorrent status
```

Expected: `git clone` ends with the line below. In `status`, the URL has the same repo ID as alice's, but another address.

```
This computer now shares the repo too, whenever it is on and connected. To see its URL, run: gittorrent status
```

Copy the URL that `status` shows, and the fingerprint that `identity create` printed. Then close bob's terminal.

### Clone it again without the founder

In a normal terminal:

```
scripts/dev-net.sh stop alice
```

As carol, with the URL from bob's `status` in quotes:

```
git clone '<url of bob>' copy
git -C copy rev-parse HEAD
git -C copy fsck; echo $?
```

Expected: the clone succeeds, and `rev-parse` prints the same hash as it did for alice. `fsck` prints `0`. If carol can't reach bob's node yet, try again a minute later, because a new address takes a while to become reachable.

With alice's URL, `git clone '<url>' failed` as carol ends with `error: couldn't reach anyone who shares this repo`, so the copy did come from bob.

### A large repo is on the disk once

As alice, start her node again in a normal terminal with `scripts/dev-net.sh start alice`, then open a new terminal and share a repo of 20 MB:

```
git init large
cd large
head -c 20000000 /dev/urandom > noise
git add noise
git commit -m large
echo publish | gittorrent init
```

Expected: `init` also prints `What you shared is now on this computer twice. To free that space, run: git gc`. Do that, and compare:

```
du -shc .git ~/.local/share/gittorrent/repos
git gc
du -shc .git ~/.local/share/gittorrent/repos
```

Expected: the total falls from about 40 MB to about 20 MB. Now push another large file, and run `git gc` once more:

```
head -c 20000000 /dev/urandom > more
git add more
git commit -m more
git push origin main
git gc
du -shc .git ~/.local/share/gittorrent/repos
```

Expected: the total is about 40 MB, not 60.

As carol, with the URL that `init` printed in quotes:

```
cd ~
git clone '<url of large>' large
du -sh large/.git
du -shc large/.git .local/share/gittorrent/repos
find large/.git .local/share/gittorrent/repos -name '*.pack' -size +1M -printf '%i %p\n'
```

Expected: the clone's `.git` has about 40 MB, and the total of both folders is also about 40 MB. `find` prints two pairs of files. Those in a pair start with the same number, because they are the same file on the disk.

Delete the stored repo, then check the clone:

```
rm -r .local/share/gittorrent/repos/<repo id of large>
git -C large fsck --full; echo $?
```

Expected: `0`. After `git -C large fetch`, carol's node has the repo again. Now delete the clone, then get it again from what the node has:

```
rm -rf large
git clone '<url of large>' large
```

Expected: `Downloaded nothing, because this computer already has the repo.`

### It is still shared after a restart

In a normal terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh start bob
```

As carol, `git ls-remote '<url of bob>'` prints the same hash as before, within two minutes. Nobody ran a command as bob for this.

### Bob's identity isn't in what he sends

In a normal terminal, download everything from bob with the test peer:

```
scripts/dev-net.sh testpeer '<url of bob>'
```

Once it prints `Ready, and behaving like any other peer.`, stop it with Ctrl+C. Then, with bob's fingerprint:

```
cd /tmp/gittorrent-dev-net/testpeer/messages/1
ls
grep -rlai -e quiet-reader -e '<fingerprint of bob>' .; echo $?
grep -l 'founder: ' *.txt
cd -
```

Expected: `ls` lists the records, a manifest and a chunk, each as a `.bin` and a `.txt` file. The first `grep` finds nothing and prints `1`. The second one prints `0001-records.txt`, which names alice as the founder.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-08: Keep seeded repos fresh

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Everything except the part with normal times is also tested automatically without Tor: `cargo test -p gittorrent --all-features --test sync --test test_peer`.

### Start nodes that sync often

```
scripts/dev-net.sh start --fast
```

Expected: the first time, this builds everything again in a folder of its own, which takes several minutes. The last lines are:

```
Each repo syncs up to 30s after the daemon starts, then 30s to 1m after each sync.
A patch is sent 30s to 1m 30s after it is submitted.
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open.

`scripts/dev-net.sh start bob` now ends with `error: bob is already running with --fast`. A node that was stopped needs `--fast` again when it is started, or it uses the normal times.

### A node that was offline catches up

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
gittorrent status
```

Expected in `status`, among the rest, with a time less than a minute after the clone:

```
  Official state:  number 1, signed by <fingerprint of alice>
  Last sync:       none since the daemon started
  Next sync:       2026-12-30 21:14:38 UTC
  New commits:     none
```

Take bob offline in a normal terminal. This also closes his terminal:

```
scripts/dev-net.sh stop bob
```

As alice:

```
echo two > file
git commit -am second
git commit --allow-empty -m third
git push origin main
```

In a normal terminal, run `scripts/dev-net.sh start --fast bob`. Open a new terminal as bob, and run only this, every few seconds:

```
gittorrent status
```

Expected, within about two minutes:

```
  Official state:  number 2, signed by <fingerprint of alice>
  Last sync:       2026-12-30 21:17:02 UTC
  Next sync:       2026-12-30 21:17:47 UTC
  New commits:     2. To get them, run git fetch in your copy of the repo
```

The next sync is 30 to 60 seconds after the last one. Once it is over, `Last sync` shows a later time, and the next one is again that far away.

### A sync leaves the working repo alone

As bob, start some work:

```
cd copy
echo unfinished > file
echo new > staged
git add staged
git status > ~/before; git diff >> ~/before; git for-each-ref >> ~/before
```

As alice, run `git commit --allow-empty -m fourth` and `git push origin main`. As bob, run `gittorrent status` until it shows state number 3 and `3` new commits. Then:

```
git status > ~/after; git diff >> ~/after; git for-each-ref >> ~/after
cmp ~/before ~/after && echo unchanged
```

Expected: `unchanged`.

### A bad state is refused

In a normal terminal, with alice's URL:

```
scripts/dev-net.sh testpeer --misbehave forged-state '<url>'
```

Once it is ready, tell bob's node about it. As bob, with both addresses in one URL:

```
git remote set-url origin '<url>&peer=<address of the test peer>'
git fetch
gittorrent status
```

Expected: `git fetch` works, and `New commits:` is `none`. `status` shows state number 3 and, at the end, `dropped the peer <address of the test peer>: the state isn't a valid one signed by a maintainer of the repo`. At every sync, the test peer prints `Sending a forged state: number 4`, and that problem gets a new time.

Now only the test peer is left to ask. In another normal terminal, run `scripts/dev-net.sh stop alice`. As bob, run `gittorrent status` until the last sync has failed, which takes up to about three minutes. Expected:

```
  Official state:  number 3, signed by <fingerprint of alice>
  Last sync:       2026-12-30 21:26:40 UTC, failed: couldn't get this repo from a peer: the state isn't a valid one signed by a maintainer of the repo
```

As carol, with the URL that bob's `status` shows:

```
git clone '<url of bob>' copy
git -C copy log --format=%s
```

Expected: `fourth`, `third`, `second` and `first`. Stop the test peer with Ctrl+C.

### Fetch without any peer

Carol's node has the repo too, so it must be off. In a normal terminal, run `scripts/dev-net.sh stop carol`, then start alice again with `scripts/dev-net.sh start --fast alice`. As alice, in a new terminal:

```
cd repo
git commit --allow-empty -m fifth
git push origin main
```

As bob, run `gittorrent status` until it shows state number 4 and `1` new commit. If a sync fails because alice's node has just started, the next one works. In a normal terminal, run `scripts/dev-net.sh stop alice`. As bob:

```
git fetch; echo $?
git log -1 --format=%s origin/main
git fetch; echo $?
```

Expected: the first `git fetch` takes up to 3 minutes. It prints the lines below and `0`, and `git log` prints `fifth`. The second one has nothing left to get, so it ends with `error: couldn't reach anyone who shares this repo` and `128`.

```
warning: this gets only what this computer already has, because there was a problem: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later
Downloaded nothing, because this computer already has the repo.
```

### The normal times

In a normal terminal, start alice and bob without `--fast`:

```
scripts/dev-net.sh stop
scripts/dev-net.sh start
```

As alice, in a new terminal, push another commit. As bob, run `gittorrent status`. Expected: `Next sync:` is at most 20 minutes after the start. After that time, `status` shows state number 5, and the next sync is 20 to 40 minutes after the last one.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-09: Discover more peers

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. All of this is also tested automatically without Tor: `cargo test -p gittorrent --all-features --test discover --test test_peer`.

### Find a peer that isn't in the URL

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
git commit --allow-empty -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes:

```
git clone '<url>' copy
gittorrent status
```

Note the address in the URL that bob's `status` shows. Once others can reach it, bob's node tells alice's about it. As alice, run this until it lists that address under `Peers:`, which takes a few minutes at most:

```
gittorrent status --verbose
```

As carol, with alice's URL:

```
git clone '<url>' copy
cd copy
gittorrent status --verbose
```

Expected: `Peers:` lists the address in alice's URL and the one of bob's node, although nobody told carol about bob.

### Shut down right after a push

Carol must miss this push. In a normal terminal:

```
scripts/dev-net.sh stop carol
```

As alice:

```
git commit --allow-empty -m second
git push origin main
```

Expected: the push ends once bob's node has the update, and prints this, with git's own lines before the last one:

```
Published the official state number 2.
Others can see when this was published, because changes to official branches and tags are sent at once.
Giving it to others who share this repo. This can take a few minutes...
Another computer has this update too now, so others can get it even while this one is off.
```

Right after that, in a normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh start carol
```

As carol, in a new terminal:

```
cd copy
git fetch; echo $?
git log -1 --format=%s origin/main
git remote -v
```

Expected: `git fetch` prints a line such as `Downloaded 153 bytes from 1 peer.` and `0`, without a warning. `git log` prints `second`. That came from bob, although `git remote` still shows only alice's address.

### An IP address is never accepted

In a normal terminal, with the URL that bob's `status` shows:

```
scripts/dev-net.sh testpeer --misbehave ip-address-peer '<url of bob>'
```

Once it is ready, stop bob's node with `scripts/dev-net.sh stop bob`. Otherwise, carol's node would ask him too, and wait only 20 more seconds for the test peer once he answered. Then, as carol, with the URL that the test peer printed:

```
git ls-remote '<url of the test peer>'
gittorrent status --verbose
gittorrent status --verbose | grep -c 192.0.2.1
```

Expected: the test peer prints `Sending a list of peers with the IP address 192.0.2.1:9418 in it`. `git ls-remote` works, because the repo's records are genuine. `status` shows the problem below, with the time and the repo ID. The last command prints `0`.

```
dropped the peer <address of the test peer>: it sent an address of another peer that isn't an onion address
```

Stop the test peer with Ctrl+C. Then:

```
scripts/dev-net.sh traffic carol | grep 192.0.2.1
for node in bob carol testpeer; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### The peers of another repo stay secret

Start alice and bob again with `scripts/dev-net.sh start alice` and `scripts/dev-net.sh start bob`. As alice, in a new terminal, share a second repo:

```
git init other
cd other
git commit --allow-empty -m other
echo publish | gittorrent init
```

As bob, in a new terminal, clone that one too, with its URL in quotes:

```
git clone '<url of other>' other
gittorrent status
```

In a normal terminal, with the two URLs that bob's `status` shows:

```
scripts/dev-net.sh testpeer --compare '<url-1>' '<url-2>'
```

Expected: in a `peers` message from each address, bob's node names alice's address for that repo. When the test peer asks each address about the other repo, it receives `unknown-repo` twice, once for its records and once for its peers. Then it prints:

```
It says that it doesn't have that one, and names nobody who does.
```

At the end, it finds alice's fingerprint in both, because she founded both repos. No address is in both.

### Push while nobody else is online

In a normal terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh stop carol
```

As alice, and type `secret` when asked:

```
cd ~/repo
git commit --allow-empty -m third
git push origin main; echo $?
```

Expected, within 3 minutes, `0` at the end, and before that, with git's own lines before the last one:

```
Published the official state number 3.
Others can see when this was published, because changes to official branches and tags are sent at once.
Giving it to others who share this repo. This can take a few minutes...
Only this computer has this update so far, because nobody else who shares the repo can be reached. Others can get it whenever this computer is on and connected.
```

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-10: Download from many peers

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. The tests from US-43 also cover these steps. The same is tested without Tor in a few seconds: `cargo test -p gittorrent --all-features --test parallel`.

### Share a repo of 20 MB from two nodes

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
head -c 20000000 /dev/urandom > noise
git add .
git commit -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes. This can take several minutes:

```
git clone '<url>' copy
gittorrent status
```

The steps below use a URL with both addresses. To make it, add `&peer=` and the address in the URL that bob's `status` shows to the end of alice's URL:

```
gittorrent://<repo>?peer=<address of alice>&peer=<address of bob>
```

As carol, check that others can reach each of them. If one of these fails, wait a minute and try again:

```
git ls-remote 'gittorrent://<repo>?peer=<address of alice>'
git ls-remote 'gittorrent://<repo>?peer=<address of bob>'
```

### Both nodes stop partway

As carol, with the URL that has both addresses:

```
git clone '<url with both>' copy; echo $?; ls
```

Once the line that starts with `Downloading:` is at about 20%, run this in a normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh stop bob
```

Expected: before that, the line ends with `from 2 peers at once`, such as `Downloading: 23% (18/77 chunks), 4.7 MB, from 2 peers at once`. It can also say `from 1 peer` for a moment. Within 3 minutes of the second `stop`, the clone ends like this, and `ls` lists no `copy`:

```
error: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later
128
```

### One node stops partway

In the normal terminal:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

As carol, repeat the two `git ls-remote` commands until both work. Then clone again:

```
git clone '<url with both>' copy; echo $?
```

At about 20%, once it says `from 2 peers at once`, run this in the normal terminal:

```
scripts/dev-net.sh stop bob
```

Expected: the clone goes on. If its connection to bob's node doesn't notice at once that it is gone, the last chunks can take up to 20 seconds longer. At the end, it says how many chunks came from each, and prints `0`. The numbers differ, but add up to the number of chunks in the line above:

```
Downloading: 100% (77/77 chunks), 20.0 MB, done.
Downloaded 20.0 MB from 2 peers:
  66 chunks (17.1 MB) from <address of alice>
  11 chunks (2.9 MB) from <address of bob>
```

Compare the clone with the original:

```
git -C copy fsck --full --strict; echo $?
sha256sum copy/noise
```

Expected: `0` without any problem above it. As alice, `sha256sum ~/repo/noise` prints the same hash.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-11: Survive bad peers

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. The tests from US-43 also cover these steps. The same is tested without Tor in a few seconds: `cargo test -p gittorrent --all-features --test test_peer`.

### Share a repo of 20 MB

It has to be this large, or alice's node could send everything before the test peer is asked for anything. As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
head -c 20000000 /dev/urandom > noise
git add .
git commit -m first
echo publish | gittorrent init
git log --format=%H
```

The last command prints the official hash.

### An oversized manifest is refused

In a normal terminal, with the URL that `init` printed in quotes. The test peer first downloads the repo, which can take several minutes:

```
scripts/dev-net.sh testpeer --misbehave oversized-manifest '<url>'
```

Once it prints `Ready, and misbehaving as requested.`, run this as carol, with the URL that the test peer printed:

```
git clone '<url of the test peer>' copy; echo $?; ls
gittorrent status
```

Expected: the clone ends like this, and `ls` lists no `copy`:

```
error: couldn't get this repo from a peer: it offered a manifest over the limit of 16 MiB, which was refused
128
```

`status` shows the same under `Recent problems`, after the time and the repo ID:

```
dropped the peer <address of the test peer>: it offered a manifest over the limit of 16 MiB, which was refused
```

The test peer shows that none of it was downloaded. It sends only the length at first, and would send the rest if carol's node didn't close the connection within 30 seconds. Then it would print `NOT refused` instead:

```
Sending the length of an oversized manifest: 32 MiB
Refused: the other node closed the connection after it got the length. It downloaded 0 of the 33554432 bytes.
```

Stop the test peer with Ctrl+C.

### An oversized chunk is refused, and an honest peer replaces it

In the normal terminal, with alice's URL again:

```
scripts/dev-net.sh testpeer --misbehave oversized-chunk '<url>'
```

Once it is ready, as carol. The URL is alice's, followed by `&peer=` and the address in the test peer's URL:

```
git clone 'gittorrent://<repo>?peer=<address of alice>&peer=<address of the test peer>' copy
git -C copy log --format=%H
git -C copy fsck --full --strict; echo $?
gittorrent status
```

Expected: the clone succeeds, and says `Downloaded 20.0 MB from 1 peer.`, because nothing from the test peer was used. `git log` prints the official hash. `git fsck` finds no problem, and `0` follows. `status` lists this below the earlier problem or above it:

```
dropped the peer <address of the test peer>: it offered a chunk over the limit of 256 KiB, which was refused
```

The test peer prints the lines below. They can be there more than once, because a node asks for several chunks at a time:

```
Sending the length of an oversized chunk: 512 KiB
Refused: the other node closed the connection after it got the length. It downloaded 0 of the 524288 bytes.
```

If it prints neither, alice's node was so fast that nobody asked the test peer. Then empty carol's node, open a new terminal as carol, and clone again:

```
scripts/dev-net.sh stop carol
rm -r /tmp/gittorrent-dev-net/carol
scripts/dev-net.sh start carol
```

Stop the test peer with Ctrl+C.

### Corrupted chunks are replaced

In the normal terminal:

```
scripts/dev-net.sh testpeer --misbehave corrupted-chunks '<url>'
```

Once it is ready, run the same four commands as bob, with the new address of the test peer.

Expected: everything is as in the section above, with two differences. Carol's node shares the repo by now, so the clone can say `from 2 peers`, and then lists the addresses of alice and carol, but not that of the test peer. `status` gives this reason:

```
dropped the peer <address of the test peer>: a chunk doesn't match its manifest
```

The test peer prints `Sending a corrupted chunk: its first byte is changed`, usually several times.

Stop the test peer with Ctrl+C. Then check that only Tor was used:

```
for node in alice bob carol testpeer; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-12: Detect stale or rolled-back state

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

Open terminals as alice and bob with `scripts/dev-net.sh shell alice` and so on. Leave them open. The same is tested without Tor in a few seconds: `cargo test -p gittorrent --all-features --test test_peer`.

### A peer that keeps an old state

As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
```

As bob, with the URL that `init` printed in quotes, run `git clone '<url>' copy`. Then, in a normal terminal, with the same URL:

```
scripts/dev-net.sh testpeer --misbehave old-state '<url>'
```

Once it prints `Ready, and misbehaving as requested.`, tell bob's repo about it. The URL is alice's, followed by `&peer=` and the address in the test peer's URL. As bob:

```
git -C copy remote set-url origin 'gittorrent://<repo>?peer=<address of alice>&peer=<address of the test peer>'
```

Alice would give her next push to bob's node right away. So that he has to ask for it, take his node offline first. In another normal terminal, run `scripts/dev-net.sh stop bob`, which also closes his terminal. As alice:

```
echo two > file
git commit -am second
git push origin main
git rev-parse main
```

The test peer still has state number 1 now, and alice has number 2.

### The newest state wins

In the normal terminal, run `scripts/dev-net.sh start bob`. Open a new terminal as bob:

```
cd copy
git fetch
git rev-parse origin/main
gittorrent status
```

Expected: `git rev-parse` prints the same hash as for alice, and `status` shows:

```
  Official state:  number 2, signed by <fingerprint of alice>
```

The test peer prints a line for each time that bob's node asked it:

```
Sending the state from when this peer started: number 1
```

If `git fetch` ends with `couldn't reach anyone who shares this repo` or shows a warning about `number 1`, alice's node wasn't reachable yet. Then run it again.

### An old state is refused

Now only the test peer is left to ask. In the normal terminal, run `scripts/dev-net.sh stop alice`. As bob:

```
git for-each-ref > ~/before; git status >> ~/before
git fetch; echo $?
git for-each-ref > ~/after; git status >> ~/after
cmp ~/before ~/after && echo unchanged
gittorrent status
```

Expected, within 3 minutes, and `status` still shows number 2:

```
Connecting through Tor. This can take a minute...
warning: everyone who answered has only the older official state number 1, so this computer keeps number 2. If there is a newer one, they don't have it yet or are hiding it
Downloaded nothing, because this repo already has everything.
0
unchanged
```

This isn't an error, because honest peers can also be behind until their next sync.

### It is still refused after a restart

In the normal terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh start bob
```

Open a new terminal as bob, run `cd copy`, and repeat the commands from the last section. Expected: the same.

### Even without the node's data

The git repo remembers its last state too. As bob, delete what his node stored, then try again:

```
kill $(cat ~/.local/share/gittorrent/daemon/pid); sleep 1
rm -r ~/.local/share/gittorrent/repos
git fetch; echo $?
git for-each-ref > ~/after; git status >> ~/after
cmp ~/before ~/after && echo unchanged
```

Expected:

```
Connecting through Tor. This can take a minute...
error: this repo already has the official state number 2, but only the older number 1 can be found now. Try again later, when others are online
128
unchanged
```

Stop the test peer with Ctrl+C. Then check that only Tor was used:

```
for node in alice bob testpeer; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-28: Keep repos unlinkable

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start --fast
```

This shortens the time between syncs to 30 to 60 seconds, as in US-08. Most of these steps are also tested automatically without Tor: `cargo test -p gittorrent -p gittorrent-testpeer --all-features --lib --test sync --test test_peer`.

### Seed two repos by different founders

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. As alice:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m one
echo publish | gittorrent init
```

Do the same as carol, with `Carol` as the nickname and `two` instead of `one`. The content must differ, because the same files and commits in both repos would link them to each other.

As bob, with the URLs that both of them got, in quotes:

```
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
git clone '<url of alice>' one
git clone '<url of carol>' two
```

### Each repo has its own circuits

Wait about three minutes, so that both repos sync a few times. As bob:

```
gittorrent status --verbose
```

Expected: under `Tor circuits in the last hour:`, each of the two repos has one circuit for `downloading`, and several for `getting the official state` and `finding more peers`. The first word of each line names the circuit. This prints every name that is under more than one repo:

```
gittorrent status --verbose | awk '/^Repo / { repo = $2 } /, opened / { print $1, repo }' | sort -u | cut -d ' ' -f 1 | uniq -d
```

Expected: nothing.

### Each repo syncs at its own times

As bob, record the times for five minutes:

```
for i in {1..60}; do gittorrent status | grep -E '^Repo|(Last|Next) sync: +20'; sleep 5; done | awk '/^Repo/ { repo = substr($2, 1, 8); last = "" } / Last / { last = $4 } / Next / && last { print repo, "last", last, "next", $4; last = "" }' | sort -u
```

Expected: several lines for each repo, such as `d66b560f last 21:17:02 next 21:17:47`. The time between the two varies from about 30 to 60 seconds, and differs between the repos.

In a normal terminal, restart bob's node. This also closes his terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh start --fast bob
```

Open a new terminal as bob, and run `gittorrent status` right away. Expected: both repos show `none since the daemon started` as the last sync. Their next syncs are at different times within 30 seconds of the start. By chance, they can be in the same second. If so, restart the node again.

### Nothing that bob sends links the repos

In a normal terminal, with the two URLs that bob's `status` shows:

```
scripts/dev-net.sh testpeer --compare '<url-1>' '<url-2>'; echo $?
```

The test peer downloads both repos from bob's node. It also asks each address for the other repo and its peers. Then it compares every address, ID, key, signature and hash that it got, and stops. Expected, after cargo's output and the messages that it received:

```
Asking <address 1> for the other repo...
Received 0005-unknown-repo:
...
It says that it doesn't have that one, and names nobody who does.
Asking <address 2> for the other repo...
...
It says that it doesn't have that one, and names nobody who does.
Compared 10 addresses and identifiers from the first URL with 10 from the second one.
None of them is in both.
0
```

One of the ten is the address of the founder's node, which bob's node names as another peer. It does that only at the address of that founder's repo. There can be more of them if others share the repo.

It compares only what can identify something. It leaves out sizes, state numbers, the protocol version and the names of branches.

To see that it finds a link if there is one, share another repo as alice:

```
git init ~/other
cd ~/other
echo three > file
git add file
git commit -m three
echo publish | gittorrent init
```

Compare the URLs of alice's two repos in the same way. Expected: she founded both, so her fingerprint is found, and the last line is `1`:

```
Found in both: <fingerprint of alice>
    first URL: founder in 0001-records, maintainer in 0001-records
    second URL: founder in 0001-records, maintainer in 0001-records
error: anyone who has both URLs can link these repos to each other
```

This is by design: whoever founds two repos under one identity is publicly linked to both. Someone who only seeds them isn't.

### No message has both an address and an identity

Also save what other nodes ask the test peer for. In a normal terminal, run `scripts/dev-net.sh testpeer '<url of alice>'`. Once it is ready, run the clone command that it prints as carol. Then stop the test peer with Ctrl+C, and search everything that it saved in all runs:

```
cd /tmp/gittorrent-dev-net/testpeer/messages
ls */*-unreadable.txt
grep -lE '(founder|maintainer): ' */*.txt
grep -la '\.onion' */* | grep -vE -- '-(peers|announcement)\.(bin|txt)$'
cd -
```

Expected: `ls` finds no such file, so the `.txt` files show everything that is in the messages. The first `grep` lists only files named `0001-records.txt`, or a later number if Tor was slow, because only records contain identities. The second one finds nothing, because only lists of peers and announcements contain onion addresses, and neither contains an identity.

### The normal times

In a normal terminal, start the nodes without `--fast`:

```
scripts/dev-net.sh stop
scripts/dev-net.sh start
```

As bob, in a new terminal, run `gittorrent status` now, and again every 20 minutes for about two hours. Expected: each repo's first sync is at a random time within 20 minutes of the start. After that, the next sync is 20 to 40 minutes after the last one. That time is different after each sync, and for each repo.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-39: Stop seeding a repo

These steps use the nodes from US-43. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice, bob and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. All of this is also tested automatically without Tor: `cargo test -p gittorrent --all-features --test unseed`.

### Two repos with a reader

As alice, share a repo of 20 MB and a small one:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
head -c 20000000 /dev/urandom > file
git add file
git commit -m first
echo publish | gittorrent init
git init ~/other
cd ~/other
git commit --allow-empty -m other
echo publish | gittorrent init
```

As bob, with the two URLs that `init` printed in quotes:

```
git clone '<url of repo>' copy
git clone '<url of other>' other
echo draft > copy/draft
gittorrent status
```

Note the repo ID and the URL that bob's `status` shows for each repo. The ID is the part of a URL between `gittorrent://` and `?`.

### Unseed one of them

As bob, with the ID of the large repo:

```
du -sh ~/.local/share/gittorrent
gittorrent unseed <repo-id>
du -sh ~/.local/share/gittorrent
gittorrent status
```

Expected: after a minute at most, `unseed` prints this without asking anything, because alice has the repo too:

```
Asking others whether they have this repo too. This can take a few minutes...
Stopped seeding the repo, and deleted what this node stored of it. Your own git repos weren't changed.
Copies that others have remain, because GitTorrent can't delete those.
This node seeds the repo again only if you clone, fetch or push it again.
The address where this node served it is gone for good. This URL has the addresses of others instead: <url of repo>
If your own git repo still uses the old address, run this there before you fetch or push: git remote set-url origin '<url of repo>'
```

The second size is about 20 MB smaller than the first. Tor's own files are in the same folder, and can change by a few MB at any time. `status` lists only the other repo, with the same URL as before. The disk itself has more free space only once `copy` is deleted too, because git and the node shared one file (US-07).

No file has the repo's ID in its name or contents, not even the key of its address:

```
find ~/.local/share/gittorrent -name '*<repo-id>*'
grep -rlF -D skip '<repo-id>' ~/.local/share/gittorrent
```

Expected: nothing.

### The working repo is unchanged

As bob:

```
cd ~/copy
git status --short
git fsck --strict
git log --format=%s
```

Expected: `?? draft`, no problems, and `first`.

### Nobody can clone it from there

As carol, with the URLs that bob's `status` showed:

```
git clone '<bob's url of repo>' failed; echo $?
git clone '<bob's url of other>' other; echo $?
```

Expected: the first one ends within 3 minutes with `error: couldn't reach anyone who shares this repo.` and `128`. The second one works and prints `0`.

Restart bob's node in a normal terminal. This also closes his terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh start bob
```

Open a new terminal as bob, and run `gittorrent status`. As carol, try to clone the repo from the same URL again. Expected: `status` still lists only the other repo, and the clone fails again.

### Fetching it again resumes seeding

As bob:

```
cd ~/copy
git ls-remote origin
gittorrent status
git fetch
gittorrent status
```

Expected: the first `status` doesn't list the repo, because only looking at it changes nothing. `git fetch` prints `Downloaded nothing, because this repo already has everything.` It gets the repo for bob's node again, then prints `This computer now shares the repo too, whenever it is on and connected.` The second `status` lists the repo, at another address than before. As carol, clone it from that new URL. Expected: it works.

### The last copy needs a yes

Bob's node must not have the newest state. In a normal terminal:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh stop carol
```

As alice, with the ID of the large repo, and type `no` when it asks:

```
cd ~/repo
gittorrent unseed <repo-id>; echo $?
gittorrent status
```

Expected, within 3 minutes:

```
Asking others whether they have this repo too. This can take a few minutes...
Warning: nobody else is known to have the newest state of this repo: couldn't reach anyone who shares this repo. They may be offline, or this computer may have lost its connection. Try again later.
If nobody has it, deleting it here means that the repo is lost, and nobody can clone it any more.
To delete it anyway, type yes: no
error: the answer wasn't 'yes', so nothing was changed
1
```

`status` still lists the repo. Then publish a change while bob and carol are still stopped, and start only bob's node again:

```
git commit --allow-empty -m second
git push origin main
```

```
scripts/dev-net.sh start bob
```

Wait a minute, so that others can reach bob's node again. Don't wait much longer, because it gets the change at its next sync. As alice:

```
gittorrent unseed <repo-id>
```

Expected: the warning now gives this reason. Type `yes`.

```
everyone who answered has only the older official state number 1, but this node has number 2.
```

It then prints the same first three lines as for bob. `gittorrent status` doesn't list the repo any more, and `git log --format=%s` in `~/repo` still prints `second` and `first`.

### A wrong ID

As alice:

```
gittorrent unseed repo; echo $?
gittorrent unseed <repo-id>; echo $?
```

Expected: the first one says that `'repo' isn't a repo ID`, and the second one that `this node doesn't have the repo`. Both print `1`.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-40: Control the background process

These steps use the nodes from US-43, and at the end also your own computer. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. Then:

```
scripts/dev-net.sh start
```

Open terminals as alice and carol with `scripts/dev-net.sh shell alice` and so on. Leave them open. All of this except the restart of the computer is also tested automatically. Without Tor: `cargo test -p gittorrent --all-features --test daemon`. With the test nodes and Tor: `cargo test --test dev_net stop`.

### Stop the daemon

As alice, share two repos, then stop the daemon:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init one
cd one
git commit --allow-empty -m first
echo publish | gittorrent init
git init ~/two
cd ~/two
git commit --allow-empty -m second
echo publish | gittorrent init
gittorrent status
gittorrent daemon stop
gittorrent status
pgrep gittorrent; echo $?
```

Expected: the first `status` starts with `Daemon: running` and lists both repos. `daemon stop` prints:

```
Stopped the daemon. Nobody can get your repos from this node now.
Commands that need it start it, such as: git fetch
```

The second `status` lists the same repos with the same URLs, and starts with the line below. `pgrep` prints nothing but the `1` from `echo`, so `status` didn't start the daemon.

```
Daemon: not running. Commands that need it start it, such as: git fetch
```

Run `gittorrent daemon stop` again. Expected: its first line is now `The daemon isn't running.`

As carol, with the URL of `one`:

```
git clone '<url of one>' failed; echo $?
```

Expected: within 3 minutes, `error: couldn't reach anyone who shares this repo.` and `128`.

### A command that needs it starts it

As alice:

```
cd ~/two
git fetch
gittorrent status
```

Expected: `status` starts with `Daemon: running` and lists both repos with the same URLs as before. As carol, clone `one` again:

```
git clone '<url of one>' copy; echo $?
```

Expected: it works and prints `0`.

### The test nodes and your own daemon are separate

In a normal terminal where the setup at the top was done, start a daemon of your own by listing alice's repo:

```
git ls-remote '<url of one>'
gittorrent status
scripts/dev-net.sh stop
gittorrent status
pgrep gittorrent
```

Expected: both `status` commands start with `Daemon: running`. Stopping the test nodes closes alice's and carol's terminals. `pgrep` prints one number, which is your own daemon. Then:

```
gittorrent daemon stop
pgrep gittorrent; echo $?
```

Expected: `pgrep` prints nothing but the `1` from `echo`. If it prints a number, a node with another data folder is running, such as one from US-02.

### Start it at login

This needs a computer that uses systemd, as Ubuntu does. It adds a file to your own `~/.config/systemd/user`, which the last step deletes. By default, the daemon doesn't start at login. To check that, restart the computer and log in. Then, in a terminal:

```
pgrep gittorrent; echo $?
```

Expected: only `1`. Now turn it on. From the project folder:

```
export PATH="$PWD/target/release:$PATH"
gittorrent daemon autostart on
pgrep gittorrent; echo $?
```

Expected: the daemon doesn't start yet, so `pgrep` still prints nothing.

```
From your next login on, the daemon starts whenever you log in.
If you move the program gittorrent, run this command again.
1
```

Restart the computer and log in. *(Logging out isn't enough, because some systems keep background programs running.)* Before any other `git` or `gittorrent` command, run this from the project folder:

```
pgrep gittorrent
export PATH="$PWD/target/release:$PATH"
gittorrent status
gittorrent daemon stop
```

Expected: `pgrep` prints a number, and `status` starts with `Daemon: running`. `daemon stop` also says:

```
It also starts when you next log in. To change that, run: gittorrent daemon autostart off
```

Turn it off:

```
gittorrent daemon autostart off
```

Expected:

```
The daemon doesn't start when you log in.
If it is running now, it keeps running. To stop it, run: gittorrent daemon stop
```

Restart the computer once more and log in. Expected: `pgrep gittorrent; echo $?` prints only `1`.

### Clean up

If you haven't restarted the computer, which empties `/tmp`:

```
rm -r /tmp/gittorrent-dev-net
```

## US-45: Try the DHT early

These steps need no test nodes and no identity. They leave your own GitTorrent data alone. All of this except real Tor is also tested automatically: `cargo test --all-features --manifest-path experiments/dht/Cargo.toml --target-dir target`.

### Try it with a few nodes

```
scripts/dht-experiment.sh --nodes 8 --lookups 8; echo $?
```

Expected: after a few minutes, the same kind of output as below, with smaller numbers, then `0`. With so few lookups, a single slow one can miss the goal.

### Measure lookups over real Tor

```
scripts/dht-experiment.sh; echo $?
```

Expected: 10 to 30 minutes later, output like this. The numbers differ each time. If nobody answered a node at first, there is also a line such as `Tried again to join, because nobody answered: 1`.

```
Started 30 nodes. Waiting until all can be reached...
All can be reached after 44 s
All joined the DHT. Each remembers 3 to 11 of the 29 others
Announced 30 repos, each to the 4 nodes that are closest to it
Lookup 4: found in 7.6 s, steps: 2, nodes that answered: 4, that failed: 0
Lookup 2: found in 9.3 s, steps: 2, nodes that answered: 4, that failed: 0
...
Lookup 50: found in 30.2 s, steps: 2, nodes that answered: 14, that failed: 0
Stopped 10 of the 30 nodes
Lookup 53: found in 7.2 s, steps: 2, nodes that answered: 3, that failed: 0
...
Lookup 100: found in 26.1 s, steps: 2, nodes that answered: 6, that failed: 0

                           Before stop  After stop         All
Lookups                             50          50         100
Succeeded                           50          50         100
Succeeded within 1 minute           50          50         100
Typical time                    10.9 s      11.8 s      11.4 s
9 of 10 took at most            22.1 s      24.2 s      23.5 s
Slowest time                    37.3 s      33.4 s      37.3 s
Took 2 steps                        42          47          89
Took 3 steps                         7           3          10
Took 4 steps                         1           0           1
Typical answer of a node         5.1 s       5.6 s       5.3 s
Nodes that didn't answer             3           7          10

Goal: at least 90 of 100 lookups succeed within 1 minute. It was met, with 100 of 100.
0
```

Check that:

- 30 nodes were started, and 10 of them stopped halfway.
- Each node remembers only some of the 29 others.
- There are 100 lines that start with `Lookup`, 50 on each side of the line `Stopped 10 of the 30 nodes`. They say how long each lookup took, and how many steps.
- The table shows how many lookups succeeded, how many steps they took, and the typical and slowest times.
- The last line but one says whether the goal was met. The `0` only means that the experiment could be carried out, because missing the goal is a result too.

### Without Tor

Disconnect the computer from the internet, then run `scripts/dht-experiment.sh; echo $?` again. Expected: after 3 minutes, this error and `1`. If the program was never built before, it has to be built while the computer is still connected.

```
error: can't connect to the Tor network. Check the internet connection, and whether something blocks Tor
```

### The results are recorded

Open [dht-experiment.md](dht-experiment.md). Expected: it has the results of a full run, says whether they meet the goal of at least 90 of 100 lookups within 1 minute, and what the design of the DHT takes from them. PLAN.md says the same under "Finding peers".

### No release contains it

`scripts/check.sh --self-test` from US-42 adds the experiment to a release build of a temporary copy of the project. Expected: it prints `caught      the DHT experiment in a release build`.

## US-30: Warn about links that bypass Tor

These steps use alice and bob from US-43, and need `git-lfs`. The servers at `example.com` don't exist, but `scripts/dev-net.sh traffic` would still show an attempt to look them up. All of this is also tested automatically, by `submodules_and_lfs_files_never_bypass_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/links.rs`. Start with:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

### Share a repo that uses Git LFS

Open a terminal as alice with `scripts/dev-net.sh shell alice`. In it, turn on Git LFS and share a small repo, which the next one uses as a submodule:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git lfs install --skip-repo
git init library
cd library
echo library > file
git add file
git commit -m library
echo publish | gittorrent init
cd ~
```

Then create a repo with an LFS file, that submodule, and one at an ordinary URL. In the second command, replace `<library-url>` with the URL that `init` has just printed. Keep the quotes.

```
git init repo && cd repo
git config -f .gitmodules submodule.library.url '<library-url>'
git config -f .gitmodules submodule.library.path library
git config -f .gitmodules submodule.website.url https://example.com/website.git
git config -f .gitmodules submodule.website.path website
commit=$(git -C ../library rev-parse main)
git update-index --add --cacheinfo 160000,$commit,library --cacheinfo 160000,$commit,website
git lfs track '*.bin'
git config -f .lfsconfig lfs.url https://lfs.example.com/repo
head -c 100000 /dev/urandom > large.bin
git add .gitattributes .gitmodules .lfsconfig large.bin
git commit -m first
echo publish | gittorrent init
```

Expected: the output of `init` contains this line:

```
This repo uses Git LFS. The LFS files themselves are not shared, only the small text pointers to them.
```

### A clone that would fetch the submodules stops

In another terminal, open one as bob with `scripts/dev-net.sh shell bob`. Use the URL of alice's second repo, in quotes:

```
git lfs install --skip-repo
git clone --recurse-submodules '<url>' copy; echo $?
ls copy
```

Expected: this error and `128`. `ls` finds no folder `copy`.

```
error: --recurse-submodules would fetch these submodules directly, without Tor, which shows your IP address to the server:
  https://example.com/website.git (in website)
Clone the repo without that option instead
```

### A clone warns, and gets only pointers

```
git clone '<url>' copy; echo $?
cat copy/large.bin
```

Expected: `0`, after output that contains these lines. The last one is the command for the next step. The library's own URL isn't in either warning.

```
warning: this repo has submodules at ordinary URLs. Git would fetch them directly, without Tor, which shows your IP address to the server:
  https://example.com/website.git (in website)
warning: this repo keeps files at ordinary URLs with Git LFS. It would download them directly, without Tor, which shows your IP address to the server:
  https://lfs.example.com/repo
LFS downloads are now off in this repo, so those files stay small text pointers. To download them anyway, run: git lfs pull --exclude=
This repo has submodules that are shared with GitTorrent too. To fetch them, go to the new folder and run: git -c protocol.allow=never -c protocol.gittorrent.allow=always submodule update --init -- library
```

The file `large.bin` is only a pointer:

```
version https://git-lfs.github.com/spec/v1
oid sha256:208423308b883c3da0cd3f2f2d6f3fa0aadcb146d1412f579757124c021ca0f1
size 100000
```

### Fetch the GitTorrent submodule

```
cd copy
git -c protocol.allow=never -c protocol.gittorrent.allow=always submodule update --init -- library; echo $?
cat library/file
ls website
```

Expected: git clones the library through Tor and prints `Submodule path 'library': checked out` with a hash, then `0`. The file contains `library`, and the folder `website` is empty.

To see that a repo with only GitTorrent submodules causes no warning, share one as alice:

```
cd ~
git init only && cd only
git config -f .gitmodules submodule.library.url '<library-url>'
git config -f .gitmodules submodule.library.path library
git update-index --add --cacheinfo 160000,$(git -C ../library rev-parse main),library
git add .gitmodules
git commit -m only
echo publish | gittorrent init
```

Clone it as bob with `cd ~; git clone '<url>' only`. Expected: no line starts with `warning:`. The command to fetch the submodule ends with `submodule update --init`, and works in the folder `only`.

### A push stops before LFS uploads anything

In alice's terminal, add another submodule and push:

```
cd ~/repo
git config -f .gitmodules submodule.docs.url ssh://docs.example.com/docs
git config -f .gitmodules submodule.docs.path docs
git add .gitmodules
git commit -m second
git push origin main; echo $?
```

Expected: this error, and `128`:

```
error: Git LFS is set up in this repo. It would now upload files directly, without Tor, which shows your IP address to its server. GitTorrent doesn't share LFS files, only the small text pointers to them. To push without uploading files, run: GIT_LFS_SKIP_PUSH=1 git push origin main
```

Run the command that it names:

```
GIT_LFS_SKIP_PUSH=1 git push origin main; echo $?
```

Expected: `Published the official state number 2.` and, at the end, `0`.

### A fetch warns only about what is new

In bob's terminal:

```
cd ~/copy
git pull; echo $?
git fetch; echo $?
```

Expected: `git pull` prints this warning and `0`. It doesn't repeat the older URLs. `git fetch` prints no warning.

```
warning: this repo has submodules at ordinary URLs. Git would fetch them directly, without Tor, which shows your IP address to the server:
  ssh://docs.example.com/docs (in docs)
```

### A pull never makes LFS look for a server

Clones never download LFS files. This pulls some into alice's library, which was shared with `init` instead, and names no LFS server. In alice's terminal:

```
cd ~
git clone '<library-url>' second && cd second
git lfs track '*.bin'
head -c 100000 /dev/urandom > large.bin
git add .
git commit -m lfs
GIT_LFS_SKIP_PUSH=1 git push origin main
cd ~/library
git pull origin main; echo $?
cat large.bin
```

Expected: `git pull` prints this warning and `0`. The file `large.bin` is only a pointer, as in bob's clone.

```
warning: this repo has Git LFS files, but doesn't say which server keeps them. LFS would look up a server named gittorrent without Tor, which shows that you use GitTorrent.
LFS downloads are now off in this repo, so new LFS files stay small text pointers. To get back those that this computer already has, run: git lfs checkout
```

To see that the command in the warning works, copy the LFS file from the clone first:

```
cp -r ~/second/.git/lfs/objects .git/lfs/
git lfs checkout
wc -c large.bin
```

Expected: `100000 large.bin`.

### Nothing has bypassed Tor

In a normal terminal:

```
for node in alice bob; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing. To see that an attempt would have been listed, run the command from bob's warning in his terminal:

```
git lfs pull --exclude=; echo $?
```

Expected: an error, because there is no such server, and a number other than 0. `scripts/dev-net.sh traffic bob | grep -v ' TCP *yes '` now lists `10.77.0.1:53 (DNS)`.

### Init never completes a partial clone

In alice's terminal, make a partial clone of an ordinary repo. This connects to GitHub without Tor:

```
cd ~
git clone --filter=blob:none https://github.com/octocat/Hello-World.git partial
```

In a normal terminal, run `scripts/dev-net.sh traffic alice | grep -v ' TCP *yes '`. Expected: at least one lookup and one connection to port 443.

In alice's terminal:

```
cd partial
gittorrent init; echo $?
```

Expected: an error that contains `If it was cloned with --filter, clone it again without that and share the new clone`, then `1`. In a normal terminal, the `traffic` command from before prints exactly the same lines again.

### Clean up

Close the terminals, then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-21: Block identifying commits

These steps use alice, bob and the test peer from US-43 and US-44. All of this is also tested automatically, by `identifying_commits_are_never_published_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/sanitize.rs`. Start with:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

### Share a repo with its original history

Open a terminal as alice with `scripts/dev-net.sh shell alice`. Her global settings have a real name and a signing key, and her time zone is India's:

```
export TZ=Asia/Kolkata
ssh-keygen -q -t ed25519 -N '' -C real-key -f ~/key
git config --global user.name 'Real Name'
git config --global user.email real@example.com
git config --global gpg.format ssh
git config --global user.signingKey ~/key
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
```

This publishes the first commit as it is, with the name `Real Name` and an exact time.

In a normal terminal, run the test peer with the URL that `init` printed, in quotes, and leave it running:

```
scripts/dev-net.sh testpeer '<url>'
```

Alice's node gives each push to the addresses in the remote's URL. So once the test peer prints its own URL, add the address in that to alice's remote, in her terminal:

```
git remote set-url origin '<url>&peer=<address of the test peer>'
```

### Make commits that reveal something

As alice, make one with another name, one with an exact time, and one that is also signed. The hook from US-20 would hide the time and remove the signature, so the last two turn it off:

```
git -c author.name='Real Name' -c author.email=real@example.com commit --allow-empty -m name
git -c core.hooksPath=/dev/null commit --allow-empty -m time
git -c core.hooksPath=/dev/null commit --allow-empty -S -m signature
```

Then merge a signed tag:

```
git switch -c topic
git commit --allow-empty -m topic
git -c committer.name='Real Name' -c committer.email=real@example.com tag -s v1 -m 'version 1'
git switch main
git merge --no-ff -m merge v1
git log -1 --format=fuller
git cat-file commit HEAD
```

Expected: `git log` shows only alice's GitTorrent name and midnight UTC for the merge. `git cat-file` also shows the whole tag, with a line such as ` tagger Real Name <real@example.com> 1798737155 +0530` and a signature.

### The push is rejected, and changes nothing

As alice:

```
git log --all > ~/before; git ls-remote origin >> ~/before
git push origin main v1; echo $?
git log --all > ~/after; git ls-remote origin >> ~/after
cmp ~/before ~/after && echo unchanged
```

Expected, with other hashes. The commit `topic` is new too, but shows nothing, so it isn't listed. After the first error, git prints one of its own, then `1`. The last line is `unchanged`.

```
error: nothing was published, because these commits and tags show more about you than your GitTorrent name:
  commit ca25cf727b8e (name): another name or email: Real Name <real@example.com>
  commit 8e2df1defe5e (time): an exact time, the timezone +0530
  commit f1216f159144 (signature): an exact time, the timezone +0530, a signature
  commit 75b50dd9995c (merge): the signed tag that was merged
  tag v1 (43fdc557bb3b): another name or email: Real Name <real@example.com>, an exact time, the timezone +0530, a signature
To clean them, run: gittorrent scrub
```

US-22 tests `gittorrent scrub`. The test peer has printed nothing since its URL.

### Stashes and notes are refused

As alice:

```
echo two > file
git stash
git notes add -m note
git push origin refs/stash; echo $?
git push origin refs/notes/commits; echo $?
```

Expected: both pushes print `1`, after a line that starts with ` ! [remote rejected]` and ends with `(only branches and tags can be published)`. US-14 tests patches.

### New, clean commits are accepted

As alice, go back to the published commit, and make a new one:

```
git reset --hard HEAD~4
git commit --allow-empty -m clean
git push origin main; echo $?
```

Expected: `Published the official state number 2.` and, at the end, `0`, although the first commit still has another name and an exact time. The test peer now prints `Received`, a number and `-offer:`, with `number: 2` below it. It downloads that, so the push also says that another computer has this update too now.

Open a terminal as bob with `scripts/dev-net.sh shell bob`, and use the URL from `init`:

```
git clone '<url>' copy
git -C copy log --format='%an <%ae>, %ad: %s'
```

Expected, with alice's fingerprint and other dates:

```
Alice <rngki2mxiikz7k7bj7k32w27ikbaglqkgidyldxo6jurwb3zrlzq@gittorrent.invalid>, Thu Dec 31 00:00:00 2026 +0000: clean
Real Name <real@example.com>, Thu Dec 31 22:41:48 2026 +0530: first
```

### Clean up

Close the terminals, and stop the test peer with Ctrl+C. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-22: Scrub commits

These steps use alice and bob from US-43. All of this is also tested automatically, by `scrubbed_commits_are_accepted_and_show_nothing_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/scrub.rs`. Start with:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

### Make a push that is rejected

Open a terminal as alice with `scripts/dev-net.sh shell alice`. As in US-21, she has a real name, a signing key and India's time zone, and shares a repo with its original history:

```
export TZ=Asia/Kolkata
ssh-keygen -q -t ed25519 -N '' -C real-key -f ~/key
git config --global user.name 'Real Name'
git config --global user.email real@example.com
git config --global gpg.format ssh
git config --global user.signingKey ~/key
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
gittorrent scrub
```

Expected: the last command prints `There is nothing to scrub: no unpublished commit or tag here shows more about you than your GitTorrent name.` The first commit shows a lot, but it is published already.

Then make a signed commit with another name and an exact time, a clean commit on top of it, and a merge of a signed tag:

```
git switch -c topic
echo two > topic
git add topic
git -c core.hooksPath=/dev/null -c author.name='Real Name' -c author.email=real@example.com commit -S -m revealing
git commit --allow-empty -m clean
git tag -s v1 -m 'version 1'
git switch main
git merge --no-ff -m merge v1
git push origin main v1; echo $?
```

Expected: the push names the commits `revealing` and `merge` and the tag `v1`, says `To clean them, run: gittorrent scrub`, and prints `1`.

### Scrub them

As alice, leave some changes uncommitted. Then note how everything is now, and scrub:

```
echo three > file
echo four > staged
git add staged
git rev-parse main topic v1 > ~/old
git log --topo-order --format=%B main > ~/before; git status >> ~/before; git diff HEAD >> ~/before
gittorrent scrub
git log --topo-order --format=%B main > ~/after; git status >> ~/after; git diff HEAD >> ~/after
cmp ~/before ~/after && echo unchanged
```

Expected, with other hashes. The commit `clean` is listed too, because it builds on one that changed. `first` isn't. The last line is `unchanged`, so the messages and the uncommitted changes are the same as before.

```
Cleaned these commits and tags, which have new hashes now:
  commit 4a54c38e4b06 -> 59d2ea0f8ed9 (revealing)
  commit 1cd4c5d63ea6 -> 7c5d2f5c2bd5 (clean)
  commit 0f5a34ad1b6c -> 2f0f4ad25ae1 (merge)
  tag v1 (b39a7bbe2b0f -> 5fd1ef2f9b0e)
Their files and messages are the same. To publish them, push again.
unchanged
```

Compare the old commits with the new ones, look at what the new ones show, and scrub again:

```
paste -d ' ' ~/old <(git rev-parse main topic v1) | while read old new; do git diff $old $new; done
git cat-file commit main
git cat-file commit topic~
git cat-file tag v1
gittorrent scrub
```

Expected: `git diff` prints nothing. The two commits and the tag show only alice's GitTorrent name and times that end in `+0000`, with no `gpgsig`, `mergetag` or `BEGIN SSH SIGNATURE`. The last command says that there is nothing to scrub.

### The push is accepted

As alice:

```
git push origin main v1; echo $?
git log --format='%H %an: %s'
```

Expected: `Published the official state number 2.` and, at the end, `0`. The commit `first` still has the name `Real Name`.

Open a terminal as bob with `scripts/dev-net.sh shell bob`, and use the URL from `init`:

```
git clone '<url>' copy
git -C copy log --format='%H %an: %s'
```

Expected: the same lines as for alice.

### Where it refuses

As alice, in a repo that isn't shared, and in the middle of a rebase:

```
git init ~/other
cd ~/other
gittorrent scrub; echo $?
cd ~/repo
git stash
git -c sequence.editor='echo break >' rebase -i HEAD~1
gittorrent scrub; echo $?
git rebase --abort
git stash pop
```

Expected: both print an error, then `1`. The first says that this repo has no GitTorrent remote, and the second that `git rebase or git am has stopped halfway here`.

### Clean up

Close the terminals. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-23: Warn about identifying content

These steps use alice and bob from US-43. On alice's node, both the username and the computer's name are `alice`, and the home folder is `/tmp/gittorrent-dev-net/alice/home`. All of this is also tested automatically, by `a_push_asks_before_it_shows_identifying_text_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/warnings.rs`. Start with:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

### Make commits that reveal something

Open a terminal as alice with `scripts/dev-net.sh shell alice`:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
git commit --allow-empty -m first
echo publish | gittorrent init
```

Open a terminal as bob with `scripts/dev-net.sh shell bob`, and use the URL from `init`:

```
git ls-remote '<url>'
```

Then, as alice, give the username and the computer's name different values, so that the warnings for them can be told apart. Make a commit with an email address, the home folder and the computer's name in added lines, the username in a filename, and an email address and a trailer in the message:

```
export USER=real-user LOGNAME=real-user
echo 'mail real@example.com' > file
echo "see $HOME/notes" >> file
echo 'made on alice' >> file
echo x > notes-of-real-user.txt
git add .
git commit -m revealing -m 'Ask me@example.com' --trailer 'Co-authored-by: Real Name <name@example.com>'
```

Make another one with nothing but her GitTorrent name and address:

```
us="Alice <$(git config user.email)>"
echo "by $us" > clean
git add clean
git commit -m clean -m "By $us" --trailer "Reviewed-by: $us"
```

### The push asks first

As alice, push, and type `no`:

```
git push origin main; echo $?
```

Expected, with another hash. The commit `clean` isn't listed. After the last error, git prints one of its own, then `1`.

```
warning: these commits and tags contain text that can show who you are:
  commit 3f0c1f6a3a0e (revealing):
    added line file:2: your home folder /tmp/gittorrent-dev-net/alice/home
    filename notes-of-real-user.txt: your username real-user
    added line file:3: this computer's name alice
    message, line 5: the identity trailer Co-authored-by: Real Name <name@example.com>
    message, line 3: the email address me@example.com
    added line file:1: the email address real@example.com
Another commit on top can't hide it, because the older ones are published too. To change the newest commit, run: git commit --amend. To change older ones, run: git rebase --interactive
To publish all of this anyway, type yes: no
error: the answer wasn't 'yes', so nothing was published
```

Push again and just press Enter. Expected: the same. Then push without a terminal:

```
setsid --wait git push origin main; echo $?
```

Expected: the same warning, but no question. Instead, it says `error: nothing was published, because there is no terminal to ask in whether to go on. To be asked, run this push in a terminal`. At the end is `1`.

As bob, run `git ls-remote '<url>'` again. Expected: the same hashes as before.

### After a yes, it is published

As alice, run `git push origin main; echo $?` once more, and type `yes`. Expected: `Published the official state number 2.` and, at the end, `0`. As bob, `git ls-remote '<url>'` now prints the hash that `git rev-parse main` prints as alice.

What is published causes no more warnings. As alice:

```
git commit --allow-empty -m more
git push origin main; echo $?
```

Expected: `0`, without a warning or a question.

### Clean up

Close the terminals. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-24: Handle existing history

These steps use alice and bob from US-43. All of this is also tested automatically, by `a_founder_chooses_how_to_share_the_history_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/history.rs`. Start with:

```
scripts/dev-net.sh start alice
scripts/dev-net.sh start bob
```

### Make repos with a history

Open a terminal as alice with `scripts/dev-net.sh shell alice`. Make a repo with two branches and a tag, by four people. One file, which was deleted later, has an email address in it. Then copy the repo, to try each choice:

```
export TZ=Asia/Kolkata
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init squash
cd squash
echo one > file
echo 'call real@example.com' > notes
git add .
git -c user.name='Real Name' -c user.email=real@example.com commit -m first
git rm notes
git -c user.name='Other Name' -c user.email=other@example.com commit -m second
git -c user.name='Tag Name' -c user.email=tag@example.com tag -a v1 -m 'version 1'
git switch -c side
echo side > side
git add side
git -c user.name='Side Name' -c user.email=side@example.com commit -m third
git switch main
cd ~
cp -r squash scrub
cp -r squash publish
```

### Nothing is published without a choice

As alice:

```
cd ~/squash
gittorrent init --all; echo $?
```

Press Enter, then type `yes`. Each time, it asks again. Then press Ctrl+D. Expected, with another hash:

```
Reading the history. This takes a while if it is long...
The history that you are about to share names these authors, committers and taggers:
  Other Name <other@example.com> (author, committer)
  Real Name <real@example.com> (author, committer)
  Side Name <side@example.com> (author, committer)
  Tag Name <tag@example.com> (tagger)
warning: these commits and tags contain text that can show who you are:
  commit 52411249d236 (first):
    added line notes:1: the email address real@example.com
Choose how to share this history:
  squash   One new commit for each branch, with its newest files. Leaves out all older commits, and all tags.
  scrub    The same commits and tags, but all under your GitTorrent name, without exact times and signatures. Their messages and files stay the same, their hashes don't.
  publish  Everything as it is, with all of the above. You can't take that back.
Type squash, scrub or publish: 
Nothing is shared until you type one of these words.
Type squash, scrub or publish: yes
Nothing is shared until you type one of these words.
Type squash, scrub or publish: 
error: nothing was shared, because you chose neither squash, scrub nor publish
1
```

Check that nothing has happened:

```
git remote
gittorrent status
```

Expected: `git remote` prints nothing, and the status says `This node has no repos yet.`

Without `--all`, only `main` and its tag would be shared. Run `gittorrent init` and press Ctrl+D. Expected: the same list without `Side Name`.

### Squash

As alice, run this and type `squash`:

```
gittorrent init --all; echo $?
```

Expected: `branch main` and `branch side` are shared, but no tag. With another ID, the output also contains this line, and ends with `0`:

```
The original history is not shared, and stays only in this repo. What was refs/heads/main is now refs/gittorrent/original-88d9eddb/heads/main. To list everything that was kept, run: git for-each-ref refs/gittorrent/original-88d9eddb
```

Open a terminal as bob with `scripts/dev-net.sh shell bob`, and use the URL from `init`:

```
git clone '<url>' squash
cd squash
git log --all --format='%an <%ae>, %cn <%ce>, %ad: %s'
git rev-list --count origin/main
git rev-list --count origin/side
git tag
ls
```

Expected: `git log` shows two commits, both `Initial commit` by alice's GitTorrent name, at midnight UTC. Each branch has `1` commit. There are no tags, and the only file on `main` is `file`.

### The original history stays with alice

As alice, use the name that `init` printed after `is now`:

```
git log --format='%H %an: %s' <name>
git push origin <name>; echo $?
git push origin <name>:refs/heads/old; echo $?
git push --mirror origin; echo $?
git ls-remote origin
```

Expected: `git log` shows the commits `second` and `first` with their real names. Every push prints a line that ends with `(this is the original history, which stays on this computer)`, then `1`. `git ls-remote` shows only `HEAD`, `main` and `side`.

As bob, in `squash`, look for the original commit `second`, with the hash that alice's `git log` printed first:

```
git fetch
git cat-file -e <hash>; echo $?
```

Expected: an error, then a number other than `0`.

### Scrub

As alice, run this and type `scrub`:

```
cd ~/scrub
git log --all --topo-order --format='%T %s' > ~/before
gittorrent init --all; echo $?
git log --branches --tags --topo-order --format='%T %s' | cmp ~/before - && echo unchanged
```

Expected: both branches and the tag `v1` are shared, and `init` again prints where the original history is. The last line is `unchanged`, so the files and messages of all commits are the same.

As bob:

```
cd ~
git clone '<url>' scrub
cd scrub
git log --all --format='%an <%ae>, %cn <%ce>, %ad: %s'
git cat-file tag v1
```

Expected: the commits `first`, `second` and `third`, and the tag, all by alice's GitTorrent name, at midnight UTC. As alice, `git push` with the new name under `refs/gittorrent/` is refused as before.

A scrub doesn't change files or messages: `git show HEAD~:notes` still prints `call real@example.com`, which is why `init` warned about it.

### Publish as it is

As alice, run this and type `publish`:

```
cd ~/publish
git for-each-ref > ~/before
gittorrent init --all; echo $?
git for-each-ref | cmp ~/before - && echo unchanged
git ls-remote origin
```

Expected: `unchanged`, and nothing about an original history. `git ls-remote` prints the same hashes as `cat ~/before`. For the tag, it also prints the commit that the tag is on, in a line that ends with `^{}`.

As bob, `cd ~; git clone '<url>' publish; git -C publish log --all --format='%H %an'` shows the real names, with the same hashes as `git log --all --format='%H %an'` as alice.

### Clean up

Close the terminals. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-14: Submit a patch

These steps use alice, bob and carol from US-43 and the test peer from US-44. All of this is also tested automatically, by the tests `a_patch_reaches_other_nodes_and_changes_nothing_official_through_tor` and `a_bad_patch_is_never_stored_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/patches.rs` and `crates/cli/tests/test_peer.rs`. Start with:

```
scripts/dev-net.sh start
```

### Share a repo

Open a terminal as alice with `scripts/dev-net.sh shell alice`:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
echo one > file
git add file
git commit -m first
echo publish | gittorrent init
git ls-remote origin > ~/before
```

Open terminals as bob and as carol in the same way. In both, use the URL from `init`:

```
git clone '<url>' copy
cd copy
git ls-remote origin > ~/before
gittorrent status | grep Stored
```

Expected at the end: `Stored patches:  0`.

### A patch needs an identity

As bob, who has none yet:

```
echo two >> file
git commit -am 'Improve it'
git push origin HEAD:refs/patches/new; echo $?
```

Expected: this error, then one of git's own and `1`.

```
error: a patch needs an identity, and there is none yet. To create one, run: gittorrent identity create
```

### The checks and warnings for a push apply

As bob:

```
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
git push origin HEAD:refs/patches/new; echo $?
```

Expected: `1` again, after an error like this. The commit is from before he had an identity, so it is by a placeholder.

```
error: nothing was published, because these commits and tags show more about you than your GitTorrent name:
  commit 3b7816f58cf7 (Improve it): another name or email: anonymous <anonymous@gittorrent.invalid>
To clean them, run: gittorrent scrub
```

Clean it. Then add an email address, and type `no` when the push asks:

```
gittorrent scrub
echo 'mail real@example.com' >> file
git commit -am mail
git push origin HEAD:refs/patches/new; echo $?
```

Expected at the end, with another hash:

```
warning: these commits and tags contain text that can show who you are:
  commit 58d7cab96cdf (mail):
    added line file:3: the email address real@example.com
Another commit on top can't hide it, because the older ones are published too. To change the newest commit, run: git commit --amend. To change older ones, run: git rebase --interactive
To publish all of this anyway, type yes: no
error: the answer wasn't 'yes', so nothing was published
```

After that, there is an error of git's own and `1`. `gittorrent status` still shows `Stored patches:  0` on all three nodes.

### Submit it

As bob, remove that commit, and push the other one:

```
git reset --hard HEAD~
git push origin HEAD:refs/patches/new; echo $?
```

Expected, with another ID and the URL from `init`:

```
Submitted the patch 8322adb0e209368bdac126e38785b82bfa9b4fa0fad715110e6b2ee85341050a.
It will be sent to others in about 23 minutes, at 2027-01-01 22:41:07 UTC. Until then, nobody else can see it, so that it is harder to tell when you were online. If this computer is off or offline then, it is sent some time after that changes.
To send it now, run: gittorrent patch send 8322adb0e209368bdac126e38785b82bfa9b4fa0fad715110e6b2ee85341050a
To gittorrent://c12d7e231bd4e91039befbafc8531c0e52247687cda03ca69d76ac69a475522e?peer=4bir6s4e7h4rphs6kvjkqydh7fsla3j3vplwn52qfjqc6fwkojyxpbid.onion
 * [new reference]   HEAD -> refs/patches/new
0
```

US-29 tests the delay. To skip it here, run the command that the push printed, with the ID:

```
gittorrent patch send <id>
```

Expected, after a few minutes at most: `Another computer has this patch too now, so others can get it even while this one is off.`

As alice and as carol:

```
git fetch
gittorrent status | grep Stored
ls ~/.local/share/gittorrent/repos/*/patches
```

Expected: `Stored patches:  1`, then three files, one of which is named after the ID. Bob's node offers the patch only to nodes that it knows. If one of them still shows `0`, run its `git fetch` again after a minute.

### Nothing official has changed

As each of the three:

```
git ls-remote origin | cmp ~/before - && echo unchanged
gittorrent status | grep 'Official state'
```

Expected: `unchanged`, and still `number 1`. As bob, try to change something official, and to submit something else than one new patch:

```
git push origin HEAD:main; echo $?
git push origin HEAD:refs/patches/new HEAD:side; echo $?
git push origin HEAD:refs/patches/0123; echo $?
```

Expected: three errors, each followed by one of git's own and `1`:

```
error: you aren't a maintainer of this repo, so you can't change its branches and tags. To propose your commits to the maintainers, push them to refs/patches/new. To share your own version as a new repo, remove this remote, then run: gittorrent init
error: a patch has to be submitted by itself, so nothing was published. Push everything else separately
error: only a new patch can be submitted, by pushing a commit to refs/patches/new
```

`git ls-remote origin | cmp ~/before - && echo unchanged` still prints `unchanged`.

### Bad patches are never stored

In a normal terminal, run the test peer with the URL from `init`, in quotes. It offers a patch whose title was changed after its author signed it:

```
scripts/dev-net.sh testpeer --misbehave changed-patch '<url>'
```

Once it prints a command to clone from it, run that as carol, with `~/changed` instead of `copy` at the end. Then, as carol:

```
gittorrent status
```

Expected: the clone works, because everything official is genuine. The status still shows `Stored patches:  1`, and this at the end, with the address of the test peer. If it isn't there yet, run `git -C ~/changed fetch` and look again.

```
Recent problems:
  2026-12-31 22:05:15 UTC  repo c12d7e231bd4e91039befbafc8531c0e52247687cda03ca69d76ac69a475522e: dropped the peer 7nh7pmq6yoqrndh6q5dl67m4wbaxmg2zneyb5o5oskybkhm3vs4rbdqd.onion: it sent a patch that isn't a valid one for this repo, or that was changed after its author signed it
```

The test peer has printed a line that starts with `Sending a changed patch: the title of`. Stop it with Ctrl+C.

Do the same with `--misbehave revealing-patch` and `~/revealing`. That patch is signed correctly, but its commit has a made-up name, an exact time and a time zone, which US-21 would reject. Expected: the test peer prints `Sending a patch with a revealing commit:`, and carol's status still shows `Stored patches:  1`, and one more problem. It has another hash and doesn't repeat the name:

```
it sent a patch that shows more than its author's GitTorrent name: the commit 5b0c0f0e7a1d (Improve it) has another name or email, an exact time, a timezone
```

### Only Tor was used

In a normal terminal:

```
for node in alice bob carol; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals, and stop the test peer with Ctrl+C. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-15: List patches

These steps use alice, bob and carol from US-43 and the test peer from US-44. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. All of this is also tested automatically, by `a_maintainer_lists_patches_that_came_while_their_node_was_off_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/patches.rs` and `crates/cli/tests/test_peer.rs`. Start with:

```
scripts/dev-net.sh start
```

### Share a repo

Open a terminal as alice with `scripts/dev-net.sh shell alice`:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
git commit --allow-empty -m first
echo publish | gittorrent init
gittorrent patch list
```

Expected at the end:

```
There are no unmerged patches. To look for new ones, run: git fetch
```

Open a terminal as carol in the same way. She uses the nickname that bob will have too. Use the URL from `init`:

```
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
git clone '<url>' copy
cd copy
gittorrent status
```

Note the address in the URL that carol's `status` shows. Once others can reach it, her node tells alice's about it. As alice, run this until it lists that address under `Peers:`, which takes a few minutes at most:

```
gittorrent status --verbose
```

Then open a terminal as bob:

```
printf 'Bob\nsecret\nsecret\n' | gittorrent identity create
git clone '<url>' copy
cd copy
gittorrent status --verbose
```

Expected: `Peers:` lists carol's address too. Without alice's node, the two of them have only each other. So as carol, run the last command until it lists the address in the URL that bob's `status` shows, which again takes a few minutes at most.

### Submit patches while alice's node is off

In a normal terminal:

```
scripts/dev-net.sh stop alice
```

As bob, submit a patch with two commits. The newest one has a message of several lines, and control characters that would turn text red and clear the screen:

```
git commit --allow-empty -m older
git commit --allow-empty -m "$(printf 'Improve \033[31m\033[2Jit\n\nMore about it')"
git push origin HEAD:refs/patches/new
```

Expected: `Submitted the patch`, then an ID. Send it now with the command that the push printed, `gittorrent patch send <id>`. Expected: it says that another computer has this patch too now. That is carol's.

As carol, submit another one:

```
git commit --allow-empty -m 'Fix a typo'
git push origin HEAD:refs/patches/new
```

Expected: `Submitted the patch` with another ID. Send this one in the same way, which gives it to bob's node. Then stop that one as well, in a normal terminal:

```
scripts/dev-net.sh stop bob
```

### Alice lists them once she is back

In a normal terminal:

```
scripts/dev-net.sh start alice
```

Open a new terminal as alice:

```
cd repo
git fetch
gittorrent patch list
```

Expected, with other IDs and fingerprints, and perhaps in another order, because they are sorted by ID:

```
2 unmerged patches:

Patch 0e042eeec4046f7134bb7b29ca8638ebb79b62a2ea4a8f3d03a06fbd739fe169
  Title:       Improve \u{1b}[31m\u{1b}[2Jit
  Nickname:    Bob
  Fingerprint: ejry63poyz5dpr67j3ajcdkbseob3udgoocq3ek455j4h5dotp7a

Patch 6a0e3adc0a3868bf99015a88d6933cfa2d5295b10bbcd64036dd0556d80b5611
  Title:       Fix a typo
  Nickname:    Bob
  Fingerprint: aidszduxhtv2h5mqkew5ghgaldpgepho7bprhsgs6wh3ime4veha
```

If one is missing, run `git fetch` again after a minute. The IDs are those that the pushes printed. Although bob's node is off, his patch is there, because carol's node passed it on. Neither `older` nor `More about it` is shown, and nothing is red. Only the fingerprints tell the two authors apart. `gittorrent identity show` prints the same one on the node of each author. To run it as bob, start his node again with `scripts/dev-net.sh start bob`.

### Control characters in a nickname

GitTorrent lets nobody choose such a nickname, but a modified program could send one. In a normal terminal, run the test peer with the URL that alice's `gittorrent status` shows, in quotes:

```
scripts/dev-net.sh testpeer --misbehave confusing-patch '<url>'
```

Once it prints its own URL, use that as alice:

```
git fetch '<url of the test peer>'
gittorrent patch list
```

Expected: the test peer prints a line that starts with `Sending a patch with control characters:`. Alice's list starts with `3 unmerged patches:` and includes this. The screen isn't cleared, nothing is red, and no text is reversed. If it isn't there yet, run both commands again.

```
  Title:       Hidden\r\u{1b}[2J\u{1b}[HShown\u{202e}txet
  Nickname:    \u{1b}[31mAlice\u{7}\u{1b}[0m
```

Stop the test peer with Ctrl+C.

### A merged patch isn't listed any more

Until US-16 works, alice can merge only a patch of her own. As alice:

```
git commit --allow-empty -m Mine
git push origin HEAD:refs/patches/new
gittorrent patch list | grep Mine
```

Expected: `grep` prints `  Title:       Mine`. Send the patch with the command that the push printed, `gittorrent patch send <id>`, so that carol gets it. Then merge it:

```
git push origin main
gittorrent patch list | grep Mine; echo $?
```

Expected: `grep` prints nothing, and then there is `1`. As carol, `git fetch` and `gittorrent patch list | grep Mine; echo $?` print `1` at the end too, and her list still has the other patches.

### Where it can't list anything

As alice, in a folder that isn't in a git repo, then in a repo that isn't shared:

```
cd ~
gittorrent patch list; echo $?
git init other
cd other
gittorrent patch list; echo $?
```

Expected: two errors, each followed by `1`:

```
error: this folder isn't in a git repo. Go to the repo's folder, or create a repo with: git init
error: this repo has no GitTorrent remote, so there are no patches for it
```

### Only Tor was used

In a normal terminal:

```
for node in alice bob carol; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals, and stop the test peer with Ctrl+C. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```

## US-29: Hide when and where I publish

These steps use alice, bob and carol from US-43 and the test peer from US-44. If `/tmp/gittorrent-dev-net` exists, run `scripts/dev-net.sh stop` and delete it. All of this is also tested automatically, by the tests `a_patch_waits_and_never_shows_who_sent_it_through_tor`, `an_official_push_is_sent_at_once_but_hides_its_source_through_tor` and `a_waiting_patch_is_sent_by_itself_through_tor` in `crates/cli/tests/dev_net.rs` and, without Tor, by `crates/cli/tests/sending.rs`. Start with:

```
scripts/dev-net.sh start
```

### Share a repo

Open a terminal as alice with `scripts/dev-net.sh shell alice`:

```
printf 'Alice\nsecret\nsecret\n' | gittorrent identity create
git init repo
cd repo
git commit --allow-empty -m first
echo publish | gittorrent init
```

Open terminals as bob and as carol in the same way. In both, use the URL from `init`:

```
printf 'Me\nsecret\nsecret\n' | gittorrent identity create
git clone '<url>' copy
cd copy
```

### A patch waits, and the push says how long

As bob, and type `secret` when asked:

```
git commit --allow-empty -m 'Improve it'
git push origin HEAD:refs/patches/new
gittorrent status
```

Expected, with another ID, time and number of minutes, which is from 5 to 60:

```
Submitted the patch 8322adb0e209368bdac126e38785b82bfa9b4fa0fad715110e6b2ee85341050a.
It will be sent to others in about 23 minutes, at 2027-01-01 22:41:07 UTC. Until then, nobody else can see it, so that it is harder to tell when you were online. If this computer is off or offline then, it is sent some time after that changes.
To send it now, run: gittorrent patch send 8322adb0e209368bdac126e38785b82bfa9b4fa0fad715110e6b2ee85341050a
```

`status` shows the same ID and time after `Waiting patch:`. `gittorrent patch list` lists the patch as bob. As carol:

```
git fetch
gittorrent patch list
```

Expected: `There are no unmerged patches. To look for new ones, run: git fetch`

If the patch is due within the next few minutes, submit another one in the same way, and use that one's ID below.

### The sender's node doesn't offer it

Copy the URL from bob's `gittorrent status`. In a normal terminal:

```
scripts/dev-net.sh testpeer --ask '<bob's url>'
```

Expected at the end:

```
It offers the official state number 1.
It offers no patches.
```

### Whoever gets it doesn't learn where it came from

Now only the test peer can take the patch. It won't tell anyone that it has it. In a normal terminal:

```
scripts/dev-net.sh stop alice
scripts/dev-net.sh stop carol
scripts/dev-net.sh testpeer --misbehave kept-offers '<bob's url>'
```

Once it prints its own URL, let bob's node know it, and send the patch. As bob:

```
git ls-remote '<test peer's url>'
gittorrent patch send <id>; echo $?
```

Expected, after a few minutes at most, this and `1`:

```
error: others who share this repo can be reached, but none of them took the patch, so it is still waiting. This computer tries again within 20 minutes, and after that again and again
```

The test peer has printed a line that starts with `Took the patch` and ends with `but never tells others that it has it.` It printed the folder with everything that it received when it started. In a normal terminal, search that for the address after `?peer=` in bob's URL:

```
ls <folder>
grep -rl <bob's address> <folder>
```

Expected: `ls` lists an `-offer`, a `-patch`, a `-manifest` and a `-chunk`. `grep` prints nothing, or only files with `-announcement` in their names. Every node that shares a repo announces its address, and says nothing about patches there.

Stop the test peer with Ctrl+C. Run `scripts/dev-net.sh testpeer --ask '<bob's url>'` again. Expected: still `It offers no patches.`, because nobody offered the patch back.

### Without anyone else, a patch still waits

As bob, run `gittorrent patch send <id>; echo $?` again. Expected, after a few minutes at most, this and `1`:

```
error: nobody who shares this repo can be reached, so the patch is still waiting. This computer tries again within 20 minutes, and after that again and again
```

`testpeer --ask` still prints `It offers no patches.`

### Once someone else has it, everyone can see it

In a normal terminal, run `scripts/dev-net.sh start alice`. As bob, run `gittorrent patch send <id>` again. Expected: `Another computer has this patch too now, so others can get it even while this one is off.` Now `testpeer --ask` prints `It offers the patch` with the ID.

Run `scripts/dev-net.sh start carol`. Open a new terminal as carol, and run `cd copy`, `git fetch` and `gittorrent patch list`. Expected: the patch with the title `Improve it`. If it isn't there yet, run both commands again.

### Each patch has its own circuit

As bob:

```
gittorrent status --verbose
```

Expected: under `Tor circuits in the last hour:`, one or more lines say `giving others the patch`, the ID and `, which was submitted here`. The first column of each of them has an ID that no other line has, neither for this patch nor for `answering a peer`, `getting the official state` or anything else.

### An official push is sent at once

Now only the test peer can take alice's push. In a normal terminal, with the URL from alice's `init`:

```
scripts/dev-net.sh stop bob
scripts/dev-net.sh stop carol
scripts/dev-net.sh testpeer --misbehave kept-offers '<url>'
```

Once it prints its own URL, open a new terminal as alice:

```
cd repo
git fetch '<test peer's url>'
gittorrent status --verbose
```

Run the last command again until it lists the test peer's address with `not connected now`. Before that, alice's node doesn't know yet that it can give a push to the test peer. Then push, and type `secret` when asked:

```
git commit --allow-empty -m second
git push origin main
gittorrent status
```

Expected, after a few minutes at most, with git's own lines in between:

```
Published the official state number 2.
Others can see when this was published, because changes to official branches and tags are sent at once.
Giving it to others who share this repo. This can take a few minutes...
Only this computer has this update so far. Others who share the repo can be reached, but none of them took it. Until one does, this computer doesn't offer it either, because that would show who made it. It tries again within 20 minutes, and after that again and again.
```

`status` shows the official state `number 2`, and below it `Offered state:   number 1, until someone else offers number 2`. Stop the test peer with Ctrl+C. In a normal terminal:

```
scripts/dev-net.sh testpeer --ask '<url>'
```

Expected: `It offers the official state number 1.` Alice's node tries again within 20 minutes, and then it offers the new one, because nobody else can be reached any more. If it has done so already, this prints `number 2`.

As alice, push again while nobody else is there:

```
git commit --allow-empty -m third
git push origin main
```

Expected: the last line is `Only this computer has this update so far, because nobody else who shares the repo can be reached. Others can get it whenever this computer is on and connected.` Now `testpeer --ask` prints `It offers the official state number 3.`

Run `scripts/dev-net.sh start bob`. Open a new terminal as bob, and run `cd copy` and `git fetch` there. Once `gittorrent status` as bob says `Tor:    connected`, run `git fetch '<bob's url>'` as alice, and then `gittorrent status --verbose` until it lists bob's address with `not connected now`. If it doesn't within a minute, run both again. Then push a fourth commit as alice in the same way. Expected: the last line says that another computer has this update too now. As alice, `gittorrent status --verbose` has lines with `giving others the official state number 2, which was pushed here` and the same for `number 4`. Each has a circuit ID that no other line has. There can be none for `number 3`, because nobody was there.

### A patch is sent by itself

With `--fast`, a patch waits 30 to 90 seconds instead of 5 to 60 minutes. In a normal terminal:

```
scripts/dev-net.sh stop
scripts/dev-net.sh start --fast
```

Open new terminals as bob and carol, and run `cd copy` in both. As bob, and type `secret` when asked:

```
git commit --allow-empty -m 'By itself'
git push origin HEAD:refs/patches/new
```

As carol, run this again and again:

```
git fetch; gittorrent patch list | grep 'By itself'; date -u
```

Expected: nothing but the time at first. Soon after the time that the push printed, carol's list has the patch, and `gittorrent status` as bob has no `Waiting patch:` any more.

### The daemon is stopped when it is due

As bob, submit a commit with the message `While off` in the same way, and note the time that the push prints. Stop his node before then, in a normal terminal:

```
scripts/dev-net.sh stop bob
```

Once that time is over, the same command as carol, with `While off`, prints only the time. Then:

```
scripts/dev-net.sh start --fast bob
```

Expected: carol's list has the patch after a minute or two. It isn't sent right away, because others could then tell when bob came back. In a new terminal as bob, `gittorrent status` shows the new time until then.

### Nobody can be reached when it is due

As bob, run `cd copy`, and submit a commit with the message `While offline`. Then cut his internet before it is due, in a normal terminal:

```
scripts/dev-net.sh offline bob
```

A few minutes later, run `gittorrent status` as bob. Expected: a later time after `Waiting patch:`, and this under `Recent problems:` with the ID of the patch:

```
couldn't send the patch 8322adb0e209368bdac126e38785b82bfa9b4fa0fad715110e6b2ee85341050a yet, because nobody who shares the repo could be reached
```

Carol's list doesn't have it. Run `scripts/dev-net.sh online bob`. Expected: after a few minutes, it does.

### Only Tor was used

In a normal terminal:

```
for node in alice bob carol testpeer; do scripts/dev-net.sh traffic $node | tail -n +2 | grep -v ' TCP *yes '; done
```

Expected: nothing.

### Clean up

Close the terminals, and stop the test peer with Ctrl+C. Then:

```
scripts/dev-net.sh stop
rm -r /tmp/gittorrent-dev-net
```
