//! Validate Aquarius find-path responses and compute local slippage bounds.
//!
//! The caller supplies the requested pair and amount. Route validation checks
//! what the router would be asked to execute. It does not verify pool state,
//! reprice the swap or establish that a quoted amount is still available.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use stellar_xdr::{Limits, ReadXdr, ScVal};
use thiserror::Error;

use crate::{
    Contract, Hop, Plan, PlanPart,
    order::I128_MAX,
    quote::SHARE_DENOMINATOR,
    route::{self, MAX_HOPS, MAX_PARTS, MAX_STAGES, RouteError},
    scval,
};

/// Requested amount in the token's smallest units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amount {
    ExactIn(u128),
    ExactOut(u128),
}

/// A route lookup or slippage calculation failed.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PathError {
    /// The API explicitly reported that it could not find a route.
    #[error("no route found")]
    NoRoute,
    /// Missing or inconsistent response data.
    #[error("invalid swap quote: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error("slippage must be below 10,000 basis points")]
    InvalidSlippage,
    #[error("amount must fit a positive i128")]
    AmountOutOfRange,
}

fn check_success(response: &Value) -> Result<(), PathError> {
    match response["success"].as_bool() {
        Some(true) => Ok(()),
        Some(false) => Err(PathError::NoRoute),
        None => Err(PathError::Invalid("expected a boolean success flag")),
    }
}

fn positive(value: u128) -> Result<u128, PathError> {
    if (1..=I128_MAX).contains(&value) {
        Ok(value)
    } else {
        Err(PathError::AmountOutOfRange)
    }
}

fn decimal(value: &Value) -> Result<u128, PathError> {
    let text = value
        .as_str()
        .ok_or(PathError::Invalid("expected an amount string"))?;
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PathError::Invalid("expected a canonical positive integer"));
    }
    positive(text.parse().map_err(|_| PathError::AmountOutOfRange)?)
}

fn contract(value: &Value) -> Result<Contract, PathError> {
    value
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or(PathError::Invalid("invalid contract address"))
}

fn token(value: &ScVal) -> Result<Contract, PathError> {
    if let ScVal::Address(address) = value
        && let Some(contract) = Contract::from_sc_address(address)
    {
        return Ok(contract);
    }
    Err(PathError::Invalid("hop token must be a contract"))
}

pub(crate) struct ChainHop {
    pub tokens: Vec<Contract>,
    pub index: [u8; 32],
    pub output: Contract,
}

pub(crate) fn decode_chain(encoded: &str) -> Result<Vec<ChainHop>, PathError> {
    if encoded.len() > 32_768 {
        return Err(PathError::Invalid("oversized swap_chain_xdr"));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| PathError::Invalid("invalid base64 in swap_chain_xdr"))?;
    let limits = Limits {
        depth: 32,
        len: bytes.len(),
    };
    let value = ScVal::from_xdr(&bytes, limits)
        .map_err(|_| PathError::Invalid("invalid swap_chain_xdr"))?;
    if scval::to_base64(&value) != encoded {
        return Err(PathError::Invalid("noncanonical swap_chain_xdr"));
    }
    let ScVal::Vec(Some(chain)) = value else {
        return Err(PathError::Invalid("swap_chain_xdr must contain a vector"));
    };
    if !(1..=MAX_HOPS).contains(&chain.len()) {
        return Err(PathError::Invalid("invalid number of hops"));
    }
    let mut result = Vec::with_capacity(chain.len());
    for hop in chain.iter() {
        let ScVal::Vec(Some(fields)) = hop else {
            return Err(PathError::Invalid("expected a hop tuple"));
        };
        let [ScVal::Vec(Some(tokens)), ScVal::Bytes(index), output] = fields.0.as_slice() else {
            return Err(PathError::Invalid("invalid hop fields"));
        };
        let token_out = token(output)?;
        let index = index
            .0
            .as_slice()
            .try_into()
            .map_err(|_| PathError::Invalid("expected 32-byte pool index"))?;
        result.push(ChainHop {
            tokens: tokens.iter().map(token).collect::<Result<_, _>>()?,
            index,
            output: token_out,
        });
    }
    Ok(result)
}

