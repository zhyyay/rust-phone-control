# External AirPlay Receiver Bridge

## Purpose and boundary

The Windows app can launch an independently installed receiver process and ingest its H.264 RTP output for the existing Media Foundation decoder and GPUI preview. This bridge does **not** implement AirPlay discovery, pairing, FairPlay SAP, or sender authentication on behalf of that process. The external program must itself be a legally usable AirPlay **screen-mirroring receiver** for the target iOS devices.

No external receiver is currently certified or bundled by this repository. This document defines the integration contract; it is not a recommendation to download an arbitrary receiver or a claim that a compatible provider is available.

## Runtime flow

1. The app starts its preview/decoder runtime and binds a UDP socket to `127.0.0.1` on an ephemeral port.
2. The app launches the configured executable directly (no shell) and passes the endpoint through argument placeholders and environment variables.
3. The external receiver performs its own discovery, pairing, authentication, and AirPlay screen-mirroring negotiation.
4. The external receiver sends H.264 RTP datagrams to the loopback endpoint.
5. The app validates RTP, reassembles complete H.264 access units, waits for a usable IDR/reference chain, and submits access units to Media Foundation.
6. Successfully decoded frames are published to the preview mailbox and rendered by the desktop UI.

Starting the child process or receiving RTP packets is not proof of a working mirror. Acceptance requires a real iPhone frame to decode and appear in the desktop preview.

## Launch configuration

In the desktop UI, enter the external receiver executable's full path and a JSON array of individual arguments. Do not enter a shell command string.

Supported argument substitutions:

| Placeholder | Meaning |
|---|---|
| `{rtp_host}` | Loopback destination host (`127.0.0.1`) |
| `{rtp_port}` | Ephemeral UDP destination port |
| `{rtp_url}` | `udp://127.0.0.1:<port>` |

The same endpoint is passed as environment variables:

- `RUST_PHONE_CONTROL_RTP_HOST`
- `RUST_PHONE_CONTROL_RTP_PORT`
- `RUST_PHONE_CONTROL_RTP_URL`
- `RUST_PHONE_CONTROL_RTP_PAYLOAD=H264`
- `RUST_PHONE_CONTROL_RTP_BIND=127.0.0.1`

Example argument JSON (only if the chosen vendor explicitly documents these options; option names below are illustrative, not a supported receiver command):

```json
["--video-output", "{rtp_url}"]
```

Do not assume that an arbitrary receiver supports these variables. Verify its documented RTP/H.264 output interface first.

## Media output contract

- Send standard RTP v2 UDP datagrams to the supplied loopback endpoint.
- Payload must contain H.264 RTP packetization supported by the current assembler: single NAL units (types 1–23), STAP-A (24), and FU-A (28).
- Set the RTP marker bit on the final packet of each access unit and use a consistent RTP timestamp for packets belonging to that access unit.
- Maintain monotonically increasing 16-bit RTP sequence numbers within a stream; sequence gaps invalidate the incomplete access unit and trigger recovery at a later IDR.
- Supply SPS/PPS and a decodable IDR after startup, stream restart, packet loss, or a source/SSRC change.
- Keep the RTP destination on loopback. The ingest socket rejects non-loopback peers.
- The current path is H.264; HEVC output is not accepted by this bridge.

## Process lifecycle and diagnostics

- The executable is started without shell interpolation; arguments are passed as separate OS arguments.
- stdin is disconnected; stdout and stderr are inherited for diagnostics.
- The app monitors the child and attempts up to five automatic restarts with bounded backoff.
- Use **刷新状态** to inspect process status, restart count, RTP packet/byte counts, last packet age, access-unit queue drops, malformed packet counts, decoder initialization/rebuild counts, decode errors, decoded frame count, dimensions, and last decoded-frame age.
- Use **停止** to terminate and reap the external process and stop the preview runtime.

## Vendor qualification checklist

Before using a third-party executable, obtain written confirmation of:

1. Windows x64 support and compatibility with the target iPhone/iOS versions.
2. AirPlay screen-mirroring receiver support (not audio-only, sender-only, or casting of a local file).
3. Its own legal receiver-side pairing and FairPlay/MFi authorization path.
4. A documented H.264 RTP output mode matching the contract above, including packetization and marker/timestamp behavior.
5. Licensing, redistribution, runtime, per-device, and commercial-use terms.
6. A supported test procedure and a way to obtain diagnostics without exposing secrets or private device traffic.

Do not patch around failed authentication, replay captured handshakes, or treat a child process running as a successful connection.

## Current limitations

- This bridge is an integration interface, not an AirPlay receiver backend by itself.
- The built-in receiver and external receiver modes are mutually exclusive.
- The current bridge consumes H.264 RTP; it does not accept encrypted AirPlay media packets or perform FairPlay decryption.
- No vendor candidate has yet been verified against the qualification checklist.
- Real-device acceptance requires decoded and visibly presented frames, not merely process startup or RTP counters.
