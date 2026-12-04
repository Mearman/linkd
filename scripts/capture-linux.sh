#!/usr/bin/env bash
# Captures, read-only, every input the Linux backend and the transport read, into one directory, so the synthetic fixtures can be replaced with what a real host printed. It changes nothing: no address, route, sysctl or service. The output holds MAC addresses and addresses, so keep it private. usage: capture-linux.sh <output-dir>
set -u

out="${1:?usage: capture-linux.sh <output-dir>}"
mkdir -p "$out"

capture() {
  name="$1"
  shift
  "$@" >"$out/$name" 2>&1 || echo "exit=$?" >>"$out/$name"
}

capture ip-addr.json ip -j addr
capture ip-route-default.json ip -j route show default
capture ip-route-owned.json ip -j route show proto 99
capture ip-forward sysctl -n net.ipv4.ip_forward
capture nmcli-device nmcli -t -f DEVICE,STATE device
capture nm-active nmcli -t -f NAME,DEVICE,TYPE connection show --active
capture kernel uname -srm

for net in /sys/class/net/*; do
  [ -e "$net" ] || continue
  name="$(basename "$net")"
  [ "$name" = lo ] && continue
  {
    echo "operstate: $(cat "$net/operstate" 2>&1)"
    echo "carrier: $(cat "$net/carrier" 2>&1)"
    echo "speed: $(cat "$net/speed" 2>&1)"
    echo "--- uevent"
    cat "$net/device/uevent" 2>&1
  } >"$out/net-$name"
  capture "ethtool-$name" ethtool "$name"
done

# Every file under each RDMA device that the backend reads, with its contents, so the rate file's behaviour on a RoCE port is on record.
if [ -d /sys/class/infiniband ]; then
  find /sys/class/infiniband -type f \( -path '*/ports/*/state' -o -path '*/ports/*/link_layer' \
    -o -path '*/ports/*/rate' -o -path '*/ports/*/gids/*' -o -path '*/ports/*/gid_attrs/types/*' \) \
    -print | sort | while read -r file; do
    printf '%s: ' "$file"
    cat "$file" 2>&1 | tr '\n' ' '
    echo
  done >"$out/infiniband"
  find /sys/class/infiniband -maxdepth 3 -name net >"$out/infiniband-netdevs"
else
  echo "no /sys/class/infiniband" >"$out/infiniband"
fi

if command -v linkctl >/dev/null 2>&1; then
  capture linkctl-status.json linkctl status --json
  capture linkctl-diagnose linkctl diagnose
fi

echo "captured into $out"
