# iPhoneMirror BLE control integration

## Upstream pin

- Repository: https://github.com/RayrenSX/iPhoneMirror
- Pinned commit: 6ad13174f6929eee828040ce3d5825bde5976780
- Upstream license: GPL-3.0-only

The upstream source is included as a Git submodule at `vendor/iPhoneMirror`.
Do not silently copy files from it into Apache-2.0-only components. Any distributed
combined/derived implementation must satisfy GPL-3.0-only obligations. Keep the
upstream copyright and license notices with any reused source.

## BLE implementation to study/reuse

- `src/App/Services/BluetoothHidMouseService.cs`: Windows WinRT BLE HID GATT
  service, advertising, client subscription tracking, mouse/keyboard reports,
  notification pacing, and shutdown/release handling.
- `src/App/Services/BluetoothHidProtocol.cs`: report-map version.
- `src/App/Services/BluetoothClientRouteTable.cs`: explicit phone/client binding.
- `src/App/Services/BluetoothMouseOrientationMapper.cs`: orientation mapping.
- `src/App/Services/BluetoothMouseReportCoalescer.cs`: bounded mouse-motion queue.

The upstream service is an application-internal C# class, not a standalone NuGet
library. Its current project also depends on the iPhoneMirror WPF application
and supporting services. The existing Rust BLE controller must not be replaced
until a standalone integration boundary has been built and verified.

## Capability boundary

iPhoneMirror Bluetooth mode provides BLE HID mouse/pointer and keyboard input
through iOS AssistiveTouch. Its experimental absolute-mouse mode is still a
pointer mode. It does not provide true Digitizer multi-touch or simultaneous
two-finger pinch gestures.

## Integration sequence

1. Build a small, isolated adapter around the upstream BLE service (or extract
   the required source with its dependencies and GPL notices).
2. Expose a narrow JSON-lines IPC contract to the Rust process.
3. Route GPUI pointer down/move/up and keyboard input through that adapter.
4. Stop the existing Rust GATT advertiser before starting the adapter; never
   run two HID advertisers for the same application at once.
5. Validate iPhone 12 and iPhone 17 pairing, subscriptions, click, drag, key
   input, absolute pointer mapping, reconnect, and release-on-shutdown.
6. Remove the old Rust BLE path only after the new path passes device tests.

No build or real-device validation is implied by adding this upstream pin.
