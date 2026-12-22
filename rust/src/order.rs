//! Limit-order registry records, maker authorizations and settlement receipts.
//!
//! The registry returns a canonical OrderV1 XDR and a JSON projection. [parse_record]
//! checks both against the caller's trusted network and settlement. Simulation with
//! enforced authorization remains necessary to verify the maker's signatures,
//! current account policy and on-chain order state.

use serde_json::Value;
use sha2::{Digest, Sha256};
use stellar_xdr::{
    InvokeContractArgs, ReadXdr, ScAddress, ScVal, SorobanAuthorizationEntry,
    SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials, WriteXdr,
};
use thiserror::Error;

use crate::{
    Contract,
    address::{hex, parse_hash},
    network::{address_strkey, native_token, network_id},
    scval,
};

pub const I128_MAX: u128 = i128::MAX as u128;

/// A registry validation failure. Error messages omit payloads and authorization proofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RecordError {
    #[error("limit-order registry returned a non-public status")]
    InvalidStatus,
    #[error("limit order targets another settlement contract")]
    WrongSettlement,
    #[error("limit order targets another network")]
    WrongNetwork,
    #[error("limit order is not a canonical OrderV1")]
    InvalidOrder,
    #[error("limit-order registry JSON does not match canonical order XDR")]
    ProjectionMismatch,
    #[error("limit-order ID does not match canonical order XDR")]
    IdMismatch,
    #[error("invalid or missing limit-order authorization")]
    InvalidAuthorization,
    #[error("invalid limit-order placement reference")]
    InvalidPlacement,
    #[error("invalid limit-order registry field {0}")]
    InvalidField(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlacementMode {
    Detached,
    ContractOnChain,
}

impl PlacementMode {
    /// The placement mode used in the registry's JSON response.
    pub fn as_str(self) -> &'static str {
        match self {
            PlacementMode::Detached => "DETACHED",
            PlacementMode::ContractOnChain => "CONTRACT_ONCHAIN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrderStatus {
    Open,
    Filled,
    Cancelled,
    Expired,
}

impl OrderStatus {
    /// Decode a registry status field. Missing or unknown values are rejected.
    pub fn parse(value: Option<&Value>) -> Option<Self> {
        match value?.as_str()? {
            "OPEN" => Some(OrderStatus::Open),
            "FILLED" => Some(OrderStatus::Filled),
            "CANCELLED" => Some(OrderStatus::Cancelled),
            "EXPIRED" => Some(OrderStatus::Expired),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OrderStatus::Open => "OPEN",
            OrderStatus::Filled => "FILLED",
            OrderStatus::Cancelled => "CANCELLED",
            OrderStatus::Expired => "EXPIRED",
        }
    }
}

/// A canonical `OrderV1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitOrder {
    pub version: u32,
    pub placement_mode: PlacementMode,
    pub salt: [u8; 32],
    pub maker: ScAddress,
    pub sell_token: ScAddress,
    pub sell_amount: u128,
    pub buy_token: ScAddress,
    pub min_buy_amount: u128,
    pub valid_after_ledger: u32,
    pub expires_at_ledger: u32,
    pub executor_reward_xlm: u128,
    /// The order value, which `fill` and the maker's authorization carry.
    pub value: ScVal,
}

/// Gross output needed to satisfy the maker's limit. A purchase of XLM must
/// also cover the reward. Returns `None` if the addition would overflow.
pub fn required_router_min(
    buy_token: &Contract,
    min_buy_amount: u128,
    executor_reward_xlm: u128,
    xlm_token: &Contract,
) -> Option<u128> {
    if buy_token == xlm_token {
        min_buy_amount.checked_add(executor_reward_xlm)
    } else {
        Some(min_buy_amount)
    }
}

impl LimitOrder {
    pub fn maker_strkey(&self) -> String {
        address_strkey(&self.maker)
    }

    pub fn sell_contract(&self) -> Option<Contract> {
        Contract::from_sc_address(&self.sell_token)
    }

    pub fn buy_contract(&self) -> Option<Contract> {
        Contract::from_sc_address(&self.buy_token)
    }

    /// The maker's minimum plus the executor reward when buying XLM.
    /// Returns `None` if the token is invalid or the sum overflows.
    pub fn required_router_min(&self, xlm_token: &Contract) -> Option<u128> {
        required_router_min(
            &self.buy_contract()?,
            self.min_buy_amount,
            self.executor_reward_xlm,
            xlm_token,
        )
    }

    /// Whether `ledger` is within the order's validity window, as the settlement checks it.
    pub fn valid_in(&self, ledger: u32) -> bool {
        self.valid_after_ledger <= ledger && ledger <= self.expires_at_ledger
    }
}

/// A validated registry record with an immutable order, proof and settlement context.
/// Obtain a record through [parse_record].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitOrderRecord {
    order_id: String,
    id: [u8; 32],
    status: OrderStatus,
    order: LimitOrder,
    authorization: Option<SorobanAuthorizationEntry>,
    network_id: [u8; 32],
    settlement: Contract,
    xlm_token: Contract,
    placement_ledger: Option<u32>,
    placement_transaction_hash: Option<String>,
    created_at: Option<String>,
    terminal_ledger: Option<u32>,
    terminal_transaction_hash: Option<String>,
}

