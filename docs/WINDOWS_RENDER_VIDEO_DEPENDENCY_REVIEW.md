# Windows Rendering and Video Dependency Review

Status: source-level review completed; distribution/package review remains open.
Branch reviewed: `feature/phase1-foundation`
Reviewed lockfile commit: `aad23fd961f96d2f49c7c12ff21cd0ac5e405eca`

## 1. Findings

### GPUI and graphics stack

- The application directly depends on `gpui-kit = 0.10.0`.
- The locked GPUI family includes `gpui-kit`, `gpui-base`, `gpui-component`, `gpui-pre`, `gpui-pre-platform`, and `gpui-pre-windows`, all at the versions recorded in `Cargo.lock`.
- The GPUI graph also contains `wgpu`, `wgpu-core`, `wgpu-hal`, and `ash`. These are part of the framework's cross-platform graphics dependency graph; their presence in the lockfile alone does not prove that every backend is shipped or loaded by the Windows release.
- The Windows preview renderer in `src/video_renderer.rs` calls Direct3D 11 / DXGI APIs through the `windows` crate (aliased as `windows_062`). It borrows the GPUI HWND and creates an owned child preview surface/swap chain.
- The direct Windows dependencies include `windows 0.62.2`, `raw-window-handle 0.6.2`, and `libloading 0.8`.

### Video decoding

- The decoder implementation is `src/airplay/decoder.rs`.
- It uses Windows Media Foundation COM interfaces and the system MFT registry to enumerate local synchronous H.264/HEVC decoder transforms.
- The source links `mfplat` for `MFStartup` / `MFShutdown` and calls Media Foundation APIs through the Windows SDK bindings.
- The reviewed lockfile contains no dedicated FFmpeg, OpenH264, or other bundled H.264 codec crate. The current design therefore relies on Windows-provided Media Foundation transforms rather than shipping an identified third-party codec library.
- This is a source/lockfile finding, not proof that no external codec binary, plugin, or vendor runtime is ever packaged. Release artifacts and installer scripts still need inspection.

## 2. License audit evidence

- The repository's Cargo Deny workflow for this reviewed commit completed successfully: advisories, bans, licenses, and sources all reported `ok`.
- The policy checks the Windows MSVC target with all features and allows the currently configured license set. This establishes policy compliance against that allowlist, not an Apache-2.0 license grant for the application.
- The root package still declares `GPL-3.0-only`, and the root `LICENSE` remains GPL-3.0. The prior license migration audit remains authoritative: the project has **not** migrated to Apache-2.0.
- Cargo metadata and Cargo Deny do not audit Windows system components, vendor SDK agreements, fonts, icons, bundled assets, installer payloads, or the licensing/redistribution terms of any future FairPlay provider.

## 3. Distribution implications

1. Treat Media Foundation, Direct3D 11, DXGI, and COM as Windows platform APIs in the current architecture. Do not add redistributable DLLs or codec packs to the installer without a separate provenance and redistribution review.
2. Keep the Windows crate bindings as API declarations; their use does not itself mean the application redistributes the Windows SDK runtime.
3. Before publishing a Windows package, enumerate every file in the release/installer output and classify it as application-owned, Rust dependency, Windows system component, or vendor-provided binary.
4. Generate a third-party notices bundle from the exact release build, including license texts and attribution notices required by the locked dependencies. Preserve notices for embedded framework assets and fonts, not only Rust crate source packages.
5. Re-run `cargo deny check --all-features` on the release commit and retain the workflow result alongside the release SBOM/notices.
6. Do not change `package.license` or replace the GPL license file until source ownership, contributor permissions, imported code, assets, and dependency obligations have been cleared.

## 4. Remaining review gates

- [ ] Inspect GPUI package source archives and embedded assets for notices that must accompany distribution.
- [ ] Inspect the actual Windows release/installer workflow and enumerate shipped DLLs, resources, fonts, and codec components.
- [ ] Confirm the exact Windows Media Foundation decoder implementation selected on supported Windows versions and whether any optional vendor MFT is installed separately.
- [ ] Create a release SBOM and third-party notices directory from the final Windows artifact.
- [ ] Complete the repository-wide ownership and contributor-rights gate before any Apache-2.0 migration.

## 5. Reproducible checks

```powershell
cargo deny check --all-features
cargo tree --target x86_64-pc-windows-msvc -e normal
cargo tree --target x86_64-pc-windows-msvc -i gpui-kit
cargo tree --target x86_64-pc-windows-msvc -i windows
```

For the final package, inspect the actual installer/archive contents rather than inferring its contents from `Cargo.lock`.
