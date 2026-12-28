# linkd

A daemon that configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines. Each machine runs `linkd`; peers find one another over IPv6 link-local multicast, exchange signed link-state, and every machine computes the same routes from the same graph, so a machine reaches another that is only cabled to a third.

## Install

```sh
brew tap Mearman/linkd https://github.com/Mearman/linkd
brew install linkd
```

On Windows:

```powershell
scoop bucket add linkd https://github.com/Mearman/linkd
scoop install linkd/linkd
```

The formula and the Scoop manifest are written by the release workflow, so they appear with the first tagged release. `linkd` changes network configuration, so run it as root or Administrator (`sudo brew services start linkd` on macOS and Linux).

## Commands

`linkctl status` lists the direct links and their speed, `linkctl diagnose` explains what is wrong and what would be changed, `linkctl configure` proposes changes and `linkctl configure --apply` makes them, and `linkctl revert` undoes everything linkd changed, newest first, passing over what went with an interface that is no longer there. `linkd --version` and `linkctl --version` say which release they are.

## Status

The planner, routing for any topology, the signed peer protocol, the probe, the revert journal and the Linux and macOS backends are tested against fixtures and in-process simulations. CI also runs real daemons in Linux network namespaces, one of them beside a real NetworkManager, and installs the macOS and Windows routes in a real kernel, where on macOS it also spreads the connections to one address over two virtual cables. Two real hosts exchanging frames, the macOS notification of a blocked accessory, and the Windows backend's view of a physical link, have not been verified on real hardware; the fixtures for a blocked accessory and for Windows are synthetic. See `docs/`.

## Licence

MIT.
