# Patched dependencies

Copies of two IronRDP crates (MIT or Apache-2.0, licenses included), used through
`[patch.crates-io]` in the root `Cargo.toml`. Drop each patch once upstream has an equivalent.

- `ironrdp-rdpdr-native` 0.10.0: `redirected_root_nt_path` (`src/windows/handles.rs`) opens the
  folder through its volume device (`\Device\HarddiskVolumeN\...`, from `QueryDosDeviceW`) instead
  of `\??\C:\...`. On Windows 10 the `\??\C:` link counted as a reparse point under
  `OBJ_DONT_REPARSE`, so the root open failed with STATUS_REPARSE_POINT_ENCOUNTERED.
- `ironrdp-pdu` 0.12.0: `MIN_MODULUS_BITS` (`src/crypto/rsa.rs`) is 511 instead of 512. xrdp
  0.9.x sends a fixed 511-bit key in its license request, so with 512 every connection to it failed
  with "RSA public key modulus is shorter than 512 bits".
