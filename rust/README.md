# Aquarius SDK for Rust

A blocking Rust client for Aquarius on Stellar. It gets routes from the Aquarius
API, estimates a swap in a selected pool through Stellar RPC and accepts
caller-supplied routes for limit-order fills. Pool pricing and route search run
outside the crate.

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
| `quote_pool(&hop, n, bps)` | Router `estimate_swap` via RPC | Minimum output |

To reuse a response without calling the API again, use `quote_from_path`,
`quote_split_from_path` or `quote_with_fee_from_path`.
`execute_quote` executes the reviewed quote. For a fresh quote and execution in
one call, use `swap`. Exact input without a provider fee uses smart routing.
Set `SwapRequest::retries` to allow a fresh quote after a slippage failure.
The default is zero.

```no_run
use aquarius_sdk::{Amount, AquariusClient, Asset, Error, Receipt, Signer, SwapRequest, XLM};
use std::time::Duration;

fn swap(client: &AquariusClient, wallet: &dyn Signer) -> Result<Receipt, Error> {
    let aqua = Asset::classic("AQUA", client.network().reward_issuer());
    let request = SwapRequest::new(XLM, aqua, Amount::ExactIn(10_000_000));
    client.swap(&request, wallet, Duration::from_secs(60))
}
```

An output specified as `Asset::Classic` lets the source authorize a receive
trustline in the swap. A bare contract ID requires an existing line for a
classic asset. Another recipient must arrange its own trustline. For manual
preparation use `prepare_swap_with_trustline` or `prepare_swap`.

`prepare_adaptive_swap` requires a staged split API supporting
`resource_budget_bps` and an RPC that reports simulation events. It uses
7,000 bps first and can request a 5,000 bps route once after a resource
failure. The user’s minimum stays fixed, including after provider fees.

Only `prepare_adaptive_swap` automatically checks the prepared swap against
network resource limits before signing. `execute_quote`, `execute_provider_quote`
and `fill` simulate their operations without that extra check. For a manually
prepared swap, call `client.load_swap_resource_limits()?.check_prepared(&prepared)?`
before passing it to `execute`.

## Protocol features

Rust separates preparation from execution. Use `client.execute(&prepared,
wallet, timeout)` for a prepared write. The returned `Confirmed` contains
the hash, ledger and contract return value. Use the corresponding result
decoder for the final amount. A preview comes from simulation.

| Feature | Rust entry points |
| --- | --- |
| Router and API | `client.api()`, `read_contract`, `read_batch`, `prepare_contract_call`, `prepare_operation` |
| Provider fees and separate recipients | `ProviderFeeConfig`, `quote_with_fee`, `quote_split_with_fee`, `execute_provider_quote` |
| Collectors | `prepare_deploy_fee_collector`, `fee_collector`, `prepare_claim`, `prepare_claim_and_swap` |
| Pools and positions | `liquidity_pools_for_pair`, `pool_by_address`, `positions`, `pool_creation_fee`, `prepare_create_pool` |
| Deposits and withdrawals | `Pool::prepare_deposit`, `prepare_withdraw`, `prepare_withdraw_one_coin`, `prepare_withdraw_imbalanced`, `prepare_withdraw_and_claim` |
| Concentrated liquidity | `position_ranges`, `position_value`, `estimate_position_deposit`, `prepare_withdraw_position`, `prepare_claim_position_fees` |
| Rewards and incentives | `rewards_info`, `prepare_claim_rewards`, `gauges`, `incentives`, `prepare_claim_incentives`, `prepare_schedule_incentive` |
| ICE | `client.ice()` for balances, locks, unlocking, withdrawals and delegation |
| Limit orders | `limit_orders`, `prepare_onchain_placement`, `prepare_cancel`, `prepare_fill`, `fill`, `orders::get_limit_order_fill_operation` |
| Network and accounts | `latest_ledger`, `wait_for_next_ledger`, `account_info`, `ensure_trustline`, `fund_with_friendbot` (testnet only) |

Use token IDs for unordered deposit amounts. A missing token contributes
zero. Positional amounts must follow `pool.tokens()`.

```no_run
use aquarius_sdk::{AquariusClient, Confirmed, Contract, DepositAmounts, Error, Signer};
use std::time::Duration;

fn deposit(
    client: &AquariusClient, wallet: &dyn Signer,
    pool_id: Contract, amounts: &[(Contract, u128)],
) -> Result<Confirmed, Error> {
    let timeout = Duration::from_secs(60);
    let pool = client.pool_by_address(pool_id, None)?;
    let options = client.options_for_signer(wallet, timeout)?;
    let prepared = pool.prepare_deposit(DepositAmounts::ByToken(amounts), 100, &options)?;
    client.execute(&prepared, wallet, timeout)
}
```

For concentrated pools, use the range-specific methods on the pool contract.
Call `prepare` on a deposit estimate to set the guard. Position liquidity is
read through the pool's `get_user_shares`. The client rejects a generic router
deposit into a concentrated pool.

## Limit orders

Configure the settlement address independently of the registry. Select
`RouteFormat::Legacy` for a settlement taking a vector of hops or
`RouteFormat::Typed` for one supporting `Chained` and `Split`.

The wallet flow supports detached authorization and on-chain placement.
Implement `LimitOrderSigner` for the wallet. Its default methods select
transaction signing only. Configure the trusted allowance guard for guarded
on-chain placement. Review the resolved terms, reward, ledger window,
placement mode and trustline requirement before calling `place`.

