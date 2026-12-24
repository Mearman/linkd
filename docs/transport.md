# Transport

`linkd::runtime::Transport` moves signed frames in and out of named interfaces. `linkd::udp::UdpTransport` is the real one: IPv6 link-local multicast, one shared socket, and each received frame attributed to the interface named by the scope id of its source address, which `std` returns, so no `unsafe` and no per-interface binding is used. Interface indexes come from sysfs on Linux and from the `scopeid` on the inet6 line of `ifconfig` on macOS.

## LAN and Wi-Fi segments

With `lan_discovery` set in the configuration, the daemon also joins the LAN and Wi-Fi interfaces its backend reports (a physical wired or wireless interface with a routable IPv4 address) and discovers peers on them with the same signed multicast hellos, so no separate discovery protocol is needed. It is off by default because it sends the machine's hellos onto networks that are not a cable between machines that trust each other.

A link over a LAN costs `LAN_COST` (`link-core::probe`) more than its measured cost, which is more than any cabled path, so a LAN is only the fallback: a cable path between two machines always beats a LAN between them, and the route computation treats a pair joined only by a LAN as needing a route to the peer's other addresses, through the peer's own LAN address. The LAN address stays out of the adverts, so no peer routes ordinary LAN traffic over a cable. Only physical interfaces count: a bridge, a virtual Ethernet pair, a VPN or a container network is never a LAN, and a NIC that holds linkd's link-local address beside a lease stays a direct link.

Not covered: discovery where multicast is blocked (some Wi-Fi access points), which would need a configured peer address and an IPv4 socket, and an older relay that predates this, which treats a LAN pair as directly linked and stops forwarding for it. Whether two real hosts find each other on a real LAN or Wi-Fi is a hardware check (`docs/hardware-verification.md`).

## Neighbours on several cables

Every direct link uses the same link-local network (`169.254.0.0/16`), and a kernel sends all traffic for one network out of one interface. The daemon therefore holds a host route to each address of each neighbour, on the cable that address belongs to, tagged as its own and removed with the cable. A host with cables to two machines needs them to reach both, and a relay needs them to pass traffic from one to the other. An address of the neighbour's that is on none of the cables between the two goes through the cheapest link to it.

macOS asks for a link-local address on every link at once and keeps whichever answer arrives, and a machine may answer for all of its addresses on each of its cables. The route there is a cloning route on the cable, which holds the address in place. `crates/linkd/tests/kernel_routes.rs` installs the routes of the macOS and Windows backends in a real kernel and reads them back.

## Parallel cables

Two cables between one pair count at the cheaper one when routes are computed, so a second cable never hides the first. Whether traffic to a peer, and traffic relayed through it, is spread over both is decided by a measurement, never assumed: `linkctl measure bundle` records what each cable carried alone and what both carried together (`link-measure`), the daemon reads that file at start (`measurements_file`), and `link_core::bundle::decide` spreads only when both together carried at least `MIN_GAIN_PERCENT` more than the best cable alone. That threshold, 25 percent, is a choice and not a measured or standard value. How the traffic is spread depends on what the kernel can hold.

On Linux a spread peer gets one multipath route for each of its own addresses and each address behind it, with a next hop per cable, so the flows to one address use every cable. The backend installs it with `ip route replace ... nexthop ...`, tagged with linkd's route protocol, and sets the kernel's layer 4 multipath hash policy so flows differ by port; the journal restores both.

macOS sends traffic that is not bound to an interface by one route per destination. `route(8)` can add one more per interface (`-ifscope`), but only traffic bound to that interface uses it. The flows to one address are spread by the packet filter instead. For each address of a spread peer and each address behind it, linkd loads a rule set `com.apple/linkd.<address>` whose rules carry a `route-to` option with one next hop per cable and a `round-robin` pool (`pf.conf(5)`). The filter picks a cable when a connection opens, in either direction, and keeps the connection on it. The ordinary routes stay underneath: the peer's own addresses on the cables they belong to, and the addresses behind it over the cables in turn. When a cable goes, linkd removes the rules and makes the filter forget every connection to the address, so that they carry on over the route.

macOS loads its own `/etc/pf.conf` at start but leaves the filter off, so linkd turns it on when it first spreads (`pfctl -E`). It stays on when nothing is spread any more, until `linkctl revert` gives it up: a filter that was off goes off again, and one that was already on stays on. That file evaluates every rule set under `com.apple`, so linkd changes no file of the system's. If a `pf.conf` of the user's own leaves that anchor out, the rules would never be read, and linkd uses the ordinary routes alone. linkd's rules pass outgoing traffic to those addresses, so they override a rule before Apple's anchor that blocks it; one after the anchor still wins.

On a Mac with packet filter rules of its own, two things follow. Turning the filter on enforces every rule already loaded, also those that had no effect while it was off, until `linkctl revert`. And the filter forgets connections when linkd removes a spread, by a revert or because a cable went, or replaces one: it then takes the next packet of an open connection to that address for a new one, so a rule set that blocks by default and passes only the opening of a connection (`flags S/SA`) can interrupt it. A new connection gets through.

