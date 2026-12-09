# iPhoneMirror UI parity implementation

The desktop interface must follow the pinned upstream iPhoneMirror application
at revision `6ad13174f6929eee828040ce3d5825bde5976780`. This is a UI parity
requirement, not a loose visual inspiration. Keep the Rust/GPUI implementation
and existing AirPlay/BLE business logic, but reproduce the upstream information
architecture, control placement, iconography, and interaction affordances.

## Upstream visual reference

Primary source: `src/App/MainWindow.xaml`, with toolbar behavior in
`src/App/Controls/AdaptiveToolbar.cs` and
`src/App/MainWindow.PreviewToolbar.cs`.

- Main window baseline: 1540 x 900, centered (minimum-size enforcement remains to be added).
- Windows 11 Mica / rounded window presentation.
- Left navigation: Fluent NavigationView, compact width 48, expanded width
  208, minimal pane by default.
- Header: iPhoneMirror title, version/status badge, driver/capture status,
  capture action, minimize/maximize/close controls.
- Main workspace: device/source panel on the left, preview stage in the center,
  optional control/settings panel on the right. Panels reveal/close without
  changing the preview's ownership.
- Device cards: rounded 10-12px cards, selected state with accent border and
  fill, 36px device glyph tile, device name and connection state.
- Preview: dark/neutral stage, aspect-fit device content, upstream floating
  toolbar and status strip; toolbar adapts to available width and preserves
  horizontal scrolling.
- Settings: right-side reveal panel with header/close action and category tabs.
- Typography, spacing, surfaces, border radii, hover/pressed/selected states,
  and status colors should track the upstream Fluent theme.

## Required Fluent Symbol icon mapping

Use the same Fluent System Icons (regular weight) and symbol sizes as upstream;
do not substitute emoji, arbitrary Unicode glyphs, or a different icon family.

| UI action | Upstream symbol |
| --- | --- |
| Mirroring navigation | PhoneDesktop24 |
| Devices navigation | ProjectionScreen24 |
| Device hub navigation | Apps24 |
| Settings navigation | Settings24 |
| Device binding / USB | UsbPlug24 |
| Output / recording | VideoRecording20 |
| Driver manager | DeveloperBoard20 |
| About | Info24 |
| Refresh devices | ArrowClockwise20 |
| Close panel | Dismiss20 |
| Cursor / control | Cursor20 |
| Preview recording | VideoRecording20 |
| Image adjustments | ImageEdit20 |
| Open preview window | WindowNew20 |
| Screenshot | Screenshot20 |
| Copy | Copy20 |
| Open folder | FolderOpen20 |
| Full screen | FullScreenMaximize20 |
| Keyboard mapping | Keyboard20 |

## Implementation rules

1. Port the layout and controls to GPUI; do not embed or run the WPF app.
2. Reuse exact upstream SVG/font assets where licensing and packaging permit.
   Preserve the upstream and icon-font license notices. If the exact icon font
   cannot be embedded in GPUI, render the same Fluent symbol artwork as SVG.
3. Match button order, icon size, hit target, tooltip, active/disabled state,
   hover/pressed treatment, and keyboard accessibility.
4. Keep the device panel, preview stage, and settings panel as distinct layout
   regions. Do not move device controls into the preview or create duplicate
   settings buttons.
5. Keep BLE HID and AirPlay status visible in the same relevant panel as the
   upstream UX; do not imply USB is required for wireless mirroring.
6. Preserve all current Rust functionality and native preview HWND lifecycle.
   UI refactoring must not recreate/destroy the native preview child on every
   render.
7. Replace the current ZenLink branding with iPhoneMirror branding throughout
   the user-facing application, resources, window title, and installer metadata.

## Progress

- The main header branding in `src/app.rs` now says iPhoneMirror.
- The device panel is 300px, the settings panel is 362px, and the default
  window is 1540 x 900. Neutral stage surfaces follow the Fluent palette.
- The mirroring navigation item now switches the left panel to a dedicated
  mirroring-actions list; the devices item switches back to the device list.
  Wi-Fi touch and BLE HID actions are wired; USB is explicitly non-required for
  wireless operation.
- The full navigation rail, exact Fluent icon assets, adaptive preview toolbar,
  device/settings reveal panels, and upstream button interactions remain to
  be ported. Do not claim UI parity until these are implemented and visually
  checked against the pinned upstream application.
