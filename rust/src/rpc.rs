//! Stellar RPC adapter. Simulation for writes always enforces the client's authorization.
use crate::{
    address::{hex, parse_hash},
    transport::{Transport, TransportError},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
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
    pub min_resource_fee: u64,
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

pub(crate) struct Rpc<'a> {
    pub network: crate::Network,
    pub transport: &'a dyn Transport,
    pub url: &'a str,
    pub next_id: &'a AtomicU64,
}

// A nested failure must identify the exact signed inner transaction before the SDK
// can ask either wallet to sign again with a fresh sequence.
fn inner_hash(envelope: &str, network: crate::Network) -> Option<[u8; 32]> {
    use stellar_xdr::{FeeBumpTransactionInnerTx, TransactionEnvelope};
    let TransactionEnvelope::TxFeeBump(outer) = crate::scval::from_base64(envelope)? else {
        return None;
    };
    let FeeBumpTransactionInnerTx::Tx(inner) = outer.tx.inner_tx;
    let id = crate::network::network_id(network.passphrase());
    Some(crate::tx::transaction_hash(&inner.tx, &id))
}

impl Rpc<'_> {
    pub(crate) fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_with_timeout(method, params, None)
    }

    pub(crate) fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut response = match timeout {
            Some(limit) => self
                .transport
                .request_with_timeout(self.url, Some(&payload), limit),
            None => self.transport.request(self.url, Some(&payload)),
        }?;
        if response["jsonrpc"] != "2.0" || response["id"].as_u64() != Some(id) {
            return Err(RpcError::Malformed("JSON-RPC response ID or version"));
        }
        if let Some(error) = response.get("error") {
            return Err(RpcError::Server(
                error["code"]
                    .as_i64()
                    .ok_or(RpcError::Malformed("RPC error code"))?,
            ));
        }
        response
            .get_mut("result")
            .map(Value::take)
            .ok_or(RpcError::Malformed("missing result"))
    }

    pub fn simulate_read(&self, envelope: &str) -> Result<Simulation, RpcError> {
        Simulation::parse(self.call("simulateTransaction", json!({"transaction":envelope}))?)
    }

    pub fn send(&self, envelope: &str, expected: [u8; 32]) -> Result<Submission, RpcError> {
        let reply = self.call("sendTransaction", json!({"transaction":envelope}))?;
        if reply["hash"].as_str().and_then(parse_hash) != Some(expected) {
            return Err(RpcError::Malformed("sendTransaction hash"));
        }
        let status = match reply["status"].as_str() {
            Some("PENDING") => SendStatus::Pending,
            Some("DUPLICATE") => SendStatus::Duplicate,
            Some("ERROR") => SendStatus::Rejected,
            Some("TRY_AGAIN_LATER") => SendStatus::TryAgainLater,
            _ => return Err(RpcError::Malformed("sendTransaction status")),
        };
        let bad_sequence = status == SendStatus::Rejected
            && reply["errorResultXdr"]
                .as_str()
                .and_then(crate::scval::from_base64::<stellar_xdr::TransactionResult>)
                .is_some_and(|result| {
                    use stellar_xdr::{
                        InnerTransactionResultResult as Inner, TransactionResultResult as Outer,
                    };
                    match result.result {
                        Outer::TxBadSeq => true,
                        Outer::TxFeeBumpInnerFailed(pair) => {
                            matches!(pair.result.result, Inner::TxBadSeq)
                                && inner_hash(envelope, self.network)
                                    == Some(pair.transaction_hash.0)
                        }
                        _ => false,
                    }
                });
        Ok(Submission {
            hash: expected,
            status,
            bad_sequence,
        })
    }

    pub fn lookup(&self, hash: &[u8; 32]) -> Result<Value, RpcError> {
        let reply = self.call("getTransaction", json!({"hash":hex(hash)}))?;
        if let Some(value) = reply.get("txHash")
            && value.as_str().and_then(parse_hash).as_ref() != Some(hash)
        {
            return Err(RpcError::Malformed("getTransaction hash"));
        }
        Ok(reply)
    }
    pub fn status(&self, hash: &[u8; 32]) -> Result<TransactionStatus, RpcError> {
        let reply = self.lookup(hash)?;
        match reply["status"].as_str() {
            Some("SUCCESS") => Ok(TransactionStatus::Success),
            Some("FAILED") => Ok(TransactionStatus::Failed),
            Some("NOT_FOUND") => Ok(TransactionStatus::NotFound),
            _ => Err(RpcError::Malformed("getTransaction status")),
        }
    }
}

impl PrepareRpc for Rpc<'_> {
    fn get_ledger_entries(&self, keys: &[String]) -> Result<LedgerEntries, RpcError> {
        let result = self.call("getLedgerEntries", json!({"keys":keys}))?;
        serde_json::from_value(result).map_err(|_| RpcError::Malformed("getLedgerEntries"))
    }

    fn simulate_transaction(&self, envelope: &str) -> Result<Simulation, RpcError> {
        Simulation::parse(self.call("simulateTransaction", simulate_params(envelope))?)
    }
}

/// Immediate admission status. Check the transaction hash separately for finality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submission {
    pub hash: [u8; 32],
    pub status: SendStatus,
    pub bad_sequence: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStatus {
    Pending,
    Duplicate,
    Rejected,
    TryAgainLater,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionStatus {
    Success,
    Failed,
    NotFound,
}
