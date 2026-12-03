# Windows Release Packaging Audit

Status: no Windows installer or distributable release pipeline is configured on `feature/phase1-foundation`.
Reviewed branch: `feature/phase1-foundation`
Review date: 2026-12-04

## 1. Repository evidence

- `.github/workflows/ci.yml` is a validation workflow only. It runs formatting, `cargo test --all-targets`, and `cargo check --all-targets` on `windows-latest`.
- `.github/workflows/license-audit.yml` runs Cargo Deny. It does not build or publish an application package.
- No root `build.rs`, `package.json`, WiX `.wxs` definition, NSIS `.nsi` script, or root-level release workflow was found in the reviewed branch.
- `Cargo.toml` defines the `phone-desktop` executable and release profile, but no packaging tool or installer target.
- `README.md` documents running the app with Cargo and explicitly says no external receiver backend is bundled.
- `THIRD_PARTY_NOTICES.md` already documents GPUI Kit / Zed snapshot notices and the bundled Lucide / Feather-derived icon licenses. It also explicitly states the root project remains GPL-3.0-only.

This is a repository-tree finding. It does not rule out a private/manual packaging process outside the repository.

## 2. Current release status

There is currently no repository-defined Windows installer/archive whose contents can be enumerated. Therefore:
- no claim is made that a Windows installer exists;
- no DLL, font, codec, or external receiver binary is claimed to be included;
- the Cargo Deny result is a dependency-policy check, not an artifact-level SBOM or installer audit;
- the project is not ready to make an Apache-2.0 distribution claim while root metadata and ownership review remain unresolved.

## 3. Required release pipeline before distribution

When packaging is introduced, the workflow should:

1. Build only the intended executable(s) for `x86_64-pc-windows-msvc` in release mode.
2. Stage the executable and explicitly approved runtime files into a clean directory.
3. Record a sorted file manifest with SHA-256 hashes for every staged file.
4. Classify each staged file as application-owned, Rust dependency, Windows system component, bundled asset/font, or vendor-provided component.
5. Generate an SBOM from the exact locked release build and preserve dependency license texts and required attributions.
6. Copy `THIRD_PARTY_NOTICES.md` and applicable license texts into the package (or another equally accessible distribution location).
7. Fail the packaging job if an unreviewed DLL, codec, external receiver, font, or asset appears in the staging directory.
8. Upload the staged package and manifest as CI artifacts for review before creating a public release.
9. Run `cargo deny check --all-features` on the same commit and attach the audit result to the release record.

Do not bundle Windows system DLLs or optional Media Foundation transforms by default. The current decoder uses Windows Media Foundation APIs; actual decoder availability is supplied by the target Windows installation and must be qualified on supported Windows versions.

## 4. Minimal staging manifest format

The release job should produce a UTF-8 TSV or CSV with at least:

```text
relative_path,sha256,size_bytes,component_class,origin,license_or_terms,notice_included,review_status
```

Every file in the package must have one row. A missing origin, license/terms, or review status is a release blocker unless the file is a documented Windows system component that is not actually redistributed.

## 5. Release gate checklist

- [ ] Decide the supported Windows versions and architecture.
- [ ] Add a reproducible release build and packaging workflow.
- [ ] Produce and inspect the first package file manifest.
- [ ] Verify GPUI embedded assets and fonts in the actual binary/package.
- [ ] Confirm no unapproved codec, FairPlay provider, or external receiver binary is bundled.
- [ ] Generate SBOM and third-party notices from the exact release commit.
- [ ] Resolve repository-wide copyright/contributor permissions before any relicensing.
- [ ] Confirm root `Cargo.toml` license metadata and `LICENSE` agree with the rights actually granted.

## 6. Reproducible checks

```powershell
cargo fmt --all -- --check
cargo test --all-targets
cargo check --all-targets
cargo build --release --bin phone-desktop --target x86_64-pc-windows-msvc
cargo deny check --all-features
```

The build command creates an executable; it is not, by itself, an installer or a complete redistributable package.
