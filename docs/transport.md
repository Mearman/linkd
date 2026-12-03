# Transport

`linkd::runtime::Transport` moves signed frames in and out of named interfaces. The runtime and everything above it are tested with an in-memory transport; the real one is a platform-specific piece that has to be validated on a host with several real links.

## What it must do

A frame received on an interface must be attributed to that interface, because the node's neighbours are keyed by (interface, peer) and every directly cabled link carries a link-local address in the same 169.254.0.0/16 range, so a frame's source address does not identify the link. A hello must also reach every machine on a bridged segment, so it is sent to a link-scoped multicast or broadcast address, not to a known peer.

## The open design question

Per-interface sockets need the socket bound to one interface. On Linux `SO_BINDTODEVICE` takes the interface name. On macOS the equivalent takes the interface index, and no safe standard-library call returns it; reading it from `ifconfig` output (the `scopeid` on the interface's inet6 line) works but is a parse of human-oriented output. The workspace forbids `unsafe`, so `if_nametoindex` is not an option without a documented exception.

## What settles it

A run on a host with two or more cabled links: bind one socket per interface, send a hello on each, and check that each peer's frame is attributed to the interface it arrived on and that none leaks across. That run configures real interfaces and so needs the user's go.