fn hops(data: &Value) -> Result<Vec<Hop>, PathError> {
    let pools = data["pools"]
        .as_array()
        .filter(|v| (1..=MAX_HOPS).contains(&v.len()))
        .ok_or(PathError::Invalid("invalid number of pools"))?;
    let path = data["tokens_addresses"]
        .as_array()
        .filter(|v| v.len() == pools.len() + 1)
        .ok_or(PathError::Invalid("token path does not match pool count"))?;
    let encoded = data["swap_chain_xdr"]
        .as_str()
        .ok_or(PathError::Invalid("missing swap_chain_xdr"))?;
    let chain = decode_chain(encoded)?;
    if chain.len() != pools.len() {
        return Err(PathError::Invalid("expected one hop per pool"));
    }
    let mut result = Vec::with_capacity(chain.len());
    for (i, hop) in chain.into_iter().enumerate() {
        let token_out = hop.output;
        if token_out != contract(&path[i + 1])? {
            return Err(PathError::Invalid("hop output differs from token path"));
        }
        result.push(Hop {
            pool: contract(&pools[i])?,
            pool_tokens: hop.tokens.into(),
            pool_index: Some(hop.index),
            token_in: contract(&path[i])?,
            token_out,
        });
    }
    Ok(result)
}

/// Decode a `/find-path/` or `/find-path-strict-receive/` quote. Both use a
/// forward chain. In strict receive mode the response amount is the input.
pub fn parse_chain(
    response: &Value,
    sell: Contract,
    buy: Contract,
    amount: Amount,
) -> Result<Plan, PathError> {
    check_success(response)?;
    let quoted = match &response["amount"] {
        Value::Number(n) => positive(n.as_u128().ok_or(PathError::AmountOutOfRange)?)?,
        value => decimal(value)?,
    };
    let (amount_in, amount_out) = match amount {
        Amount::ExactIn(input) => (positive(input)?, quoted),
        Amount::ExactOut(output) => (quoted, positive(output)?),
    };
    let plan = Plan {
        token_in: sell,
        token_out: buy,
        amount_in,
        amount_out,
        stages: vec![vec![PlanPart {
            share: SHARE_DENOMINATOR,
            hops: hops(response)?,
            amount_in,
            amount_out,
        }]],
    };
    route::check_plan(&plan, &sell, &buy, amount_in)?;
    Ok(plan)
}

fn part(data: &Value) -> Result<PlanPart, PathError> {
    // Shares are JSON numbers, including integral forms such as 1e4.
    // Token amounts stay in integer arithmetic at their full precision.
    let share = data["share"]
        .as_f64()
        .filter(|s| s.fract() == 0.0 && (1.0..=f64::from(SHARE_DENOMINATOR)).contains(s))
        .ok_or(PathError::Invalid("invalid part share"))?;
    Ok(PlanPart {
        share: share as u32,
        amount_in: decimal(&data["amount_in"])?,
        amount_out: decimal(&data["amount_out"])?,
        hops: hops(data)?,
    })
}

/// Decode an exact-input `/find-path-split/` quote, including single-chain plans.
/// The readable stages must encode to exactly the returned `stages_xdr`.
pub fn parse_split(
    response: &Value,
    sell: Contract,
    buy: Contract,
    amount_in: u128,
) -> Result<Plan, PathError> {
    check_success(response)?;
    if decimal(&response["amount_in"])? != positive(amount_in)? {
        return Err(PathError::Invalid("input differs from requested amount"));
    }
    let stages = response["stages"]
        .as_array()
        .filter(|v| (1..=MAX_STAGES).contains(&v.len()))
        .ok_or(PathError::Invalid("invalid stages"))?;
    let mut plan = Plan {
        token_in: sell,
        token_out: buy,
        amount_in,
        amount_out: decimal(&response["amount_out"])?,
        stages: Vec::with_capacity(stages.len()),
    };
    for stage in stages {
        let parts = stage
            .as_array()
            .filter(|v| (1..=MAX_PARTS).contains(&v.len()))
            .ok_or(PathError::Invalid("invalid stage parts"))?;
        plan.stages
            .push(parts.iter().map(part).collect::<Result<_, _>>()?);
    }
    route::check_plan(&plan, &sell, &buy, amount_in)?;
    let encoded = plan.split_stages().map_err(RouteError::from)?;
    if response["stages_xdr"] != scval::to_base64(&encoded) {
        return Err(PathError::Invalid("stages_xdr differs from the plan"));
    }
    Ok(plan)
}

