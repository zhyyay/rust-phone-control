# ZenLink AirPlay integration

## Pinned upstream

- Repository: https://github.com/zenvyzenshiro/zenlink
- Commit: `b41ecb04bce27e784c180ca2ad725c948b9b8926`
- Imported crate: `ZenshiroDev/crates/zenlink-airplay`
- Native FairPlay implementation: `ZenshiroDev/resources/windows/native/playfair`
- License: GPL-3.0; preserve the upstream license and copyright notices.

The upstream receiver is an AirPlay 1 / Apple TV 3-style legacy pairing receiver. It implements fixed FairPlay setup responses, pair-verify, SETUP key extraction, AES-CTR mirror stream decryption, H.264/HEVC configuration delivery, and optional AAC-ELD audio. It is not an Apple-authorized AirPlay 2 SAP SDK and compatibility with iPhone 12/iPhone 17 and the installed iOS versions must be verified on physical devices.

## Checkout

Clone with submodules, or run:

```powershell
git submodule update --init --recursive
```

The root Cargo manifest references the upstream crate directly. CI checks out the pinned submodule and regenerates the lockfile before building.

## Integration boundary

This commit pins and compiles the upstream receiver as a dependency. It does not yet switch the desktop app's default receiver, start the upstream server, or connect its frame sink to the existing Media Foundation / GPUI display pipeline. Keep the current receiver fail-closed until the runtime bridge, DLL loading, lifecycle, port ownership, and real-device tests are complete.

## Video path

ZenLink's sink delivers a decoder description (avcC/hvcC) and 4-byte length-prefixed access units after FairPlay key recovery and AES-CTR decryption. The desktop bridge must validate codec configuration, convert H.264 AVCC access units to Annex-B, feed the existing Media Foundation decoder, and publish decoded frames to the existing latest-frame mailbox. HEVC remains disabled until a working HEVC decoder is available on the target PC.