impl LimitOrderRecord {
    /// Lowercase hex SHA-256 of the canonical order XDR.
    pub fn order_id(&self) -> &str {
        &self.order_id
    }

    /// The order ID as the 32 bytes used by the settlement contract.
    pub fn id(&self) -> &[u8; 32] {
        &self.id
    }

    pub fn status(&self) -> OrderStatus {
        self.status
    }

    pub fn order(&self) -> &LimitOrder {
        &self.order
    }

    /// The maker's detached authorization, required for open detached orders.
    pub fn authorization(&self) -> Option<&SorobanAuthorizationEntry> {
        self.authorization.as_ref()
    }

    pub fn network_id(&self) -> &[u8; 32] {
        &self.network_id
    }

    pub fn settlement(&self) -> Contract {
        self.settlement
    }

    pub fn xlm_token(&self) -> Contract {
        self.xlm_token
    }

    pub fn placement_ledger(&self) -> Option<u32> {
        self.placement_ledger
    }

    pub fn placement_transaction_hash(&self) -> Option<&str> {
        self.placement_transaction_hash.as_deref()
    }

    pub fn created_at(&self) -> Option<&str> {
        self.created_at.as_deref()
    }

    pub fn terminal_ledger(&self) -> Option<u32> {
        self.terminal_ledger
    }

    pub fn terminal_transaction_hash(&self) -> Option<&str> {
        self.terminal_transaction_hash.as_deref()
    }

    /// Check that the fill targets the same network and contracts as the parsed order.
    pub fn matches_context(
        &self,
        network_id: &[u8; 32],
        settlement: Contract,
        xlm_token: Contract,
    ) -> bool {
        &self.network_id == network_id
            && self.settlement == settlement
            && self.xlm_token == xlm_token
    }

    /// Compare the inputs to a fill, ignoring registry timestamps and transaction history.
    pub fn same_order(&self, other: &Self) -> bool {
        self.matches_context(&other.network_id, other.settlement, other.xlm_token)
            && self.id == other.id
            && self.status == other.status
            && self.authorization == other.authorization
    }

    /// Check the settlement receipt against this order and the expected reward recipient.
    pub fn validate_fill_receipt(
        &self,
        reward_to: &str,
        value: &ScVal,
    ) -> Result<FillReceipt, ReceiptError> {
        validate_fill_receipt(
            &self.id,
            self.order.min_buy_amount,
            self.order.executor_reward_xlm,
            reward_to,
            value,
        )
    }
}

/// Trusted application configuration, independent of registry responses.
#[derive(Debug, Clone)]
pub struct RecordContext {
    pub network_passphrase: String,
    pub settlement: Contract,
    pub xlm_token: Contract,
}

impl RecordContext {
    /// Derive the native XLM token contract from the network passphrase.
    pub fn new(network_passphrase: impl Into<String>, settlement: Contract) -> Self {
        let network_passphrase = network_passphrase.into();
        let xlm_token = native_token(&network_passphrase);
        Self {
            network_passphrase,
            settlement,
            xlm_token,
        }
    }
}

/// Require a byte-for-byte round trip, including XDR padding and base64 spelling.
pub(crate) fn canonical_xdr<T: ReadXdr + WriteXdr>(encoded: &str) -> Option<T> {
    let value = scval::from_base64(encoded)?;
    (scval::to_base64(&value) == encoded).then_some(value)
}

