# Aquarius SDK for Rust

Use `Network`, `Asset` and `Contract` to resolve Stellar assets and build typed calls. Use `parse_limit_order_record` with a trusted network and settlement to check registry records against their XDR. A matching record still requires on-chain authorization checks.

This alpha targets the protocol features in the Python and TypeScript 0.8.3
SDKs. Use Rust 1.91 or later and a path dependency on a local checkout.

```toml
[dependencies]
aquarius-sdk = { path = "../aquarius-sdk/rust" }
```

## Verification

Run the offline suite from the repository’s Rust directory. It uses shared fixtures from `testdata/`.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
cargo test --locked
```