/// Compute the minimum output (floor) or maximum input (ceiling) locally.
/// Slippage is in basis points from 0 to 9,999. A tiny minimum can round to zero.
pub fn guard(amount: Amount, plan: &Plan, slippage_bps: u32) -> Result<u128, PathError> {
    let retained = SHARE_DENOMINATOR
        .checked_sub(slippage_bps)
        .filter(|v| *v > 0)
        .ok_or(PathError::InvalidSlippage)?;
    positive(plan.amount_in)?;
    positive(plan.amount_out)?;
    match amount {
        Amount::ExactIn(input) if input == plan.amount_in => {
            Ok(route::allocation(plan.amount_out, retained))
        }
        Amount::ExactOut(output) if output == plan.amount_out && plan.is_chain() => {
            // ceil(x * (1 + s)) = 2*x - floor(x * (1 - s)).
            // Twice a positive i128 fits in u128.
            positive(2 * plan.amount_in - route::allocation(plan.amount_in, retained))
        }
        _ => Err(PathError::Invalid(
            "plan does not match requested amount or mode",
        )),
    }
}

fn decimal_parts(text: &str) -> Result<(&str, &str), PathError> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || text.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(PathError::Invalid("expected an unsigned decimal"));
    }
    Ok((whole, fraction))
}

/// Convert a decimal sell amount to positive base units with no loss of precision.
pub fn sell_amount_to_raw(text: &str, decimals: u32) -> Result<u128, PathError> {
    if decimals > 38 {
        return Err(PathError::Invalid("token decimals must be at most 38"));
    }
    let (whole, fraction) = decimal_parts(text)?;
    let n = decimals as usize;
    if fraction.bytes().skip(n).any(|b| b != b'0') {
        return Err(PathError::Invalid("fractional base units"));
    }
    let digits = whole
        .bytes()
        .chain(fraction.bytes().chain(std::iter::repeat(b'0')).take(n));
    positive(
        digits
            .into_iter()
            .try_fold(0u128, |amount, b| {
                amount.checked_mul(10)?.checked_add(u128::from(b - b'0'))
            })
            .ok_or(PathError::AmountOutOfRange)?,
    )
}

/// A decimal percentage from zero through ten, applied to net output after fees.
pub fn get_swap_minimum(
    output: u128,
    slippage: &str,
    fee: Option<&crate::fees::ProviderFeeConfig>,
) -> Result<u128, crate::Error> {
    use num_bigint::BigUint;
    use num_traits::ToPrimitive;
    let output = positive(output)?;
    if slippage.len() > 100 {
        return Err(PathError::InvalidSlippage.into());
    }
    let (whole, fraction) = decimal_parts(slippage)?;
    let tolerance = BigUint::parse_bytes(format!("{whole}{fraction}").as_bytes(), 10)
        .ok_or(PathError::InvalidSlippage)?;
    let scale = BigUint::from(10u32).pow(fraction.len() as u32);
    if tolerance > &scale * 10u8 {
        return Err(PathError::InvalidSlippage.into());
    }
    let denominator = scale * 100u8;
    let quoted = if let Some(provider) = fee {
        provider.net_amount(output)?
    } else {
        output
    };
    (BigUint::from(quoted) * (&denominator - tolerance) / denominator)
        .to_u128()
        .ok_or(PathError::AmountOutOfRange.into())
}

/// Set historical_batch only for an older batch containing trust then swap.
pub fn get_swap_split_result(result: &ScVal, historical_batch: bool) -> Result<u128, PathError> {
    let invalid = PathError::Invalid("unexpected swap result");
    let value = if historical_batch {
        let Some([ScVal::Void, output]) = scval::as_vec(result) else {
            return Err(invalid);
        };
        output
    } else {
        result
    };
    scval::as_u128(value).ok_or(invalid)
}
