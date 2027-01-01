#!/usr/bin/env bash
# Runs three separate nodes on this computer, for trying things by hand.
#
#   scripts/dev-net.sh start [<node>]      build GitTorrent, start alice, bob and carol, or one of them
#   scripts/dev-net.sh start --fast [<node>]  the same, but with shorter waits
#   scripts/dev-net.sh stop [<node>]       stop all of them or one, but keep their files
#   scripts/dev-net.sh shell <node>        open a terminal as that node
#   scripts/dev-net.sh offline <node>      cut its internet connection
#   scripts/dev-net.sh online <node>       connect it again
#   scripts/dev-net.sh block-tor <node>    block only the known Tor relays
#   scripts/dev-net.sh unblock-tor <node>  unblock them
#   scripts/dev-net.sh traffic <node>      list what it contacted since it started
#   scripts/dev-net.sh testpeer <url>      join a repo as a peer that shows all it receives
#   scripts/dev-net.sh testpeer --misbehave <name> <url>  the same, but misbehave
#   scripts/dev-net.sh testpeer --ask <url>  list the state and patches that the node there offers
#   scripts/dev-net.sh testpeer --compare <url-1> <url-2>  look for anything that links two repos on one node
#   scripts/dev-net.sh testpeer --list     list the ways in which it can misbehave
#
# Their files are in /tmp/gittorrent-dev-net, or the folder set with
# GITTORRENT_DEV_NET. Delete it after `stop` to start again with empty nodes.
#
# Each node runs in Linux namespaces of its own, which need no root. pasta gives
# them internet access. The first process in them is `run-node` below, and
# killing it ends every process of that node, including its GitTorrent daemon.
set -uo pipefail

nodes=(alice bob carol)
# The test peer is like a node, but runs only while the command `testpeer` does.
declare -A addresses=([alice]=10.77.0.11 [bob]=10.77.0.12 [carol]=10.77.0.13 [testpeer]=10.77.0.14)
router=10.77.0.1 # also the nodes' DNS server. pasta passes the lookups on.
relays_url='https://onionoo.torproject.org/details?type=relay&fields=or_addresses'

fail() {
    echo "error: $*" >&2
    exit 1
}

# --- Starting and stopping

need() { # <tool> <Ubuntu package>
    command -v "$1" >/dev/null || fail "$1 isn't installed. To install it, run: sudo apt install $2"
}

# Prints the ID of a node's first process, or fails if the node isn't running.
node_pid() { # <node>
    local pid args
    for pid in $(pgrep -u "$UID" -x bash); do
        mapfile -d '' -t args 2>/dev/null <"/proc/$pid/cmdline" || continue
        if [[ ${args[*]:2} == "run-node $1 $state" ]]; then
            echo "$pid"
            return
        fi
    done
    return 1
}

start_node() { # <node> [--fast]
    local dir=$state/$1
    if node_pid "$1" >/dev/null; then
        if [[ -e $dir/fast && ${2:-} != --fast ]]; then
            fail "$1 is already running with --fast. To change that, first run: scripts/dev-net.sh stop $1"
        elif [[ ! -e $dir/fast && ${2:-} == --fast ]]; then
            fail "$1 is already running without --fast. To change that, first run: scripts/dev-net.sh stop $1"
        fi
        echo "$1 is already running, with the IP address ${addresses[$1]}"
        return
    fi
    if [[ ! -d $dir/home ]]; then
        mkdir -p "$dir/home" || exit 1
        printf '[user]\n\tname = %s\n\temail = %s@example.com\n[init]\n\tdefaultBranch = main\n' \
            "$1" "$1" >"$dir/home/.gitconfig"
        echo "PS1='$1:\w$ '" >"$dir/home/.bashrc"
    fi
    # The old log would say below that the node's traffic is being recorded already.
    rm -f "$dir/traffic.pcap" "$dir/fast" "$dir/log"
    # Everything that runs as this node looks for this file.
    [[ ${2:-} != --fast ]] || touch "$dir/fast" || exit 1

    # The options after the addresses keep the node away from services that listen
    # only on this computer, and keep the node's own services off this computer.
    setsid --wait pasta --foreground --config-net --ns-ifname eth0 --ipv4-only \
        --address "${addresses[$1]}" --netmask 24 --gateway "$router" --dns-forward "$router" \
        --no-map-gw --tcp-ports none --udp-ports none --tcp-ns none --udp-ns none \
        -- /bin/bash "$PWD/scripts/dev-net.sh" run-node "$1" "$state" \
        >"$dir/log" 2>&1 </dev/null &
    local pasta=$! tries
    for ((tries = 0; tries < 100; tries++)); do
        # tcpdump says this once it records the node's traffic.
        if grep -q '^tcpdump: listening on' "$dir/log"; then
            echo "$1 started, with the IP address ${addresses[$1]}"
            return
        fi
        kill -0 "$pasta" 2>/dev/null || break
        sleep 0.1
    done
    stop_node "$1" >/dev/null
    cat "$dir/log" >&2
    fail "$1 didn't start, for the reason above"
}

