# Testing GitTorrent by hand

These steps check every acceptance criterion in [USER_STORIES.md](../USER_STORIES.md) without reading or changing the code. Run all commands from the project folder.

## Setup

GitTorrent runs on Linux. On Ubuntu:

1. Install git and a C compiler: `sudo apt install git build-essential`
2. Install Rust 1.92 or newer, following <https://rustup.rs>.
3. Install the lint tool: `rustup component add clippy`
4. Install the vulnerability checker: `cargo install cargo-audit --locked`

To build GitTorrent, run `cargo build --release`. The program is then `target/release/gittorrent`. For now it only prints its version.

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
Ignored vulnerabilities: none
All checks passed.
0
```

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

Expected: every check passes, and the output ends with:

```
Ignored vulnerabilities:
  RUSTSEC-2021-0003: only a test
All checks passed.
0
```

Remove the entry:

```
sed -i '/RUSTSEC-2021-0003/d' .cargo/audit.toml
```
