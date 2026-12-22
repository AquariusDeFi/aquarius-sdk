# Aquarius SDK for Rust

A blocking Rust client for Aquarius on Stellar. It requests routes from the Aquarius API and prepares unsigned transactions through Stellar RPC.

This alpha targets the protocol features in the Python and TypeScript 0.8.3
SDKs. Use Rust 1.91 or later and a path dependency on a local checkout.

```toml
[dependencies]
aquarius-sdk = { path = "../aquarius-sdk/rust" }
```

## Quotes and swaps

Amounts are integers in token base units. Slippage ranges from 0 to 9,999
basis points. A value of 100 means 1%. Inspect the route and amounts before
signing. A quote is an estimate and can become stale.

```no_run
use aquarius_sdk::{AquariusClient, Asset, Network};

let net = Network::Testnet;
let client = AquariusClient::new(net);
let aqua = Asset::classic("AQUA", net.reward_issuer());
let quote = client.quote_smart(net.native(), aqua.contract_id(net)?, 10_000_000, 100)?;
println!("Estimated {} AQUA base units, minimum {}", quote.plan().amount_out, quote.guard());
# Ok::<(), aquarius_sdk::Error>(())
```

| Call | Source | Guard |
| --- | --- | --- |
| `quote(..., Amount::ExactIn(n), bps)` | `/find-path/` | Minimum output, rounded down |
| `quote(..., Amount::ExactOut(n), bps)` | `/find-path-strict-receive/` | Maximum input, rounded up |
| `quote_split(..., n, bps)` | `/find-path-split/` | Minimum total output |
| `quote_smart(..., n, bps)` | Split first, then a chain only after HTTP 404 or 405 | Minimum total output |

Use `quote_from_path` or `quote_split_from_path` to reuse a response without calling the API again.

Use `prepare_swap` or `prepare_swap_with_trustline` to prepare an unsigned transaction. Review the simulation result and maximum fee before signing.

## Verification

Run the offline suite from the repository’s Rust directory. It uses shared fixtures from `testdata/`.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
cargo test --locked
```

These optional checks use public testnet services for reads and an unsigned
swap simulation. They do not fund accounts, sign or submit transactions.

```sh
cargo run --locked --example quote
cargo test --locked --test testnet_reads -- --ignored --test-threads=1
```