stop_node() { # <node>
    local pid tries
    if ! pid=$(node_pid "$1"); then
        echo "$1 isn't running"
        return
    fi
    kill -KILL "$pid"
    for ((tries = 0; tries < 100; tries++)); do
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "$1 stopped"
            return
        fi
        sleep 0.1
    done
    fail "$1 didn't stop"
}

prepare() { # <cargo option>...
    need pasta passt
    need nft nftables
    need tcpdump tcpdump
    need curl curl
    # Other users can create folders in /tmp too, so make sure that this is ours.
    [[ -d $state ]] || mkdir -m 700 "$state" || exit 1
    [[ -O $state && ! -L $state ]] || fail "$state belongs to someone else"
    env -u CARGO_BUILD_TARGET CARGO_TARGET_DIR=target cargo build --release "$@" || exit 1
}

start() { # <node>...
    prepare
    local node
    for node in "$@"; do start_node "$node"; done
}

# These programs have a folder of their own, so that nobody takes them for a
# release.
start_fast() { # <node>...
    prepare --target-dir target/fast --features test-fast
    local node
    for node in "$@"; do start_node "$node" --fast; done
    target/fast/release/gittorrent daemon times
}

stop() { # <node>...
    local node
    for node in "$@"; do stop_node "$node"; done
}

# --- Inside a node's namespaces

# Sets up the node, then runs until its traffic can't be recorded any more, so
# that nothing a node does is ever missing from the record.
run_node() { # <node>
    set -e
    local dir=$state/$1 resolv_conf recorder
    hostname "$1"

    # Hides the sockets of this computer's own services. Through them, a node
    # could look up a hostname without any traffic of its own, or reach the
    # developer's keys.
    resolv_conf=$(realpath -m /etc/resolv.conf)
    mount -t tmpfs -o mode=755 tmpfs /run
    if [[ ! -e $resolv_conf ]]; then
        mkdir -p "$(dirname -- "$resolv_conf")"
        touch "$resolv_conf"
    fi
    echo "nameserver $router" >"$dir/resolv.conf"
    mount --bind "$dir/resolv.conf" "$resolv_conf"

    # Hiding those also hides services that look up users. Asking them would now
    # fail, instead of finding that there is no such user.
    sed -E 's/^((passwd|group):).*/\1 files/' /etc/nsswitch.conf >"$dir/nsswitch.conf"
    mount --bind "$dir/nsswitch.conf" /etc/nsswitch.conf

    # Nodes have no IPv6 internet, but need a route, or attempts to use it would
    # fail before they could be recorded.
    if [[ -e /proc/sys/net/ipv6 ]]; then
        echo 1 >/proc/sys/net/ipv6/conf/eth0/disable_ipv6
        ip -6 address add fd77::1/128 dev lo
        ip -6 route add default dev lo
    fi

    # The first packet of each connection is recorded before any rule blocks it.
    nft -f - <<EOF
table inet dev_net {
    set relays { type ipv4_addr . inet_service; }
    chain offline {}
    chain block_tor {}
    chain incoming {
        type filter hook input priority 0;
        iif lo accept
        jump offline
    }
    chain outgoing {
        type filter hook output priority 0;
        fib daddr type local accept
        ct state != established log group 1 queue-threshold 1
        meta nfproto ipv6 meta l4proto tcp reject with tcp reset
        meta nfproto ipv6 reject
        ip daddr 10.77.0.0/24 ip daddr != $router drop
        jump offline
        jump block_tor
    }
}
EOF
    tcpdump -Z root -U -i nflog:1 -w "$dir/traffic.pcap" &
    recorder=$!
    until grep -q '^tcpdump: listening on' "$dir/log"; do
        kill -0 "$recorder"
        sleep 0.1
    done
    if [[ $1 != testpeer ]]; then
        as_user "$1"
        "${as_user[@]}" gittorrent daemon run &
    fi
    wait "$recorder"
}

