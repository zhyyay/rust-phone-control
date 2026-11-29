# Third-party notices

## UxPlay PlayFair

The PlayFair implementation under vendor/uxplay/lib/playfair/ is copied from
the iMirror Windows repository's pinned UxPlay vendor tree
(phh235/iphone-mirror-windows, commit
91e88e1423d2b7c253d4da1bcc951142e74ff035; upstream UxPlay commit
f2c4a66e704859e791e139db4f3fdba79cd838f9).

The PlayFair core files are licensed under GPL-3.0-only. The original
license is retained at vendor/uxplay/lib/playfair/LICENSE.md.

## ShairPlay FairPlay compatibility wrapper

The M2 response records in src/airplay/playfair.rs are reproduced from
vendor/uxplay/lib/fairplay_playfair.c, copyright (C) 2018 Juho Vähä-Herttua,
licensed under LGPL-2.1-or-later. The original wrapper and headers are
retained under vendor/uxplay/lib/. The LGPL license text is in
LICENSES/LGPL-2.1-or-later.txt.

## Existing Apache-2.0 material

The project's pre-existing Apache-2.0 license text is retained at
LICENSES/Apache-2.0.txt. The combined application is distributed under
GPL-3.0-only because it statically links the GPL-3.0 PlayFair implementation.
This notice does not remove separate rights granted by Apache-2.0 to
pre-existing files.

## Compatibility and legal notice

This is a legacy reverse-engineered compatibility implementation, not an
Apple-provided SDK. The UxPlay upstream project itself notes that the legal
status of the third-party PlayFair library is unclear. Inclusion here is not
a representation that Apple has endorsed the implementation or that every
device or OS version will accept it.

The legacy M4 behavior echoes the final 20 bytes of M3 and does not
independently authenticate the SAP response. The M3 record is retained for
the subsequent 72-byte SETUP ekey unwrap. A successful build or RTSP response
does not prove that an iPhone completed secure mirroring.