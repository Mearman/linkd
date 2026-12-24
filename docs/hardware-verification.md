# Hardware verification

Four checks need machines that cannot be simulated. Each lists what to run and what the output settles. `linkctl capture <directory>` only reads: it changes no address, route, setting or service, and stores each command and file the backend of that operating system reads, so the output is the backend's exact input. `linkd` and `linkctl configure --apply` change network configuration, so the steps that run them need the machine's owner to agree first.

Install `linkd` and `linkctl` first (the README's Install section), and run the daemon as root or Administrator.

## The daemon's config

Every step that starts `linkd` needs a config file. It names this machine, the file holding its signing seed (64 hexadecimal digits, readable by the daemon's user only) and the machines it trusts, each with the public key printed by `linkd pubkey` on that machine:

```json
{
  "machine": "host-a",
  "signing_key_file": "/etc/linkd/seed",
  "tick_ms": 1000,
  "peers": [{ "machine": "host-b", "public_key": "<64 hexadecimal digits>" }]
}
```

Optional keys: `status_file` (where the daemon publishes its status for tools on the host, with a standard path per operating system), `lan_discovery`, `measurements_file` (see "Parallel cables") and `links` (interfaces to treat as direct links, each `{"interface": "...", "medium": "thunderbolt|usb_ncm|lan|direct_ethernet"}`).

Create the seed with `openssl rand -hex 32 > /etc/linkd/seed` under `umask 077`, write the config without peers, run `linkd pubkey config.json` on each host, then add each host's key to the others' configs.

## Windows backend

On a Windows host with a Thunderbolt, USB or direct Ethernet link:

```powershell
linkctl capture capture-windows
linkctl status
linkctl diagnose
```

The five `.json` files are the backend's exact inputs, so they replace the fixtures in `crates/link-windows`; one adapter and an empty result both need capturing, because `ConvertTo-Json` prints a single object where the backend expects an array and nothing where it expects an empty one. `physical-media-type.txt` settles what `PhysicalMediaType` prints for a physical wired adapter against the virtual ones the backend excludes by name. The Windows service story is the remaining check: whether `linkd.exe` run as a service by Scoop's shim or by `sc.exe` starts before login.

## RDMA and ConnectX-7

On each of two cabled DGX Sparks:

```sh
linkctl capture capture-linux
linkctl status --json
linkctl nccl
```

`capture-linux/infiniband/` holds every port file the backend reads, including `rate` on a RoCE port; its behaviour there is what replaces the synthetic fixture. `ethtool-<interface>` and `net-<interface>/` show whether the link comes up at full speed with link-local addresses only. Then run an NCCL test with the environment `linkctl nccl` prints.

## Frame attribution through the real transport

On two or more hosts joined by a real cable, on each supported operating system:

```sh
linkctl diagnose
sudo linkd /path/to/config.json
```

Each host's status file (`status_file` in the config; `/var/run/linkd-status.json` on macOS, `/run/linkd-status.json` on Linux, `C:\ProgramData\linkd\status.json` on Windows) should list the other as a neighbour on the cabled interface and no other. Each machine needs a config with its own signing seed and the peers' public keys (`linkd pubkey <config>` prints the key to pin). An interface the host's backend cannot recognise as a direct link (an adapter behind a dock) is declared under `links` with its medium.

The same check over virtual links in Linux namespaces runs in CI (`crates/linkd/tests/netns.rs`); it does not stand in for this one, which has a physical cable, a physical NIC and each operating system.

## A free wired NIC beside a DHCP lease

On a Linux host with a free wired NIC that can be cabled to a peer and then to a LAN with DHCP:

```sh
linkctl capture before
sudo linkd /path/to/config.json
# connect the NIC to the DHCP LAN
linkctl capture after
```

Expect the peer as a neighbour before the move. After it, once linkd has heard no peer for a minute at the default tick interval, expect a lease on the NIC, no link-local address of linkd's, and no `90-linkd-*.conf` in `/etc/NetworkManager/conf.d`; `diff -r before after` shows the addresses (`ip-addr.json`) and the active connections (`nm-active`). CI does the same with a real NetworkManager over a virtual pair (`crates/linkd/tests/netns.rs`); what this adds is a physical NIC and its driver.

## macOS blocked accessory and its notification

On an Apple-silicon Mac whose Allow accessories to connect setting is Ask every time (Privacy and Security), with a second Mac and a USB-C cable, and with a person at the first Mac:

```sh
linkctl notify install
linkctl capture before
sudo linkd /path/to/config.json
# plug the cable in and leave the accessory prompt unanswered
linkctl capture waiting
# approve the prompt
linkctl capture approved
```

Expect one notification naming the accessory and the step while the prompt waits, and none after approval. `diff -r before waiting` and `diff -r waiting approved` show what each state looks like; in `ioreg-ports`, the port in use should read `"UserAuthorizationPending" = Yes` while the prompt waits and `No` after approval, with `"TransportsUnauthorized" = ()`. Repeat with Don't Allow and expect the accessory to stay listed as blocked. These captures replace the synthetic fixtures behind the detector. `linkctl notify uninstall` removes the agent afterwards.

## Peers on a LAN or Wi-Fi

On two hosts with `"lan_discovery": true` in their configs and on the same Wi-Fi network or switch, with no cable between them, on each operating system:

```sh
linkctl capture lan
sudo linkd /path/to/config.json
```

Each host's status file should list the other as a neighbour on the LAN or Wi-Fi interface, with a cost above one million. Then cable the two hosts and check that the cabled interface appears with a low cost and the route to the peer's cable address goes over the cable, and unplug it to check that the route returns to the LAN. `lan/` holds the inputs each backend read; for Windows, `physical-media-type.txt` shows whether the Wi-Fi adapter prints `Native 802.11`, which the backend assumes.

## Parallel cables

On two hosts joined by two separate cables (two Thunderbolt cables to separate ports, or two USB adapters), and a third host cabled to the second, so that the first reaches it through the second. Whether two cables carry more together than one depends on the hardware: two NCM interfaces a Mac gave a Spark carried no more together than one, so the daemon spreads nothing until a measurement shows a gain.

On the far host of the pair run `linkctl measure serve`. On the near host, with each cable's far end given by its IPv6 link-local address and numeric scope id (`ip -6 neigh` or `ndp -an` lists them), measure each cable alone and then both at once, which records the result in the file the daemon reads:

```sh
linkctl measure bundle /etc/linkd/measurements.json host-b 2000 '[fe80::1%3]:41644' '[fe80::1%4]:41644'
```

The output gives each cable's Mbit/s alone, both together, and the decision (`Spread` when together is at least 25 percent above the best single cable). Set `"measurements_file": "/etc/linkd/measurements.json"` in the near host's config and restart `linkd`. Then:

```sh
ip route show proto 99    # Linux: one route to each address of the second and third hosts, with a nexthop per cable
netstat -rn -f inet       # macOS: each of the second host's addresses on its own cable, those of the hosts behind it over the cables in turn
sudo pfctl -a com.apple -s Anchors    # macOS: com.apple/linkd.<address> for each of those addresses
sudo pfctl -a com.apple/linkd.<address> -s rules    # macOS: a route-to pool with a next hop per cable
```

Run a few parallel TCP streams from the near host to the second, then to the third, and read each cable's byte counters (`ip -s link`, or `netstat -I <interface> -b` on macOS); both should carry traffic only on a measured `Spread`. A pair that measured `Single` must show one route and one cable in use. That is the check for Linux and macOS, where flows to one address are spread. On macOS also compare the throughput with the one cable's, since the packet filter handles every packet, and unplug one cable during the streams, which should all continue. Windows shares out addresses, not flows, so there run one stream to each of the second host's two addresses, or to two addresses behind it, and expect one cable each. Whether real cables gain from it is what this run decides.
