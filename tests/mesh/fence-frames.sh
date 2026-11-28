#!/usr/bin/env bash
# The MAC fence's rules against real frames (docs/network/mesh.md, "The MAC
# fence"): loads the golden table crates/xdebbied/tests/fixtures/
# nft-fence-drop.golden into a throwaway network namespace with a bridge,
# veths standing in for VM taps and Geneve tunnels, sends ARP from each,
# and checks which rule dropped what. Touches nothing outside the namespace.
#
#   tests/mesh/fence-frames.sh      # re-execs under `unshare -Urn` if not root
#
# Needs nft, ip and arping (iputils-arping).
set -uo pipefail
export PATH=/usr/sbin:/sbin:$PATH
HERE=$(cd "$(dirname "$0")" && pwd)
GOLDEN=$HERE/../../crates/xdebbied/tests/fixtures/nft-fence-drop.golden

if [[ $(id -u) -ne 0 ]]; then
  exec unshare -Urn "$0" "$@"
fi
for t in nft ip arping; do
  command -v $t >/dev/null || { echo "missing $t" >&2; exit 2; }
done

set -e
ip link add virbr-xdebbie type bridge
ip link set virbr-xdebbie up
port() { # port <bridge port> <far end> <far end's MAC>
  ip link add "$1" type veth peer name "$2"
  ip link set "$1" master virbr-xdebbie up
  ip link set "$2" address "$3" up
}
port vnet0 vm0 52:54:00:aa:01:00   # this box's VM (in local_ok)
port vnet1 vm1 02:00:00:00:00:99   # a guest MAC that is not this box's
port gnv-b5 far5 52:54:00:aa:01:00 # this box's VM's MAC, from box 5: a copy
port gnv-b7 far7 52:54:00:23:05:fe # box 5's bridge MAC, from box 7: a spoof
port vnet9 sink 02:00:00:00:00:01
nft -f "$GOLDEN"
set +e
sleep 1  # let the links come up
for i in vm0 vm1 far5 far7; do arping -c 2 -w 2 -I $i 10.9.9.9 >/dev/null 2>&1; done

drops() { # drops <pattern in the rule>
  nft list chain bridge xdebbie_fence prerouting \
    | grep -F -- "$1" | grep -F drop | sed -n 's/.*counter packets \([0-9]*\).*/\1/p' | head -1
}
fails=0
check() { if [[ $2 -gt 0 ]]; then echo "PASS $1"; else echo "FAIL $1"; fails=$((fails+1)); fi; }
check "a copy of this box's VM, from a tunnel, is dropped" "$(drops '@tunnel_deny')"
check "a bridge MAC from the wrong tunnel is dropped" "$(drops '"gnv-b7"')"
check "a foreign MAC from a local VM is dropped (drop mode)" "$(drops '!= @local_ok counter')"
[[ $(drops '"gnv-b5"') == 0 ]] && echo "PASS box 5's tunnel carries no spoofed bridge MAC" \
  || { echo "FAIL gnv-b5 rule matched"; fails=$((fails+1)); }
exit $((fails > 0))