```no_run
use aquarius_sdk::{AquariusClient, Contract, Error, LimitOrderSigner,
    PrepareLimitOrderParams, PreparedLimitOrder};

fn review<'a>(
    client: &'a AquariusClient, guard: Contract,
    wallet: &dyn LimitOrderSigner, params: PrepareLimitOrderParams,
) -> Result<PreparedLimitOrder<'a>, Error> {
    let orders = client.limit_orders()?.with_guard(guard);
    let reviewed = orders.prepare_for_wallet(wallet, params)?;
    println!("{:?}", reviewed.summary());
    Ok(reviewed)
}
```

Use `get`, `open`, `list` and `history` on the manager for registry reads.
For explicit ledger windows and allowance caps see `OrderIntent`,
`create_onchain_limit_order` and `orders::AllowanceLimits`. Cancellation
is available through `cancel_limit_order` and `cancel_onchain_limit_order`.

### Fill an existing order

```no_run
use aquarius_sdk::{AquariusClient, Contract, Error, Network, Plan, PreparedFill, RouteFormat, TxOptions};

fn prepare(
    network: Network, settlement: Contract, order_id: &str,
    plan: &Plan, options: &TxOptions,
) -> Result<PreparedFill, Error> {
    let client = AquariusClient::new(network)
        .with_settlement(settlement, RouteFormat::Typed);
    let order = client.get_limit_order(order_id)?;
    client.prepare_fill(&order, plan, options)
}
```

Pass a quote's `plan()`, a caller-built `&Plan` or a base64 `swap_chain_xdr`
as `&str`. Use `FillRoute::Split(plan)` to retain split encoding for a
single-part plan. Legacy settlements cannot accept a split. Preparation
checks the order context and route without a path API call. Plans include
estimated proceeds, which the client checks against the order. Raw chains
carry no price. The settlement checks proceeds during simulation and execution.
The transaction source receives the reward. Compare `maximum_fee()` with the
reward before signing. The SDK applies no reward-based fee cap.

## Signing and confirmation

- Use `Network::Mainnet` or `Network::Testnet`. For custom endpoints or an
  existing HTTP client, use `AquariusClient::with_transport`. Keep all services
  on the same network.
- `transaction_options(account, expires_at)` loads the next sequence for a G
  address and takes an absolute Unix expiry in seconds. Coordinate sequences
  in the application for concurrent submissions.
- Review `preview()`, `transaction()`, `simulation_ledger()` and `maximum_fee()`.
  Preparation fixes the authorization tree before simulation. Adjust resource
  margins with `with_headroom`. Ordinary preparation reports a required restore.
  `prepare_with_restore` allows a separate signed restore and one new preparation.
  High-level swap execution can request that additional signature.
- `Signer` returns the public account and signs transaction XDR externally.
  `execute` checks the account, network and signed body. Congestion retries
  reuse the signed envelope. An explicit bad-sequence rejection can trigger
  a new signature. For ordinary manual signing use `unsigned_xdr()`, then
  `submit` once. Fee bumps require an additional signing step.
- Track finality with `confirm` or `transaction_status`. If submission is
  uncertain, check the hash from `Error::transaction_hash()` before retrying.

## Fee bumps

Fee bumps are disabled by default on testnet and mainnet. Enable them on a
dedicated client to wrap each submitted transaction, including small ones.
The source signs both envelopes by default. This example caps the total bid
at 1 XLM per envelope.

```rust
use aquarius_sdk::{AquariusClient, FeeBump, Network};

let client = AquariusClient::new(Network::Testnet)
    .with_fee_bump(FeeBump::new(10_000_000)?);
# Ok::<(), aquarius_sdk::Error>(())
```

For sponsorship, use `FeeBump::new(10_000_000)?.with_fee_source(sponsor)`
with an owned `Signer + Send + Sync + 'static`. The source signs the inner
transaction. The sponsor signs the outer envelope and pays the fee. Its
wallet must support Stellar fee-bump XDR. Review the inner transaction,
including its operations and authorization, before sponsoring it.

- `max_fee` accepts 1 through 2^50 stroops. The bid includes the Soroban
  resource fee and `TxOptions::base_fee` for each operation plus one for
  the wrapper. Set a base fee of at least 100 stroops. The SDK limits
  headroom to the available budget and fails before signing if the required
  fee exceeds the cap. A separate restore has its own cap. Multiple
  transactions can therefore spend more than one cap in total.
- Review `prepared.maximum_fee()` and `prepared.fee_source()`. The former
  returns a `u64` total bid. The prepared Soroban inner transaction has a
  zero fee field and retains its signed resource budget.
- `execute` checks both wallet responses and tracks the outer hash. For
  guarded order placement use `place` or `place_onchain`. The receipt-only
  callback `place_onchain_with` cannot verify the outer hash.
- For manual signing, sign `prepared.unsigned_xdr()` on the selected network,
  pass that signed XDR to `prepared.fee_bump_xdr(&signed_inner)?`, then sign
  the returned outer envelope. Pass the signed outer XDR to `client.submit`.
  Track the returned hash. `prepared.hash()` identifies the inner transaction.
- To wrap an already signed Stellar v1 envelope offline, use
  `build_fee_bump(&signed_inner, fee_source, base_fee, max_fee)?`. The
  fee source is a 32-byte account key. The helper preserves the signed inner
  envelope and returns an unsigned `TransactionEnvelope::TxFeeBump`.
  Use `fee_bump_hash` with the network ID for its outer signing hash. Stellar
  checks signature validity and account thresholds.

## Verification

Run the offline suite from the repository's Rust directory. It uses the
shared API and XDR fixtures in `testdata/` and synthetic wallet and RPC replies.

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
