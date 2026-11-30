# FairPlay SAP vendor inquiry

This document is a ready-to-send technical inquiry for a vendor or Apple MFi contact. It does not assert that any vendor currently offers a compatible product.

## Project requirements

We are developing an independent Windows x64 AirPlay screen-mirroring receiver in Rust. The target is wireless mirroring from iPhone 12 and iPhone 17 to a Windows PC on the same LAN. The PC has no requirement for a phone data cable. The receiver already has discovery, RTSP framing, pairing/approval, media transport, and H.264 decode plumbing; the missing production dependency is an authorized receiver-side FairPlay SAP implementation and its credentials.

We require a separately licensable provider or SDK that can be integrated through a narrow adapter boundary. We do not want to copy or link GPL/LGPL receiver implementations.

## Questions requiring written answers

1. **Receiver role:** Does your product explicitly support a third-party Windows x64 AirPlay *screen-mirroring receiver*? Please distinguish this from AirPlay audio playback, AirPlay sender functionality, Apple TV deployment, or CarPlay.
2. **SAP operations:** Does it implement the receiver-side operations needed for the complete exchange (M1, M2 generation, M3 authentication, M4 response) and subsequent stream-specific video key/IV resolution? If any operation is outside scope, identify it.
3. **Authorization material:** Which Apple-issued authentication IC, certificate, provisioning process, hardware token, driver, or other credentials are required? Can the solution operate on a conventional Windows PC without a dedicated MFi module?
4. **Platform support:** Which Windows versions, CPU architectures, APIs, and iOS versions/device generations are supported? Are iPhone 12 and iPhone 17 supported?
5. **Integration model:** Is a C ABI, DLL, static library, service, or documented IPC interface available? Can the provider be isolated as a separately licensed adapter without distributing proprietary source?
6. **Licensing and redistribution:** What are the licensee eligibility requirements, development fees, per-device or per-product royalties, runtime redistribution rights, territory restrictions, and certification obligations?
7. **Security lifecycle:** How are credentials protected and provisioned? How are replay, session isolation, revocation, firmware/SDK updates, and key zeroization handled?
8. **Validation:** Can you provide authorized M1/M2/M3/M4 and stream-key test vectors or a vendor test harness, plus a supported interoperability test procedure?
9. **Commercial path:** What is the process and expected lead time to obtain an evaluation package, technical documentation, and a written licensing proposal?

## Ready-to-send message

**Subject:** Inquiry: authorized Windows x64 AirPlay screen-mirroring receiver SAP SDK

Hello,

We are developing a Windows x64 application that receives wireless AirPlay screen mirroring from iPhones. We are looking for an authorized receiver-side FairPlay/MFi-SAP SDK or provider that can be integrated into our Rust application as a separately licensed component.

Could you confirm whether you support third-party Windows screen-mirroring receivers (not only AirPlay audio or sender use), and whether your SDK covers the full receiver-side SAP exchange and video stream key/IV resolution?

We would also appreciate details on required MFi authorization, authentication IC or hardware, Windows integration options, supported iPhone/iOS generations, evaluation access, test vectors, and licensing/redistribution terms.

Our intended test devices are iPhone 12 and iPhone 17, connecting wirelessly to a Windows PC on the same LAN. We are not seeking to reuse GPL/LGPL receiver code; we need a documented, authorized integration path.

Please let us know whether this use case is supported and whom we should contact for technical and licensing discussions.

Best regards,
Rust Phone Control development team

## Go/no-go checklist

Do not implement or enable a production adapter until all are true:

- [ ] Vendor confirms in writing that Windows x64 third-party screen-mirroring receiver use is permitted.
- [ ] The exact SAP and stream-key operations required by the receiver are supported.
- [ ] Credential/authentication-IC provisioning requirements are understood and obtainable.
- [ ] iPhone 12 and iPhone 17 compatibility is confirmed or testable.
- [ ] SDK license permits the intended development, runtime use, and distribution model.
- [ ] Authorized positive and negative test vectors or a vendor test harness are available.
- [ ] Adapter passes the repository's session isolation, replay rejection, teardown, and zeroization acceptance tests.
- [ ] Real-device testing presents decoded frames in the Windows preview.

A statement that a product is merely “AirPlay compatible” is not sufficient evidence that it supplies receiver-side FairPlay SAP for Windows screen mirroring.

## Current project safety rule

Until a provider passes the go/no-go checklist, keep the built-in receiver fail-closed when no provider is configured. Do not fabricate challenges, replay captured exchanges, derive guessed media keys, or report RTSP/Pair-Verify success as completed screen mirroring.
