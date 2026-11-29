# FairPlay SAP Provider Integration

The canonical integration and security requirements are maintained in
[FAIRPLAY_PROVIDER_INTEGRATION.md](FAIRPLAY_PROVIDER_INTEGRATION.md).

Important current behavior: the built-in receiver does not implement Apple's
proprietary FairPlay SAP transform. Without an explicitly configured,
authorized `FairPlaySapProvider`, an incoming FairPlay M1 request fails closed
with **503 Service Unavailable**. Do not interpret discovery, Pair-Verify,
test-provider handshakes, or media-port negotiation as successful screen
mirroring.

A release must not enable a provider until it passes the acceptance gate in
the canonical document, including authenticated M1/M3 exchange, stream-key
resolution, teardown/zeroization checks, and real-device decoded-frame
presentation. Do not use placeholder challenges, captured responses, fixed
keys, or unlicensed/copyleft provider code.
