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

The desktop app's normal AirPlay Start action now starts the pinned ZenLink receiver on TCP 7100, loads the bundled PlayFair DLL, and runs its server on a dedicated Tokio runtime thread. Its H.264 sink is bridged to the existing Media Foundation `H264FramePipeline` and GPUI latest-frame mailbox. The old in-tree receiver is not started by the normal Start action; its explicit FairPlay-provider entry points remain available for controlled experiments.

## Video path

ZenLink's sink delivers a decoder description (avcC/hvcC) and 4-byte length-prefixed access units after FairPlay key recovery and AES-CTR decryption. The bridge validates avcC, converts H.264 AVCC access units to Annex-B, feeds the existing Media Foundation decoder, and publishes decoded frames to the existing latest-frame mailbox. HEVC is deliberately not advertised because the target PC has no HEVC decoder. The current bridge also leaves ZenLink AAC-ELD audio output unconnected, so this integration is video-only for now.

## Runtime caveats

- The receiver uses ZenLink's legacy AirPlay 1-style pairing/FairPlay flow, not an Apple-authorized AirPlay 2 SAP SDK.
- It advertises on TCP 7100; the previous built-in receiver used TCP 7000.
- The upstream receiver is single-client and its legacy Pair-Verify behavior continues after a signature mismatch, matching its upstream implementation.
- Real iPhone 12 and iPhone 17 validation is still required. Build success does not prove iOS compatibility or visible video.