# Sets `as_user` to what runs a command as the node's user, with only the node's
# own settings.
as_user() { # <node>
    # The node looks like root to itself, so setpriv takes away root's powers.
    # Otherwise it could unblock itself. ping needs net_raw. The last setting is
    # for Tor, which would refuse to use the node's folder, because the folders
    # above it seem to belong to a stranger.
    local programs=$PWD/target/release
    [[ ! -e $state/$1/fast ]] || programs=$PWD/target/fast/release
    as_user=(
        setpriv --bounding-set=-all,+net_raw --inh-caps=-all
        env -i HOME="$state/$1/home" USER="$1" LOGNAME="$1" SHELL=/bin/bash
        PATH="$programs:$PATH" TERM="${TERM:-dumb}" LANG="${LANG:-C.UTF-8}"
        GIT_CONFIG_NOSYSTEM=1 ARTI_FS_DISABLE_PERMISSION_CHECKS=true
    )
}

in_node() { # <node> [<nsenter option>...] <command>...
    local pid
    pid=$(node_pid "$1") || fail "$1 isn't running. To start it, run: scripts/dev-net.sh start"
    # Only the command's own errors are shown, not bash's message when it is killed.
    { nsenter --target "$pid" --user --mount --uts --ipc --net --pid --preserve-credentials \
        "${@:2}" 2>&3 3>&-; } 3>&2 2>/dev/null
}

# Without a terminal, this runs the commands it gets as input.
shell() { # <node>
    local terminal status
    terminal=$(stty -g 2>/dev/null)
    as_user "$1"
    in_node "$1" --wd="$state/$1/home" "${as_user[@]}" /bin/bash
    status=$?
    node_pid "$1" >/dev/null || echo "$1 was stopped" >&2
    if [[ -n $terminal ]]; then
        # If the node was stopped, its shell had no chance to do this.
        trap '' TTOU
        stty "$terminal"
    fi
    return "$status"
}

# --- The test peer

# Runs until it fails or Ctrl+C stops it.
testpeer() { # <option or URL>...
    prepare --package gittorrent-testpeer
    local program=(gittorrent-testpeer --dev-net "$state" "$@") argument
    for argument in "$@"; do
        # These need no network.
        [[ $argument != --list && $argument != --help && $argument != -h ]] || exec "target/release/${program[@]}"
    done
    ! node_pid testpeer >/dev/null ||
        fail "the test peer is already running. To stop it, press Ctrl+C in its terminal, or run: scripts/dev-net.sh stop testpeer"
    trap 'stop_node testpeer >/dev/null' EXIT
    start_node testpeer
    as_user testpeer
    in_node testpeer "${as_user[@]}" "${program[@]}"
    local status=$?
    node_pid testpeer >/dev/null || echo "the test peer was stopped" >&2
    return "$status"
}

# --- Tor relays

# Finds addresses with ports, such as "192.0.2.1:9001" or "[2001:db8::1]:443".
find_addresses() {
    grep -oE '"(\[[0-9a-f:.]+\]|[0-9.]+):[0-9]+"' | tr -d '"'
}

# Lists the relays that Arti contacts first, before it knows any others. They are
# part of its source code. Some have left the Tor network since.
arti_relays() {
    local source
    source=$(cargo metadata --format-version 1 |
        grep -oE '"manifest_path":"[^"]*/tor-dircommon-[^"/]*/Cargo.toml"' | cut -d '"' -f 4) &&
        find_addresses <"$(dirname -- "$source")/data/fallback_dirs.rs"
}

# Saves the address and port of every relay seen in the last week, and of those
# that Arti contacts first, one per line.
update_relays() {
    local list=$state/relays from_arti
    [[ -n $(find "$list" -mmin -60 2>/dev/null) ]] && return
    from_arti=$(arti_relays) || fail "couldn't find the list of Tor relays in Arti's source code"
    if curl --silent --show-error --fail --compressed --max-time 60 "$relays_url" |
        find_addresses >"$list.new"; then
        sort -u - "$list.new" <<<"$from_arti" >"$list.sorted" || exit 1
        mv "$list.sorted" "$list"
        rm "$list.new"
        return
    fi
    rm -f "$list.new"
    [[ -s $list ]] || fail "couldn't download the list of Tor relays. Check the internet connection"
    echo "warning: couldn't update the list of Tor relays, so this uses the one from $(date -r "$list" '+%F %R')" >&2
}

