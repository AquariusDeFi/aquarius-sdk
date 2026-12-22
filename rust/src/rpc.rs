//! Stellar RPC simulation types and parameters.
use crate::transport::TransportError;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum RpcError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("Stellar RPC error {0}")]
    Server(i64),
    #[error("malformed RPC reply: {0}")]
    Malformed(&'static str),
    #[error("transaction requires a separate restore")]
    RestoreRequired(std::sync::Arc<RestorePreamble>),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntryResult {
    pub key: String,
    pub xdr: String,
    pub last_modified_ledger_seq: u32,
    pub live_until_ledger_seq: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntries {
    #[serde(default)]
    pub entries: Vec<LedgerEntryResult>,
    pub latest_ledger: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SimulationResult {
    #[serde(default)]
    pub auth: Vec<String>,
    pub xdr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulation {
    pub error: Option<String>,
    pub transaction_data: Option<String>,
    pub min_resource_fee: Option<u64>,
    pub events: Option<Vec<String>>,
    pub results: Option<Vec<SimulationResult>>,
    pub latest_ledger: u32,
}

/// Soroban resource declaration for a separate restore transaction.
#[derive(Clone, PartialEq, Eq)]
pub struct RestorePreamble {
    pub transaction_data: String,
    pub min_resource_fee: u32,
    pub latest_ledger: u32,
}

impl std::fmt::Debug for RestorePreamble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestorePreamble")
            .field("min_resource_fee", &self.min_resource_fee)
            .field("latest_ledger", &self.latest_ledger)
            .finish_non_exhaustive()
    }
}
// A successful simulation may include a legacy restore preamble even when the
// invocation itself already restores archived entries in its write footprint.
fn has_automatic_restore(data: &str) -> bool {
    use stellar_xdr::{SorobanTransactionData, SorobanTransactionDataExt};

    let Some(tx) = crate::scval::from_base64::<SorobanTransactionData>(data) else {
        return false;
    };
    matches!(tx.ext, SorobanTransactionDataExt::V1(ext) if !ext.archived_soroban_entries.is_empty())
}

impl Simulation {
    pub fn parse(value: Value) -> Result<Self, RpcError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            latest_ledger: u32,
            error: Option<String>,
            transaction_data: Option<String>,
            min_resource_fee: Option<Value>,
            events: Option<Vec<String>>,
            results: Option<Vec<SimulationResult>>,
            restore_preamble: Option<Value>,
        }
        let reply: Response = serde_json::from_value(value)
            .map_err(|_| RpcError::Malformed("simulateTransaction"))?;
        if let Some(data) = reply.restore_preamble {
            let automatic = reply.error.is_none()
                && reply.min_resource_fee.is_some()
                && matches!(reply.results.as_deref(), Some([_]))
                && reply
                    .transaction_data
                    .as_deref()
                    .is_some_and(has_automatic_restore);
            if !automatic {
                let resource = &data["minResourceFee"];
                let min_resource_fee = resource
                    .as_u64()
                    .or_else(|| resource.as_str()?.parse().ok())
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(RpcError::Malformed("restore fee"))?;
                let transaction_data = data["transactionData"]
                    .as_str()
                    .ok_or(RpcError::Malformed("restore transaction data"))?
                    .to_owned();
                return Err(RpcError::RestoreRequired(
                    RestorePreamble {
                        min_resource_fee,
                        transaction_data,
                        latest_ledger: reply.latest_ledger,
                    }
                    .into(),
                ));
            }
        }
        let min_resource_fee = reply
            .min_resource_fee
            .map(|v| {
                v.as_u64()
                    .or_else(|| v.as_str()?.parse().ok())
                    .ok_or(RpcError::Malformed("minResourceFee"))
            })
            .transpose()?;
        Ok(Self {
            error: reply.error,
            transaction_data: reply.transaction_data,
            min_resource_fee,
            events: reply.events,
            results: reply.results,
            latest_ledger: reply.latest_ledger,
        })
    }
}

/// Supply ledger entries and simulate with the authorization mode in [simulate_params].
pub trait PrepareRpc: Send + Sync {
    fn get_ledger_entries(&self, keys: &[String]) -> Result<LedgerEntries, RpcError>;
    fn simulate_transaction(&self, envelope: &str) -> Result<Simulation, RpcError>;
}

pub fn simulate_params(envelope: &str) -> Value {
    json!({"transaction": envelope, "authMode": "enforce", "useUpgradedAuth": true})
}
