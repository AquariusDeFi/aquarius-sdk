#![doc = include_str!("../README.md")]

pub mod address;
mod allowance;
pub mod batch;
mod client;
pub mod encode;
mod fee_bump;
pub mod network;
pub mod order;
pub mod path;
pub mod prepare;
pub mod quote;
pub mod resources;
pub mod route;
pub mod rpc;
pub mod scval;
pub mod swap;
pub mod transport;
pub mod tx;

pub use address::{Asset, Contract, XLM};
pub use client::api::ApiClient;
pub use client::execution::{Confirmed, Signer, transaction_return_value};
pub use client::trading::{FillResult, Receipt, SwapRequest};
pub use client::{
    AquariusClient, Error, LimitOrderPage, PoolMetadata, Quote, fees, ice, liquidity, orders,
};
pub use fee_bump::{FeeBump, build_fee_bump, fee_bump_hash};
pub use fees::{FeeCollector, ProviderFeeConfig, ProviderQuote};
pub use ice::{DELEGATION_FRACTION_DENOMINATOR, IceContracts, IceProxy};
pub use liquidity::{
    CreatePoolParams, DepositAmounts, MAX_TICK, MIN_TICK, Pool, PoolType, Position, price_at_tick,
    range_status, snap_tick, tick_from_price, tick_spacing_for_fee,
};
pub use network::{Endpoints, Network};
pub use order::{
    FillReceipt as LimitOrderFillReceipt, LimitOrder, LimitOrderRecord, OrderStatus, PlacementMode,
    parse_record as parse_limit_order_record, validate_authorization_tree, validate_fill_receipt,
};
pub use orders::{LimitOrderSigner, OrderIntent, PrepareLimitOrderParams, PreparedLimitOrder};
pub use path::{
    Amount, PathError, get_swap_minimum, get_swap_split_result,
    parse_split as normalize_swap_split_plan, sell_amount_to_raw,
};
pub use prepare::{Headroom, Prepared, PreparedFill, PreparedSwap};
pub use quote::{Hop, Plan, PlanPart};
pub use resources::{
    PreparedSwapWithBudget, SwapResourceLimits, assert_swap_authorization, assert_swap_resources,
    prepare_swap_with_resource_retry,
};
pub use route::{FillRoute, RouteFormat, fill_parameters, route_scval_from_swap_chain};
pub use stellar_xdr as xdr;
pub use swap::{ReceiveTrustline, SwapKind, build_swap_split_operation};
pub use tx::TxOptions;
