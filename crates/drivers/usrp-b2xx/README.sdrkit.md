# usrp-b2xx in sdrkit

Vendored copy of the MIT-licensed `usrp-b2xx` crate by xAIDRA Pty Ltd (Dan Kennedy):
<https://github.com/xaidra/usrp-b2xx>, at commit
`3ae254ed62d845627715101a0e87ccd689a1f19d`.

The upstream README is [README.md](README.md) and the licence is [LICENSE](LICENSE)
(Copyright (c) 2026 xAIDRA Pty Ltd).

## Changes from upstream

At vendoring, `src/`, `LICENSE` and `README.md` are byte-for-byte upstream as of the commit above, with
these changes:

- `examples/` and the asynchronous hardware test `tests/hw.rs` are omitted, and `Cargo.toml` drops the
  `hw-tests` feature that only that test uses. The hardware test needs a device attached and an async
  test runtime; no firmware or bitstream images are bundled.
- `Cargo.toml` adds a `description`.
- The crate is an explicit member of the sdrkit Cargo workspace (`crates/drivers/usrp-b2xx`), because
  the workspace glob `crates/*/sdrkit-*` does not match its directory name.

Changes made by later tasks of the sdrkit USRP plan are appended to this list.
