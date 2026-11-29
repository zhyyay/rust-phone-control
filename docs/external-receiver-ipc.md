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

Call `airplay::try_take_external_rtp_access_unit()` from a dedicated media
worker, not from the GPUI render callback. The result is compressed Annex-B
H.264. It is not decoded, and this transport does not decrypt FairPlay-encrypted
video. The existing Media Foundation pipeline can accept clear Annex-B access
units once a valid stream configuration (SPS/PPS and dimensions) is available.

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