fn optional_text<'a>(
    payload: &'a Value,
    key: &'static str,
) -> Result<Option<&'a str>, RecordError> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok((!text.is_empty()).then_some(text)),
        _ => Err(RecordError::InvalidField(key)),
    }
}

fn optional_hash(payload: &Value, key: &'static str) -> Result<Option<String>, RecordError> {
    let Some(text) = optional_text(payload, key)? else {
        return Ok(None);
    };
    parse_hash(text).ok_or(RecordError::InvalidField(key))?;
    Ok(Some(text.to_owned()))
}

fn optional_ledger(payload: &Value, key: &'static str) -> Result<Option<u32>, RecordError> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0)
            .map(Some)
            .ok_or(RecordError::InvalidField(key)),
    }
}

/// Validate one public registry response. Amounts must be canonical unsigned
/// decimal strings. Ledger fields and the protocol version must be JSON integers.
pub fn parse_record(
    payload: &Value,
    context: &RecordContext,
) -> Result<LimitOrderRecord, RecordError> {
    let status = OrderStatus::parse(payload.get("status")).ok_or(RecordError::InvalidStatus)?;
    let network_id = network_id(&context.network_passphrase);
    if payload["network_id"] != hex(&network_id) {
        return Err(RecordError::WrongNetwork);
    }
    if payload["settlement_address"] != context.settlement.strkey() {
        return Err(RecordError::WrongSettlement);
    }
    let value = payload["order_xdr"]
        .as_str()
        .and_then(canonical_xdr)
        .ok_or(RecordError::InvalidOrder)?;
    let order = order_from_value(value).ok_or(RecordError::InvalidOrder)?;
    if !projection_matches(payload, &order) {
        return Err(RecordError::ProjectionMismatch);
    }
    let id: [u8; 32] = Sha256::digest(scval::to_xdr(&order.value)).into();
    let order_id = hex(&id);
    if payload["order_id"] != order_id {
        return Err(RecordError::IdMismatch);
    }

    let proof = optional_text(payload, "authorization_xdr")?;
    let placement_ledger = optional_ledger(payload, "placement_ledger")?;
    let placement_transaction_hash = optional_hash(payload, "placement_transaction_hash")?;
    let authorization = match order.placement_mode {
        PlacementMode::Detached => match proof {
            Some(encoded) => {
                let entry = canonical_xdr(encoded).ok_or(RecordError::InvalidAuthorization)?;
                validate_authorization_tree(
                    &entry,
                    &order,
                    &context.settlement,
                    &context.xlm_token,
                )?;
                Some(entry)
            }
            None if status == OrderStatus::Open => {
                return Err(RecordError::InvalidAuthorization);
            }
            None => None,
        },
        PlacementMode::ContractOnChain => {
            if proof.is_some() {
                return Err(RecordError::InvalidAuthorization);
            }
            if placement_ledger.is_none() || placement_transaction_hash.is_none() {
                return Err(RecordError::InvalidPlacement);
            }
            None
        }
    };
    Ok(LimitOrderRecord {
        order_id,
        id,
        status,
        order,
        authorization,
        network_id,
        settlement: context.settlement,
        xlm_token: context.xlm_token,
        placement_ledger,
        placement_transaction_hash,
        created_at: optional_text(payload, "created_at")?.map(str::to_owned),
        terminal_ledger: optional_ledger(payload, "terminal_ledger")?,
        terminal_transaction_hash: optional_hash(payload, "terminal_transaction_hash")?,
    })
}

/// Soroban structs have exactly one symbol per field, in name order.
fn fields<'a, const N: usize>(value: &'a ScVal, names: [&str; N]) -> Option<[&'a ScVal; N]> {
    let ScVal::Map(Some(entries)) = value else {
        return None;
    };
    if entries.len() != N || !entries.iter().zip(names).all(|(entry, name)| {
        matches!(&entry.key, ScVal::Symbol(symbol) if symbol.0.as_slice() == name.as_bytes())
    }) {
        return None;
    }
    Some(std::array::from_fn(|i| &entries[i].val))
}

