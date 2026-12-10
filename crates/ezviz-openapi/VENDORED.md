# Vendored `ezviz-openapi`

- Source: `Zakarialabib/ezviz-openapi-rs` rev `1994b4e6a5d02e16bcd66b124a9b1f2267ceb42a`,
  crate `ezviz-openapi` 0.1.0, MIT (see `LICENSE`).
- Absorbed as workspace member `crates/ezviz-openapi`; `cctv-driver` uses a path dependency
  (`crates/cctv-driver/Cargo.toml`) behind the `ezviz` feature. The former git dependency in the
  workspace root was removed.
- The `pc-sdk` feature is preserved (`libloading`, optional).

## Build caveat
The vendored crate's dev-dependency `wiremock 0.6` is not present in the offline cargo cache, and
the workspace also needs `iroh`/`insta`/`cc` (aws-lc-rs) for other members. A full
`cargo check -p cctv-driver --features ezviz` therefore cannot complete offline here. The library
itself was checked with:
`cargo check -p ezviz-openapi --offline --no-default-features` (passes; TLS features intentionally
disabled for that check).

`Cargo.lock` was not regenerated offline; the path dependency and cached `smallvec` resolution will
be updated by the next online/CI build. Do not `--locked` until that update is committed.