# Testing GitTorrent by hand

These steps check every acceptance criterion in [USER_STORIES.md](../USER_STORIES.md) without reading or changing the code. Run all commands from the project folder.

## Setup

GitTorrent runs on Linux. On Ubuntu:

1. Install git and a C compiler: `sudo apt install git build-essential`
2. Install Rust 1.92 or newer, following <https://rustup.rs>.
3. Install the lint tool: `rustup component add clippy`
4. Install the vulnerability checker: `cargo install cargo-audit --locked`
5. Install what the test nodes need: `sudo apt install passt nftables tcpdump curl`

Build GitTorrent, and let this terminal find the program:

```
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

`gittorrent --version` then prints `gittorrent 0.1.0`.

The checks need an internet connection, because `cargo audit` downloads the current list of known vulnerabilities.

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

The first run takes several minutes, because it builds Tor's libraries.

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

Keys aren't encrypted until US-06, so use only made-up identities. These steps use two throwaway data folders as nodes A and B, which keeps them away from any identity of your own. Start with:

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

Afterwards, `gittorrent identity show` still says that there is no identity.

### Create and show an identity

```
gittorrent identity create; echo $?
```

Type `Alice B-c_d.9`, which uses every kind of character allowed. Expected, with a different fingerprint:

```
Choose a nickname that you don't use anywhere else. Reusing one can link
your work here to your other accounts. You can't change it later.
Nickname: Alice B-c_d.9
Created your identity.
Nickname:    Alice B-c_d.9
Fingerprint: 5sns6namqtxilhqszlasdviclonhmpacqz3ofocihanqecacamqa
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

Type `Alice B-c_d.9` again. Expected: the nickname is the same as on A, but the fingerprint is different.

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
echo Alice | gittorrent identity create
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
gittorrent init; echo $?
git remote -v
```

Expected, with a different ID and onion address in the URL. `main` and `v1` are listed, but not `side` and `v2`:

```
Preparing it for others to download. This takes a while if it is large...
Shared this repo:
  branch main
  tag    v1
URL: gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion
To clone it, run: git clone 'gittorrent://4301de13a4183e478dfd48110a5c67051f55f98df76a514c40680c51168c7676?peer=g5vhwoxdr6qm33n54upmebzxqtfh47bika3xduzdgmqee5vexidqwoid.onion' repo-4301de13
Added the URL as the remote 'origin'.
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
gittorrent init --all; echo $?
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

The same criteria, and those of US-27 and US-03, are also tested automatically. Those tests start nodes of their own and use the internet and the real Tor network, so `scripts/check.sh` skips them. After changing `scripts/dev-net.sh` or anything that uses the network, run: `cargo test --test dev_net -- --ignored`. It takes about 5 minutes.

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
echo Bob | gittorrent identity create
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
curl -s -o /dev/null -m 10 https://example.com && echo website: yes || echo website: no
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
echo Alice | gittorrent identity create
for repo in one two; do
    git init $repo
    git -C $repo commit --allow-empty -m "first in $repo"
    (cd $repo && gittorrent init)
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
echo Alice | gittorrent identity create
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
gittorrent init --all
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

Expected, usually within two minutes, with another speed. The third line counts up while it downloads:

```
Cloning into 'copy'...
Connecting through Tor. This can take a minute...
Receiving objects: 100% (7/7), 2.86 MiB | 95.00 KiB/s, done.
Downloaded 3.0 MB from 1 peer.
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