fn amount(value: &ScVal) -> Option<u128> {
    let ScVal::U128(parts) = value else {
        return None;
    };
    Some((u128::from(parts.hi) << 64) | u128::from(parts.lo))
}

pub(crate) fn order_from_value(value: ScVal) -> Option<LimitOrder> {
    let [
        ScVal::Address(buy_token @ ScAddress::Contract(_)),
        reward,
        ScVal::U32(expires_at_ledger),
        ScVal::Address(maker @ (ScAddress::Account(_) | ScAddress::Contract(_))),
        minimum,
        ScVal::Vec(Some(mode)),
        ScVal::Bytes(salt),
        sell,
        ScVal::Address(sell_token @ ScAddress::Contract(_)),
        ScVal::U32(valid_after_ledger),
        ScVal::U32(1),
    ] = fields(
        &value,
        [
            "buy_token",
            "executor_reward_xlm",
            "expires_at_ledger",
            "maker",
            "min_buy_amount",
            "placement_mode",
            "salt",
            "sell_amount",
            "sell_token",
            "valid_after_ledger",
            "version",
        ],
    )?
    else {
        return None;
    };
    if sell_token == buy_token || valid_after_ledger > expires_at_ledger {
        return None;
    }
    let [ScVal::Symbol(variant)] = mode.0.as_slice() else {
        return None;
    };
    let placement_mode = match variant.0.as_slice() {
        b"Detached" if matches!(maker, ScAddress::Account(_)) => PlacementMode::Detached,
        b"ContractOnChain" => PlacementMode::ContractOnChain,
        _ => return None,
    };
    let sell_amount = amount(sell)?;
    let min_buy_amount = amount(minimum)?;
    let executor_reward_xlm = amount(reward)?;
    if [sell_amount, min_buy_amount, executor_reward_xlm]
        .iter()
        .any(|raw| !(1..=I128_MAX).contains(raw))
    {
        return None;
    }
    Some(LimitOrder {
        version: 1,
        placement_mode,
        salt: salt.as_slice().try_into().ok()?,
        maker: maker.clone(),
        sell_token: sell_token.clone(),
        sell_amount,
        buy_token: buy_token.clone(),
        min_buy_amount,
        valid_after_ledger: *valid_after_ledger,
        expires_at_ledger: *expires_at_ledger,
        executor_reward_xlm,
        value,
    })
}

pub(crate) fn projection_matches(payload: &Value, order: &LimitOrder) -> bool {
    payload["version"].as_u64() == Some(u64::from(order.version))
        && payload["placement_mode"] == order.placement_mode.as_str()
        && payload["salt"] == hex(&order.salt)
        && payload["maker"] == order.maker_strkey()
        && payload["sell_token"] == address_strkey(&order.sell_token)
        && payload["buy_token"] == address_strkey(&order.buy_token)
        && payload["sell_amount"] == order.sell_amount.to_string()
        && payload["min_buy_amount"] == order.min_buy_amount.to_string()
        && payload["executor_reward_xlm"] == order.executor_reward_xlm.to_string()
        && payload["valid_after_ledger"].as_u64() == Some(u64::from(order.valid_after_ledger))
        && payload["expires_at_ledger"].as_u64() == Some(u64::from(order.expires_at_ledger))
}

pub(crate) fn invocation(
    contract: &ScAddress,
    function: &str,
    args: Vec<ScVal>,
    sub_invocations: Vec<SorobanAuthorizedInvocation>,
) -> SorobanAuthorizedInvocation {
    SorobanAuthorizedInvocation {
        function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
            contract_address: contract.clone(),
            function_name: function.try_into().expect("a function name is a symbol"),
            args: args.try_into().expect("arguments fit"),
        }),
        sub_invocations: sub_invocations.try_into().expect("sub-invocations fit"),
    }
}

