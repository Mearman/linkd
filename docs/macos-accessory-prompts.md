# macOS accessory prompts

On a Mac with Apple silicon, the "Allow accessories to connect" setting (Privacy and Security) asks the user to approve a new USB-C accessory the first time it connects, and a locked Mac must be unlocked first. A daemon cannot answer that prompt. The only silent route is the setting itself or the `allowUSBRestrictedMode` restriction delivered by device management.

Sources, read 2026-12-03: [Allow USB and other accessories to connect to your Mac](https://support.apple.com/102282) and [Manage USB pairing, Apple Platform Deployment](https://support.apple.com/guide/deployment/manage-usb-pairing-depf8a4cb051/web).

## What is not known

No source found documents how a Mac reports a blocked accessory: no log message, `ioreg` property or API for the approval state was found, and the development Mac had no USB device attached to capture one. The planner already reports `Diagnosis::AccessoryBlocked` for any device a backend lists in `Inventory::blocked_accessories`; the macOS backend lists none, so a blocked accessory currently shows only as a link that never appears.

## What settles it

A capture, taken on a Mac while an accessory is waiting for approval and again after approval, of the USB bus (`system_profiler SPUSBHostDataType -json`, and `SPUSBDataType` on earlier macOS), `ioreg -p IOUSB -l -w0` and the unified log filtered to the USB subsystems. `linkctl capture <directory>` on a Mac stores them (`data-types`, `usb-host-profile.json`, `usb-profile.json`, `ioreg-usb`, `usb-log`) with the rest of the backend's inputs; run it once while the accessory waits and once after approval. The difference between the two captures is the detector's input, and its fixtures.

## The detector in the macOS backend

The backend lists a Mac network function (Apple vendor id, product ids 0x1902, 0x1903, 0x1905) found anywhere in the USB bus as a blocked accessory when no hardware port with USB in its name exists. It reads the bus before it decides there is no bridge or adapter to report, because an accessory waiting for approval is the case where neither exists, and only when no USB hardware port could explain the function.

Which view it reads depends on the Mac: `system_profiler -listDataTypes` names `SPUSBHostDataType` on current macOS, where the earlier `SPUSBDataType` is still answered but always empty (read on a Mac running Darwin 27, with a second Mac attached over USB-C; the detector would have been silently dead there). The two schemas name the ids differently (`vendor_id` and `product_id`, against `USBDeviceKeyVendorID` and `USBDeviceKeyProductID`), and the detector reads either. The current-schema fixture in the tests is that real output with serial numbers and locations removed; the device in it was attached and usable, so it shows the schema and not what a blocked accessory looks like. Whether a device waiting for approval appears in the listing at all is still a hypothesis, and a capture as described above is what confirms or corrects it.

## From the daemon to the user

The daemon runs as root and cannot show anything in a user's session. It publishes a snapshot (`link-status`: interfaces, neighbours, findings, blocked accessories, transport failures) to a file whenever it changes, `/var/run/linkd-status.json` unless the configuration's `status_file` names another path, and `linkctl notify` reads it as the user.

- `linkctl notify [status-file]` shows one notification for each blocked accessory it has not already announced, naming the step: approve the accessory prompt, or change Allow accessories to connect in System Settings. It remembers what it announced in `~/Library/Application Support/linkd/notified`, so an accessory that goes away and returns is announced again. The device name reaches `osascript` as an argument after `--`, never inside the script text.
- `linkctl notify install [status-file]` writes a LaunchAgent (`io.github.mearman.linkd.notify`) that runs the one-shot at load and every 30 seconds, and loads it into the user's session with `launchctl bootstrap gui/<uid>`; `linkctl notify uninstall` unloads and removes it.

## Status

The detector, the status file, the notifier and the LaunchAgent text are exercised against fakes. What needs a Mac and a person at it: a real capture while an accessory waits for approval (to replace the synthetic detector fixtures), the notification appearing, and the LaunchAgent loading. Run `linkctl notify install` as the logged-in user, plug in a Mac over USB-C with the setting at Ask every time, and expect one notification; approving the prompt clears the entry on the next run.
