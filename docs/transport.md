# Transport

`linkd::runtime::Transport` moves signed frames in and out of named interfaces. `linkd::udp::UdpTransport` is the real one: IPv6 link-local multicast, one shared socket, and each received frame attributed to the interface named by the scope id of its source address, which `std` returns, so no `unsafe` and no per-interface binding is used. Interface indexes come from sysfs on Linux and from the `scopeid` on the inet6 line of `ifconfig` on macOS.

## What is tested

The index parsers, including the real `ifconfig` format, and the attribution rules, on loopback without leaving the host. The runtime loop above it is tested with an in-memory cable.

## What is not shown

That two real hosts exchange frames through their kernels with the right interface attribution, on each operating system. A run needs two or more cabled hosts and configures real interfaces, so it needs the user's go. The check is: start `linkd` on each, and confirm each lists the other as a neighbour on the cabled interface and no other.

## The probe

The daemon binary's probe reports a neighbour reachable while its interface has a peer present, at the interface's negotiated speed. It runs no throughput test, so link costs follow negotiated speed, not measured speed.
