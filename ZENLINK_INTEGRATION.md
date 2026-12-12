# ZenLink integration — legacy reference

> **Status: legacy / not the active desktop mirroring backend.**
>
> The normal desktop Start action now calls `airplay::start()`, which starts the pinned iPhoneMirror Core runtime. The ZenLink AirPlay receiver and ZenLink VideoView are not started by that action.
>
> This document is retained temporarily as provenance and migration history. Do not use it as the description of the current runtime. The ZenLink crates and Apple-device support are being audited separately; they must not be removed until USB/RemotePairing dependencies and all remaining references have been checked.

## Upstream provenance

- Repository: https://github.com/zenvyzenshiro/zenlink
- Previously pinned revision: `b41ecb04bce27e784c180ca2ad725c948b9b8926`
- License: GPL-3.0; preserve upstream copyright and license notices.

## Cleanup notes

- The current wireless mirroring path is iPhoneMirror Core.
- The old ZenLink AirPlay and video integration is legacy code.
- `zenlink-apple` and `zenlink-core` may still support Apple USB discovery, RemotePairing provisioning or coordinate transforms. Audit these crates independently from the old AirPlay/video crates.
- Do not delete the ZenLink submodule or vendor sources as a blanket operation. Remove only verified-unused crates and assets in a separate, build-validated change.
