//! Match successful Horizon fills to the settlement's Stellar RPC events.

use crate::{
    Contract,
    address::{hex, parse_address, parse_hash},
    network::address_strkey,
    order, scval,
    xdr::{ContractEvent, ContractEventBody, ContractEventType, ScAddress, ScVal, TransactionMeta},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitOrderFill {
    pub order_id: [u8; 32],
    pub maker: ScAddress,
    pub settlement: Contract,
    pub transaction_hash: [u8; 32],
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitOrderFillAmounts {
    pub sell_token: Contract,
    pub sell_amount: u128,
    pub buy_token: Contract,
    /// Net amount received by the maker, excluding any XLM execution reward.
    pub buy_amount: u128,
}

/// Extract an order ID from a successful settlement fill in Horizon operation JSON.
pub fn get_limit_order_fill_operation(
    operation: &Value,
    settlement: Contract,
    maker: &str,
) -> Option<LimitOrderFill> {
    if operation["type"] != "invoke_host_function" || operation["transaction_successful"] != true {
        return None;
    }
    let params = operation["parameters"].as_array()?;
    let decode = |i: usize| order::canonical_xdr::<ScVal>(params.get(i)?["value"].as_str()?);
    if decode(0)? != settlement.to_sc_val() || decode(1)? != scval::symbol("fill") {
        return None;
    }
    let order = order::order_from_value(decode(2)?)?;
    if address_strkey(&order.maker) != maker || order.maker != parse_address(maker).ok()? {
        return None;
    }
    Some(LimitOrderFill {
        order_id: Sha256::digest(scval::to_xdr(&order.value)).into(),
        maker: order.maker,
        settlement,
        transaction_hash: parse_hash(operation["transaction_hash"].as_str()?)?,
        created_at: operation["created_at"].as_str()?.to_owned(),
    })
}

impl LimitOrderFill {
    /// Require the emitter, order ID and maker to match before reading amounts.
    pub fn amounts(&self, event: &ContractEvent) -> Option<LimitOrderFillAmounts> {
        if event.type_ != ContractEventType::Contract
            || event.contract_id.as_ref()?.0.0 != self.settlement.0
        {
            return None;
        }
        let ContractEventBody::V0(body) = &event.body;
        let [name, id, ScVal::Address(maker), ..] = body.topics.as_slice() else {
            return None;
        };
        if name != &scval::symbol("filled")
            || id != &scval::bytes(&self.order_id)
            || maker != &self.maker
        {
            return None;
        }
        let token = |key| match scval::field(&body.data, key)? {
            ScVal::Address(address) => Contract::from_sc_address(address),
            _ => None,
        };
        let amount = |key| scval::as_u128(scval::field(&body.data, key)?).filter(|n| *n > 0);
        Some(LimitOrderFillAmounts {
            sell_token: token("sell_token")?,
            sell_amount: amount("sell_amount")?,
            buy_token: token("buy_token")?,
            buy_amount: amount("maker_buy_delta_before_reward")?,
        })
    }
}

/// Read the matching event from a getTransaction result, including v3 or v4 metadata.
pub fn get_limit_order_fill_amounts(
    transaction: &Value,
    fill: &LimitOrderFill,
) -> Option<LimitOrderFillAmounts> {
    if transaction["status"] != "SUCCESS" || transaction["txHash"] != hex(&fill.transaction_hash) {
        return None;
    }
    if let Some(groups) = transaction["events"]["contractEventsXdr"].as_array() {
        for group in groups {
            let entries = group
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(group));
            if let Some(result) = entries
                .iter()
                .find_map(|v| fill.amounts(&scval::from_base64(v.as_str()?)?))
            {
                return Some(result);
            }
        }
    }
    match scval::from_base64(transaction["resultMetaXdr"].as_str()?)? {
        TransactionMeta::V3(meta) => meta
            .soroban_meta?
            .events
            .iter()
            .find_map(|event| fill.amounts(event)),
        TransactionMeta::V4(meta) => meta
            .operations
            .iter()
            .flat_map(|op| op.events.iter())
            .find_map(|event| fill.amounts(event)),
        _ => None,
    }
}
