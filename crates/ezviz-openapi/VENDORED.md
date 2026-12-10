# Vendored `ezviz-openapi`

- Source: `Zakarialabib/ezviz-openapi-rs` rev `1994b4e6a5d02e16bcd66b124a9b1f2267ceb42a`,
  crate `ezviz-openapi` 0.1.0, MIT (see `LICENSE`).
- Absorbed as workspace member `crates/ezviz-openapi`; `cctv-driver` uses a path dependency
  (`crates/cctv-driver/Cargo.toml`) behind the `ezviz` feature. The former git dependency in the
  workspace root was removed.
- The `pc-sdk` feature is preserved (`libloading`, optional).

## Verification (online, after vendoring)
`cargo check -p cctv-driver --features ezviz` passes. `cargo test -p cctv-driver --features ezviz`
passes: 86 lib tests + 8 ezviz integration + 9 ONVIF integration (103 total), including the 8
`onvif::soap` clock/digest tests and the PRE_AUTH/device-clock session test and the clock-failure local-clock fallback test. `Cargo.lock` was regenerated online and includes the path dependency.