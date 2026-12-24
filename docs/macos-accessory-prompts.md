# macOS accessory prompts

On a Mac with Apple silicon, the "Allow accessories to connect" setting (Privacy and Security) asks the user to approve a new USB-C accessory the first time it connects, and a locked Mac must be unlocked first. A daemon cannot answer that prompt. The only silent route is the setting itself or the `allowUSBRestrictedMode` restriction delivered by device management.

Sources, read 2026-12-03: [Allow USB and other accessories to connect to your Mac](https://support.apple.com/102282) and [Manage USB pairing, Apple Platform Deployment](https://support.apple.com/guide/deployment/manage-usb-pairing-depf8a4cb051/web).

## How macOS shows it

The I/O registry holds one object of class `IOPort` for each physical port, and `ioreg -r -c IOPort -d 1 -l -w0` prints them without root. On a Mac laptop with Apple silicon each USB-C port and the SD slot carry the state of the approval as properties:

- `ConnectionActive`: something is plugged in.
- `AuthorizationRequired`: the setting covers this port. It is `Yes` on a port whose accessory works and on an empty port, so it is no sign of a blocked accessory.
- `UserAuthorizationPending`: macOS is waiting for the user's answer.
- `TransportsUnauthorized`: the transports (`USB2`, `USB3`, `CIO` and so on) macOS withholds from the accessory.

A port with a usable Mac attached reads `AuthorizationRequired = Yes`, `UserAuthorizationPending = No` and `TransportsUnauthorized = ()`. Apple's accessory daemon decides whether to prompt from the same properties: its matching plug-in takes a port as waiting for the user when `AuthorizationRequired` and `UserAuthorizationPending` are set and `UserAuthorizationStatus` is 1 (`com.apple.accessoryd.matching`, read in the decompiled iOS image at [EthanArbuckle/iPhone18-3_26.1_23B85_Restore](https://github.com/EthanArbuckle/iPhone18-3_26.1_23B85_Restore)). Apple publishes no documentation of these properties.

Two signs that look usable are not. An attached Mac's network interface is missing from `networksetup -listallhardwareports` when it works, because its driver marks it as a hidden configuration, so a missing hardware port says nothing about approval. The objects below a port give a state for each transport, and a port that works over USB 3 shows its unused USB 2 transport as unauthorised, so only the list on the port itself counts.

## The detector in the macOS backend

The backend reports a connected port as blocked while `UserAuthorizationPending` is `Yes`, or while `TransportsUnauthorized` is not empty, which is the state left by Don't Allow. It names the port, for example `Accessory on USB-C port 3`, since a blocked accessory has not told macOS what it is. This covers every accessory and not only a Mac: whatever waits on the port, a cable plugged into it carries nothing until it is approved. A Mac whose ports have no such properties reports nothing.

The usable state in the tests is real output. The two blocked states are synthetic, made from that output by changing the values above. `linkctl capture <directory>` stores the registry's ports (`ioreg-ports`) and the views of the USB bus (`usb-host-profile.json`, `usb-profile.json`, `ioreg-usb`, `usb-log`); taken while an accessory waits and again after the answer, the difference in `ioreg-ports` confirms the values or corrects them.

## From the daemon to the user

The daemon runs as root and cannot show anything in a user's session. It publishes a snapshot (`link-status`: interfaces, neighbours, findings, blocked accessories, transport failures) to a file whenever it changes, `/var/run/linkd-status.json` unless the configuration's `status_file` names another path, and `linkctl notify` reads it as the user.

- `linkctl notify [status-file]` shows one notification for each blocked accessory it has not already announced, naming the step: approve the accessory prompt, or change Allow accessories to connect in System Settings. It remembers what it announced in `~/Library/Application Support/linkd/notified`, so an accessory that goes away and returns is announced again. The device name reaches `osascript` as an argument after `--`, never inside the script text.
- `linkctl notify install [status-file]` writes a LaunchAgent (`io.github.mearman.linkd.notify`) that runs the one-shot at load and every 30 seconds, and loads it into the user's session with `launchctl bootstrap gui/<uid>`; `linkctl notify uninstall` unloads and removes it.

## Status

The detector, the status file, the notifier and the LaunchAgent text are exercised against fakes. What needs a Mac and a person at it: a real capture while an accessory waits for approval (to replace the two synthetic fixtures), the notification appearing, and the LaunchAgent loading. Run `linkctl notify install` as the logged-in user, plug in a Mac over USB-C with the setting at Ask every time, and expect one notification; approving the prompt clears the entry on the next run.
