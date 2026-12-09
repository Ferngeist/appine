# Alpine input fetch

## Overview

Build-time acquisition of pinned Alpine ARM64 inputs. GuestPort uses only the minirootfs; it does not call this script on the device.

## Interface

- `fetch-rootfs [--minirootfs-only] [output-directory]` prints artifact paths, with the minirootfs last. The default directory is the Appine workspace's `target/rootfs`. [fetch-rootfs:--minirootfs-only] [fetch-rootfs:out] [fetch-rootfs:fetch_package]

## Invariants

- Reuse a cached artifact only if its digest matches the pin. A new minirootfs must match its pin and, if `gpg` and `gpgv` are available, have a signature matching the pinned release-key fingerprint. `--minirootfs-only` skips the package loop, not the rootfs checks. [fetch-rootfs:check] [fetch-rootfs:fetch_package] [fetch-rootfs:verify] [fetch-rootfs:--minirootfs-only]

## Side Effects

- Creates the cache directory, fetches absent or mismatched artifacts from Alpine, and writes `.part` files before renaming verified downloads into place. Signature verification uses a temporary keyring. [fetch-rootfs:out] [fetch-rootfs:fetch_package] [fetch-rootfs:verify] [fetch-rootfs:url]

## Verification

- Run from this directory: `sh -n fetch-rootfs`.
- Verify the packaged build inputs from the GuestPort root with `./scripts/verify-spike-apk` after building the APK.