The Windows backend gives each route one next hop and has only the ordinary routes: traffic to different addresses uses different cables, and flows to one address share one cable, whatever the measurement said.

macOS also has link aggregation (`ifconfig bond0 bonddev ...`), which linkd does not use. macOS reports a Thunderbolt interface as unable to join a bond (`networksetup -isBondSupported <interface>`). Ethernet adapters can join one, but the far end must be aggregated to match, and a member interface is "no longer useable on its own" (`ifconfig(8)`), which takes away the address and the hellos by which linkd knows that each cable is up and which peer is on it.

Only the up cables of the lowest cost take part: a LAN or Wi-Fi segment to the same peer never does, and a slower cable carries traffic only when the faster ones are down. With fewer than two such cables the destinations go back to ordinary routes. The replies are spread only if the peer spreads too, from a measurement of its own; a peer that filters by reverse path strictly (`net.ipv4.conf.*.rp_filter` set to 1) must, since it otherwise drops what arrives on the cable it would not answer on.

## A plain NIC and NetworkManager

On Linux a wired NIC with a cable in it and nothing on it is taken for a direct link. NetworkManager flushes addresses it did not configure, so linkd first tells it to leave the NIC alone, with a drop-in named after the interface (`/etc/NetworkManager/conf.d/90-linkd-<interface>.conf`). The same NIC may later be cabled to a LAN, where only NetworkManager would ask for a lease. linkd therefore gives a NIC back when no peer has been heard on it for `HANDOVER_TICKS` (`linkd::handover`) since its cable was plugged in or the daemon started: it removes its address and the drop-in and lets NetworkManager see the carrier come back, since NetworkManager otherwise does not retry a profile that failed while the cable led to a peer.

That happens once for each time a cable is plugged in. If NetworkManager gives up on the NIC as well, linkd takes it again and keeps it until the cable is unplugged, so a peer whose linkd starts late is still found. A NIC a peer was heard on is kept while its cable is in, even if the peer goes quiet. An interface that is a cable by its driver (USB NCM, Thunderbolt, ConnectX) or that `links` in the configuration names is never given back.

Two things can keep a NIC on a LAN from going back. If another machine's NIC that its own linkd holds is on the same LAN, the two hear each other as they would over a cable, and both stay links until linkd is stopped and `linkctl revert` run on them. And within `NEGOTIATION_TICKS` of a NIC changing hands, before a peer is heard on it, a loss of carrier is put down to the link negotiating again, so a cable exchanged in that time is taken for the same one.

A lease that something other than NetworkManager puts on a cable in use sits beside linkd's address, and the link stays up.

## What is tested

The index parsers, including the real `ifconfig` format, and the attribution rules, on loopback without leaving the host. The runtime loop above it is tested with an in-memory cable.

`crates/linkd/tests/netns.rs` runs two real `linkd` processes in Linux network namespaces joined by two virtual Ethernet pairs the daemons are configured to treat as direct links (`links` in the configuration), with a third pair they are not told about. It asserts, from each daemon's published status file, that each lists the other on exactly the two declared interfaces and never on the third, and that unplugging one pair leaves exactly the other. The CI job `netns` runs it as root. That is the kernel's multicast delivery and source scope ids under the real transport, on Linux, over virtual links. A second test runs three daemons, two cables between the first pair and one between the second pair, with a measurement saying the pair gains from both cables: it asserts the first daemon's kernel holds one multipath route to each address of the second and third machines with a next hop per cable, that a LAN heard between the same pair is a next hop of none, that the hash policy was set, that the relay and the end machine behind it reach each other, that real connections to one address of the peer leave over both cables with every byte received, that later rounds leave the routes alone, and that unplugging one cable turns them into ordinary routes that still carry traffic.

Two more tests there leave the NIC's kind for linkd to find out, with the sysfs files of a physical NIC in place of those of the virtual pair. In one, a real DHCP server and client (dnsmasq and dhcpcd) put a lease on a cable while a connection between the two link-local addresses is sending: no address is deleted, the peer stays a neighbour, and every byte arrives. In the other, a real NetworkManager fails to get a lease on a cable to a peer, linkd takes the NIC over, the peer is exchanged for a DHCP server, and NetworkManager ends up connected with a lease and no trace of linkd on the NIC.

## What is not shown

That two real hosts exchange frames through their kernels and physical NICs with the right interface attribution, and the same on macOS and Windows. A run needs two or more cabled hosts and configures real interfaces, so it needs the owner's go: start `linkd` on each and read each status file (`status_file` in the configuration, `/var/run/linkd-status.json` on macOS, `/run/linkd-status.json` on Linux, `C:\ProgramData\linkd\status.json` on Windows): each should list the other as a neighbour on the cabled interface and no other.

## The probe

The daemon binary's probe reports a neighbour reachable while its interface has a peer present, at the interface's negotiated speed. It runs no throughput test, so link costs follow negotiated speed, not measured speed.
