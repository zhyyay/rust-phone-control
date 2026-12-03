# Cargo dependency license inventory (snapshot)

## Scope and method

This is a structural inventory of the committed `Cargo.lock` and `deny.toml` on branch `feature/phase1-foundation`. It is not a legal opinion and does not independently establish the license of every dependency.

The lockfile was inspected by package entry and source field. The repository's existing Cargo Deny policy was also inspected. The CI workflow runs `cargo-deny-action` with `cargo deny check --all-features`.

## Lockfile snapshot

| Item | Count |
|---|---:|
| Locked package entries | 841 |
| crates.io registry packages | 839 |
| Local/workspace packages | 2 |
| Git-sourced packages | 0 |

The two local entries are:

- `rust-phone-control 0.1.0` — root package; `Cargo.toml` declares GPL-3.0-only.
- `mdns-sd 0.21.7` — vendored local crate; its manifest declares `Apache-2.0 OR MIT`.

The lockfile includes the resolved graph, not just direct dependencies. Its 839 registry packages must be considered together, including Windows-targeted and optional/all-feature packages.

## Existing Cargo Deny policy

The current `deny.toml`:

- Targets `x86_64-pc-windows-msvc` and enables `all-features`.
- Allows these SPDX identifiers: `MIT`, `MIT-0`, `0BSD`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `MPL-2.0`, `Unicode-3.0`, and `CC0-1.0`.
- Has a package-specific exception allowing `GPL-3.0-only` for the root package.
- Has a package-specific exception allowing `CDLA-Permissive-2.0` for `webpki-roots`.
- Denies unknown registry and git sources, and allows only the crates.io registry.
- Warns on duplicate versions and wildcard dependency requirements.

## Findings and interpretation

1. The dependency policy already has an automated CI gate; adding a second overlapping license workflow is unnecessary at this stage.
2. The root package is explicitly exempted from the allow-list because it is GPL-3.0-only. This confirms that the current project is **not yet Apache-2.0**.
3. `MPL-2.0` is explicitly allowed. It is a file-level copyleft license and should receive a distribution-specific compatibility review; its presence in the allow-list is not proof that every intended packaging or source-combination model is compliant.
4. `webpki-roots` has a narrow CDLA-Permissive-2.0 exception. Preserve the exact upstream notices and confirm the applicable data-use conditions before redistribution.
5. The local `vendor/mdns-sd` crate is not an ordinary registry package. Its source provenance, upstream commit/version, modifications, and included license notices require a separate vendored-code review.
6. Cargo metadata does not inventory fonts, icons, images, generated files, bundled DLLs, installers, or other non-Cargo assets.
7. The 841-entry lockfile count is a package count, not a count of unique license texts. A complete license-expression report must come from the actual Cargo Deny run and be reviewed for ambiguous, missing, or custom license metadata.

## Next audit actions

- [ ] Capture and archive the current Cargo Deny job output for the exact reviewed commit.
- [ ] Review every package reported with an exception, unknown license, custom license file, or low-confidence license expression.
- [ ] Inspect the full upstream provenance and local diff for `vendor/mdns-sd`.
- [ ] Review non-Cargo assets and release bundle contents.
- [ ] Keep the root GPL declaration until source/contribution rights and the full distribution graph have been approved for relicensing.
- [ ] After approval, update the policy and root license consistently, then verify the resulting release artifacts.

## Reproducible commands

Run from the repository root using the committed lockfile:

```powershell
cargo install cargo-deny --locked
cargo deny check --all-features
cargo deny list
```

For a machine-readable inventory, retain the exact Cargo Deny version and archive its output alongside the commit SHA. Do not treat a successful allow-list check as a substitute for legal provenance review.