/// Build the maker's authorization tree for a detached fill. The settlement's
/// `fill(order)` calls `trust(maker)` when opening a trustline, then transfers
/// the sell amount and XLM reward from the maker to the settlement.
pub fn authorization_invocation(
    order: &LimitOrder,
    settlement: &Contract,
    xlm_token: &Contract,
    include_trust: bool,
) -> SorobanAuthorizedInvocation {
    let maker = scval::address(&order.maker);
    let settlement_address = settlement.to_sc_address();
    let settlement_value = ScVal::Address(settlement_address.clone());
    let mut subs = Vec::with_capacity(3);
    if include_trust {
        subs.push(invocation(
            &order.buy_token,
            "trust",
            vec![maker.clone()],
            vec![],
        ));
    }
    subs.push(invocation(
        &order.sell_token,
        "transfer",
        vec![
            maker.clone(),
            settlement_value.clone(),
            scval::i128_val(order.sell_amount as i128),
        ],
        vec![],
    ));
    subs.push(invocation(
        &xlm_token.to_sc_address(),
        "transfer",
        vec![
            maker,
            settlement_value,
            scval::i128_val(order.executor_reward_xlm as i128),
        ],
        vec![],
    ));
    invocation(&settlement_address, "fill", vec![order.value.clone()], subs)
}

/// Check the detached maker, expiry, signature presence and exact authorization tree.
/// Signature verification and signer thresholds are enforced by Stellar during simulation.
pub fn validate_authorization_tree(
    entry: &SorobanAuthorizationEntry,
    order: &LimitOrder,
    settlement: &Contract,
    xlm_token: &Contract,
) -> Result<(), RecordError> {
    let SorobanCredentials::AddressV2(credentials) = &entry.credentials else {
        return Err(RecordError::InvalidAuthorization);
    };
    if order.placement_mode != PlacementMode::Detached
        || !matches!(order.maker, ScAddress::Account(_))
        || credentials.address != order.maker
        || credentials.signature_expiration_ledger != order.expires_at_ledger
        || credentials.signature == ScVal::Void
    {
        return Err(RecordError::InvalidAuthorization);
    }
    let include_trust = entry.root_invocation.sub_invocations.len() == 3;
    if (include_trust && order.buy_contract() == Some(*xlm_token))
        || entry.root_invocation
            != authorization_invocation(order, settlement, xlm_token, include_trust)
    {
        return Err(RecordError::InvalidAuthorization);
    }
    Ok(())
}

/// Settlement amounts in raw token units. When buying XLM the router output
/// includes the executor reward and the maker's balance delta excludes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillReceipt {
    pub order_id: [u8; 32],
    pub router_output: u128,
    pub maker_buy_delta_before_reward: u128,
    pub reward_xlm: u128,
    pub reward_to: String,
}

/// Why a fill receipt was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReceiptError {
    /// The value does not match the settlement's typed receipt structure.
    #[error("limit-order fill simulation returned an invalid receipt")]
    Invalid,
    /// The receipt does not match the order, maker payout or executor reward.
    #[error("limit-order fill receipt does not match the expected order and payouts")]
    Mismatch,
}

/// Check the order ID, payout floor, reward and recipient against a typed receipt.
/// [LimitOrderRecord::validate_fill_receipt] supplies the expected ID and amounts from a parsed order.
pub fn validate_fill_receipt(
    id: &[u8; 32],
    min_buy_amount: u128,
    reward_xlm: u128,
    reward_to: &str,
    value: &ScVal,
) -> Result<FillReceipt, ReceiptError> {
    let Some(
        [
            delta,
            ScVal::Bytes(order_id),
            ScVal::Address(recipient),
            reward,
            output,
        ],
    ) = fields(
        value,
        [
            "maker_buy_delta_before_reward",
            "order_id",
            "reward_to",
            "reward_xlm",
            "router_output",
        ],
    )
    else {
        return Err(ReceiptError::Invalid);
    };
    let order_id: [u8; 32] = order_id
        .as_slice()
        .try_into()
        .map_err(|_| ReceiptError::Invalid)?;
    let router_output = amount(output).ok_or(ReceiptError::Invalid)?;
    let maker_buy_delta_before_reward = amount(delta).ok_or(ReceiptError::Invalid)?;
    let reward = amount(reward).ok_or(ReceiptError::Invalid)?;
    if &order_id != id
        || address_strkey(recipient) != reward_to
        || reward != reward_xlm
        || maker_buy_delta_before_reward < min_buy_amount
    {
        return Err(ReceiptError::Mismatch);
    }
    Ok(FillReceipt {
        order_id,
        router_output,
        maker_buy_delta_before_reward,
        reward_xlm: reward,
        reward_to: reward_to.to_owned(),
    })
}
