# License migration audit: GPL-3.0-only to Apache-2.0

## Status

**Not migrated.** The repository currently declares GPL-3.0-only. Do not describe releases as Apache-2.0 until the provenance and dependency review is complete and the repository metadata, license text, notices, and distribution artifacts agree.

## Confirmed repository facts

| Item | Current observation | Required action |
|---|---|---|
| Root package metadata | `Cargo.toml` declares `license = "GPL-3.0-only"` | Change only after confirming every covered source file can be relicensed |
| Root license file | `LICENSE` contains GNU GPL version 3 text | Replace with the approved Apache-2.0 text only after rights review |
| Vendored mDNS crate | `vendor/mdns-sd/Cargo.toml` declares `Apache-2.0 OR MIT` | Preserve upstream copyright/license notices and verify the vendored source matches its declared upstream release |
| Third-party Rust dependencies | Root manifest lists crates from crates.io and Windows-specific dependencies | Generate a complete resolved dependency/license inventory from the committed lockfile, including transitive and target-specific dependencies |
| Project source provenance | Not established by this audit | Review authorship, imported/copied code, contributor permissions, and any code adapted from external projects |
| FairPlay provider | No production provider is present | Keep provider integration disabled until authorization, licensing, and vendor provenance are documented |

## Required review before migration

1. Identify every source file and its author/contributor history. Confirm the project has the rights needed to offer those files under Apache-2.0; a repository owner cannot unilaterally relicense contributions without the necessary rights.
2. Review all copied, adapted, and vendored code. Record upstream repository, exact version/commit, original license, copyright notices, and local modifications.
3. Generate a machine-readable inventory from the committed `Cargo.lock` for all direct and transitive dependencies, including Windows-only dependencies. Check license expressions against the intended distribution model and investigate missing/ambiguous metadata manually.
4. Review build tools, generated code, assets, fonts, icons, documentation, and bundled binaries separately; Cargo dependency metadata does not cover all distributed material.
5. Decide whether any incompatible component must be replaced, isolated as an optional separately licensed component, or excluded from distribution. Do not assume dynamic linking automatically resolves license obligations.
6. Obtain explicit approval for the resulting license and distribution model before changing the root package declaration or replacing `LICENSE`.
7. Add the final Apache-2.0 license text, required third-party notices, and a reproducible license-check job. Verify packaged release contents, not only the source tree.

## Release gate

A migration is complete only when all of the following are true:

- [ ] Source and contribution rights are documented.
- [ ] Vendored and copied code has traceable provenance and compliant notices.
- [ ] Direct and transitive dependency inventory has been reviewed for every shipped target.
- [ ] Windows-only dependencies and bundled runtime components have been reviewed.
- [ ] Assets, generated files, and documentation have been reviewed.
- [ ] Any separately licensed components are clearly isolated and their terms are disclosed.
- [ ] Root `Cargo.toml`, `LICENSE`, `NOTICE`, package metadata, and release artifacts consistently reflect the approved licensing model.
- [ ] CI checks the inventory and fails on unknown or newly incompatible licenses.

## Safety rule

Do not change `license = "GPL-3.0-only"` to `Apache-2.0` as a cosmetic metadata edit. Do not delete existing copyright notices or overwrite upstream license files. If provenance or rights are uncertain, stop and resolve that uncertainty before distributing under a new license.