block_tor() { # <node>
    # Says so if the node isn't running, before downloading anything.
    in_node "$1" true || exit 1
    update_relays
    local relays
    relays=$(grep -v '^\[' "$state/relays" | sed 's/:/ . /')
    in_node "$1" nft -f - <<EOF || exit 1
flush chain inet dev_net block_tor
flush set inet dev_net relays
add element inet dev_net relays { ${relays//$'\n'/, } }
add rule inet dev_net block_tor ip daddr . tcp dport @relays drop
EOF
    echo "$1 can't reach $(wc -l <<<"$relays") known Tor relays"
}

# --- Traffic

traffic() { # <node>
    local record=$state/$1/traffic.pcap errors=$state/$1/traffic.log
    [[ -e $record ]] || fail "$1 hasn't been started yet. To start it, run: scripts/dev-net.sh start"
    update_relays
    # Prints lines like "1798586018.8 IP 10.77.0.12.45178 > 1.1.1.1.443: tcp 0".
    if ! tcpdump -r "$record" -nn -q -tt 2>"$errors" | awk -v node="$1" '
        function show(time, protocol, relay, address) {
            if (!shown++) print "Time                 Protocol  Tor relay  Address"
            printf "%s  %-8s  %-9s  %s\n", strftime("%Y-%m-%d %H:%M:%S", time), protocol, relay, address
        }
        NR == FNR { relays[$1]; next }
        $2 !~ /^IP6?$/ || $4 != ">" { show($1, "?", "no", $0); next }
        {
            address = $5
            sub(/:$/, "", address)
            protocol = toupper($6)
            sub(/,$/, "", protocol)
            connection = protocol " " $3 " " address
            port = ""
            if (protocol == "TCP" || protocol == "UDP") {
                match(address, /\.[0-9]+$/)
                port = substr(address, RSTART + 1)
                address = substr(address, 1, RSTART - 1)
                address = ($2 == "IP6" ? "[" address "]" : address) ":" port
            } else if (match($0, / id [0-9]+/)) {
                connection = connection substr($0, RSTART, RLENGTH)
            }

            # Unanswered packets are sent again, up to about a minute apart.
            repeated = connection in last && $1 - last[connection] < 120
            last[connection] = $1
            if (repeated) next
            relay = protocol == "TCP" && address in relays ? "yes" : "no"
            show($1, protocol, relay, address (port == 53 ? " (DNS)" : ""))
        }
        END { if (!shown) print node " has contacted nothing since it started" }
    ' "$state/relays" -; then
        cat "$errors" >&2
        fail "couldn't read everything that was recorded, so the list above is incomplete"
    fi
}

# --- Commands

usage() {
    sed -n 's/^#   //p' scripts/dev-net.sh >&2
    exit 2
}

cd "$(dirname -- "${BASH_SOURCE[0]}")/.." || exit 1
cd "$(pwd -P)" || exit 1
state=${GITTORRENT_DEV_NET:-/tmp/gittorrent-dev-net}
[[ $state == /* ]] || fail "GITTORRENT_DEV_NET must be a full path, starting with /"

start=start
if [[ ${1:-} == start && ${2:-} == --fast ]]; then
    start=start_fast
    set -- start "${@:3}"
fi

case "$#:${1:-}" in
1:start) "$start" "${nodes[@]}" ;;
1:stop)
    ! node_pid testpeer >/dev/null || stop testpeer
    stop "${nodes[@]}"
    ;;
[2-9]:testpeer) testpeer "${@:2}" ;;
3:run-node) # used by start
    state=$3
    run_node "$2"
    ;;
2:start | 2:stop | 2:shell | 2:offline | 2:online | 2:block-tor | 2:unblock-tor | 2:traffic)
    [[ -v addresses[$2] ]] || fail "there is no node '$2'. The nodes are: ${nodes[*]}"
    case $1 in
    start)
        [[ $2 != testpeer ]] || fail "the test peer needs the URL of a repo. Run: scripts/dev-net.sh testpeer '<url>'"
        "$start" "$2"
        ;;
    stop) stop "$2" ;;
    shell) shell "$2" ;;
    offline)
        in_node "$2" nft 'flush chain inet dev_net offline; add rule inet dev_net offline drop' &&
            echo "$2 is offline"
        ;;
    online) in_node "$2" nft flush chain inet dev_net offline && echo "$2 is online" ;;
    block-tor) block_tor "$2" ;;
    unblock-tor) in_node "$2" nft flush chain inet dev_net block_tor && echo "$2 can reach Tor relays again" ;;
    traffic) traffic "$2" ;;
    esac
    ;;
*) usage ;;
esac
