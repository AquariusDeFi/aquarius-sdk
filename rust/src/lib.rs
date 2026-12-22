#![doc = include_str!("../README.md")]

pub mod address;
mod client;
pub mod network;
pub mod order;
pub mod rpc;
pub mod scval;
pub mod transport;
pub mod tx;

pub use address::{Asset, Contract, XLM};
pub use client::Error;
pub use network::{Endpoints, Network};
pub use order::{
    FillReceipt as LimitOrderFillReceipt, LimitOrder, LimitOrderRecord, OrderStatus, PlacementMode,
    parse_record as parse_limit_order_record, validate_authorization_tree, validate_fill_receipt,
};
pub use stellar_xdr as xdr;
pub use tx::TxOptions;
