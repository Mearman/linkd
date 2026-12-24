# Transport

`linkd::runtime::Transport` moves signed frames in and out of named interfaces. `linkd::udp::UdpTransport` is the real one: IPv6 link-local multicast, one shared socket, and each received frame attributed to the interface named by the scope id of its source address, which `std` returns, so no `unsafe` and no per-interface binding is used. Interface indexes come from sysfs on Linux and from the `scopeid` on the inet6 line of `ifconfig` on macOS.

## What is tested

The index parsers, including the real `ifconfig` format, and the attribution rules, on loopback without leaving the host. The runtime loop above it is tested with an in-memory cable.

`crates/linkd/tests/netns.rs` runs two real `linkd` processes in Linux network namespaces joined by two virtual Ethernet pairs the daemons are configured to treat as direct links (`links` in the configuration), with a third pair they are not told about. It asserts, from each daemon's published status file, that each lists the other on exactly the two declared interfaces and never on the third, and that unplugging one pair leaves exactly the other. The CI job `netns` runs it as root. That is the kernel's multicast delivery and source scope ids under the real transport, on Linux, over virtual links.

## What is not shown

That two real hosts exchange frames through their kernels and physical NICs with the right interface attribution, and the same on macOS and Windows. A run needs two or more cabled hosts and configures real interfaces, so it needs the owner's go: start `linkd` on each and read each status file (`status_file` in the configuration, `/var/run/linkd-status.json` on macOS, `/run/linkd-status.json` on Linux, `C:\ProgramData\linkd\status.json` on Windows): each should list the other as a neighbour on the cabled interface and no other.

## The probe

The daemon binary's probe reports a neighbour reachable while its interface has a peer present, at the interface's negotiated speed. It runs no throughput test, so link costs follow negotiated speed, not measured speed.
