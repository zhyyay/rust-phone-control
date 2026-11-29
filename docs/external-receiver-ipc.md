# External AirPlay receiver video IPC

The application exposes a loopback-only UDP endpoint while its built-in AirPlay
runtime is running. It is intended for an optional, separately installed
receiver/GStreamer pipeline. No external receiver executable or GPL/LGPL
runtime is bundled by this repository.

## RTP/H.264 endpoint

Call `airplay::external_rtp_ipc_addr()` after starting the receiver. The returned
IPv4 loopback address and ephemeral UDP port are the destination for the
external GStreamer RTP output.

The receiver accepts standard RTP v2 packets with H.264 RFC 6184 packetization:
- single NAL unit packets (types 1–23);
- STAP-A aggregation packets (type 24);
- FU-A fragmentation packets (type 28).

The Rust side validates RTP framing, sequence continuity and access-unit
boundaries, reconstructs Annex-B start codes, and places complete access units
in a bounded queue. Access units larger than 8 MiB are rejected. Packet loss
discards the damaged access unit through its marker boundary; the next RTP
timestamp can begin a fresh unit. The queue capacity defaults to four units. Startup and queue-overflow recovery
gate decoder input until an IDR access unit arrives, preventing arbitrary P-frame
loss from corrupting the decode reference chain.

The AirPlay runtime starts a dedicated Media Foundation decode worker when the
Windows decoder runtime is available. It collects SPS/PPS (including when they
arrive in a separate access unit), derives dimensions from SPS, initializes the
decoder, and waits for an IDR before submitting dependent pictures. Decoded NV12
frames are published into the existing latest-frame mailbox consumed by GPUI.
The worker is stopped and joined as part of receiver shutdown.

The public `airplay::try_take_external_rtp_access_unit()` API remains available
for diagnostics or a custom consumer, but it must not be consumed concurrently
with the built-in decoder worker because both read from the same queue.

This path expects the external receiver to output clear H.264. It does not
decrypt FairPlay-encrypted video or implement SAP key negotiation. The built-in
AirPlay path still requires an authorized FairPlay SAP provider for protected
iPhone mirroring.

## Length-prefixed TCP alternative

A second generic loopback endpoint is available through
`airplay::external_video_ipc_addr()`. Its wire format is a four-byte
big-endian unsigned length followed by one complete Annex-B access unit. The
maximum frame is 8 MiB and the bounded queue defaults to four units. This
alternative is useful for a receiver that already emits complete access units;
it is not the iMirror GStreamer RTP wire format.

## Security and licensing

Both endpoints bind to IPv4 loopback only and reject non-loopback peers. They
are local IPC interfaces, not network-facing receiver ports. The current API
does not authenticate local processes, so do not treat it as a boundary between
mutually untrusted local users.

This project remains Apache-2.0 and does not copy or bundle UxPlay, GStreamer,
or other GPL/LGPL components. A separate process boundary alone does not
automatically settle GPL compatibility or distribution obligations. Any
third-party receiver must be reviewed and installed/distributed under its own
applicable license terms. No FairPlay/SAP keys or DRM bypass are implemented
by these IPC adapters.
