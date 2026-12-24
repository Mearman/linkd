# macOS accessory prompts

On a Mac with Apple silicon, the "Allow accessories to connect" setting (Privacy and Security) asks the user to approve a new USB-C accessory the first time it connects, and a locked Mac must be unlocked first. A daemon cannot answer that prompt. The only silent route is the setting itself or the `allowUSBRestrictedMode` restriction delivered by device management.

Sources, read 2026-12-03: [Allow USB and other accessories to connect to your Mac](https://support.apple.com/102282) and [Manage USB pairing, Apple Platform Deployment](https://support.apple.com/guide/deployment/manage-usb-pairing-depf8a4cb051/web).

## What is not known

No source found documents how a Mac reports a blocked accessory: no log message, `ioreg` property or API for the approval state was found, and the development Mac had no USB device attached to capture one. The planner already reports `Diagnosis::AccessoryBlocked` for any device a backend lists in `Inventory::blocked_accessories`; the macOS backend lists none, so a blocked accessory currently shows only as a link that never appears.

## What settles it

A capture, taken on a Mac while an accessory is waiting for approval and again after approval, of `system_profiler SPUSBDataType -json`, `ioreg -p IOUSB -l -w0` and the unified log filtered to the USB subsystems. `linkctl capture <directory>` on a Mac stores all three (`usb-profile.json`, `ioreg-usb`, `usb-log`) with the rest of the backend's inputs; run it once while the accessory waits and once after approval. The difference between the two captures is the detector's input, and its fixtures.

## The detector in the macOS backend

The backend lists a Mac network function (Apple vendor id, product ids 0x1902, 0x1903, 0x1905) found anywhere in `system_profiler SPUSBDataType -json` as a blocked accessory when no hardware port with USB in its name exists. This is a hypothesis built from the documented shape of that output and the Mac network ids; its fixtures are synthetic, not captured from a blocked accessory, and a capture as described above is what confirms or corrects it.

## Status

Verification against a real capture is deliberately deferred. The detector and its synthetic fixtures stay as they are until a capture exists; replacing the fixtures with the capture is the whole task.
