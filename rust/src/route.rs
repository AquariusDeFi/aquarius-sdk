//! Validates a swap plan against the order and encodes the settlement's route.

use std::{fmt, sync::Arc};

use crate::{
    Contract,
    encode::EncodeError,
    quote::{Plan, PlanPart, SHARE_DENOMINATOR},
};
use stellar_xdr::{ScAddress, ScVal};

use crate::{order::I128_MAX, scval};

/// The router's limits on a `swap_split` plan.
pub const MAX_STAGES: usize = 4;
pub const MAX_PARTS: usize = 4;
pub const MAX_HOPS: usize = 4;

/// Select the argument format implemented by the trusted settlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RouteFormat {
    /// A vector of hops. Split plans are unsupported.
    #[default]
    Legacy,
    /// An enum carrying either one chain or split stages.
    Typed,
}

/// The settlement's encoded `Route`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Route {
    Legacy(Arc<ScVal>),
    Chained(Arc<ScVal>),
    Split(Arc<ScVal>),
}

impl Route {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Legacy(_) => "legacy",
            Self::Chained(_) => "chained",
            Self::Split(_) => "split",
        }
    }

    /// The value of the route argument.
    pub fn to_scval(&self) -> ScVal {
        match self {
            Self::Legacy(value) | Self::Chained(value) | Self::Split(value) => {
                value.as_ref().clone()
            }
        }
    }
}

/// A plan the SDK would refuse to build a fill from, with the SDK's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    /// The plan's input is not the order's sell amount.
    AmountMismatch,
    /// A hop's pool is not in the router catalog.
    UnknownPool(Contract),
    /// The plan does not describe what the router would execute.
    InvalidQuote(String),
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RouteError::AmountMismatch => {
                f.write_str("split plan amount must match the order input")
            }
            RouteError::UnknownPool(pool) => write!(f, "pool {pool} is not in the router catalog"),
            RouteError::InvalidQuote(reason) => write!(f, "Invalid swap quote: {reason}"),
        }
    }
}

impl std::error::Error for RouteError {}

impl From<EncodeError> for RouteError {
    fn from(error: EncodeError) -> Self {
        Self::InvalidQuote(error.to_string())
    }
}

fn ensure(ok: bool, reason: &str) -> Result<(), RouteError> {
    if ok {
        Ok(())
    } else {
        Err(RouteError::InvalidQuote(reason.to_owned()))
    }
}

/// A token amount the SDK accepts: an integer from 1 to 2^127 - 1.
fn quote_amount(amount: u128, label: &str) -> Result<u128, RouteError> {
    ensure(
        (1..=I128_MAX).contains(&amount),
        &format!("{label} is not an integer from 1 to 2^127 - 1"),
    )?;
    Ok(amount)
}

/// `floor(amount * share / 10_000)` without overflow, as the router allocates a part.
pub(crate) fn allocation(amount: u128, share: u32) -> u128 {
    let denominator = u128::from(SHARE_DENOMINATOR);
    let share = u128::from(share);
    (amount / denominator) * share + (amount % denominator) * share / denominator
}

/// One chain of a part, checked as the SDK checks a part's chain: at most four hops through
/// distinct pools, a connected path from the stage's input, each pool holding the hop's
/// input and a different output. Returns the token the chain ends in.
fn chain_end(part: &PlanPart, token_in: &Contract) -> Result<Contract, RouteError> {
    let hops = &part.hops;
    ensure(!hops.is_empty(), "a chain has no hops")?;
    ensure(
        hops.len() <= MAX_HOPS,
        &format!("a chain has more than {MAX_HOPS} hops"),
    )?;
    let mut pools: Vec<&Contract> = hops.iter().map(|hop| &hop.pool).collect();
    pools.sort();
    pools.dedup();
    ensure(pools.len() == hops.len(), "a chain lists a pool twice")?;
    // The path the hops spell: the first hop's input, then every hop's output.
    let mut tokens = vec![hops[0].token_in];
    tokens.extend(hops.iter().map(|hop| hop.token_out));
    ensure(
        tokens[0] == *token_in,
        "a chain does not start at its stage input",
    )?;
    let mut used: Vec<(&[Contract], [u8; 32])> = Vec::with_capacity(hops.len());
    for (position, hop) in hops.iter().enumerate() {
        ensure(
            hop.token_in == tokens[position],
            "a hop's input is not the previous hop's output",
        )?;
        let mut distinct = hop.pool_tokens.to_vec();
        distinct.sort();
        distinct.dedup();
        ensure(
            distinct.len() == hop.pool_tokens.len(),
            "a hop's pool tokens repeat",
        )?;
        ensure(
            hop.pool_tokens.contains(&tokens[position]),
            "a hop's pool does not hold its input",
        )?;
        ensure(
            hop.pool_tokens.contains(&tokens[position + 1]),
            "a hop's pool does not hold its output",
        )?;
        ensure(
            tokens[position] != tokens[position + 1],
            "a hop's input and output are the same token",
        )?;
        let key = (
            hop.pool_tokens.as_ref(),
            hop.pool_index.ok_or(RouteError::UnknownPool(hop.pool))?,
        );
        ensure(!used.contains(&key), "a chain uses a pool twice")?;
        used.push(key);
    }
    Ok(*tokens.last().expect("a chain has tokens"))
}

/// Validate a single chain and encode it for a legacy settlement.
pub fn legacy_route(
    plan: &Plan,
    sell_token: &Contract,
    buy_token: &Contract,
    sell_amount: u128,
) -> Result<Route, RouteError> {
    check_plan(plan, sell_token, buy_token, sell_amount)?;
    Ok(Route::Legacy(plan.legacy_route()?.into()))
}

/// The settlement route of `plan` for an order selling `sell_amount` of `sell_token` for
/// `buy_token`: `Chained` for a single chain, `Split` otherwise.
pub fn route_for_plan(
    plan: &Plan,
    sell_token: &Contract,
    buy_token: &Contract,
    sell_amount: u128,
) -> Result<Route, RouteError> {
    check_plan(plan, sell_token, buy_token, sell_amount)?;
    if plan.is_chain() {
        Ok(Route::Chained(plan.chained_route()?.into()))
    } else {
        Ok(Route::Split(plan.split_route()?.into()))
    }
}

/// `plan` as `Route::Split` whatever its shape, as the SDK encodes a split plan.
pub fn split_route(
    plan: &Plan,
    sell_token: &Contract,
    buy_token: &Contract,
    sell_amount: u128,
) -> Result<Route, RouteError> {
    check_plan(plan, sell_token, buy_token, sell_amount)?;
    Ok(Route::Split(plan.split_route()?.into()))
}

/// Checks the plan as the SDK checks a split plan.
pub(crate) fn check_plan(
    plan: &Plan,
    sell_token: &Contract,
    buy_token: &Contract,
    sell_amount: u128,
) -> Result<(), RouteError> {
    if plan.amount_in != sell_amount {
        return Err(RouteError::AmountMismatch);
    }
    ensure(
        sell_token != buy_token,
        "token_in and token_out are the same",
    )?;
    ensure(
        plan.token_in == *sell_token && plan.token_out == *buy_token,
        "the plan is not for the order's pair",
    )?;
    let mut stage_amount = quote_amount(plan.amount_in, "amount_in")?;
    let mut stage_token = *sell_token;
    ensure(!plan.stages.is_empty(), "the plan has no stages")?;
    ensure(
        plan.stages.len() <= MAX_STAGES,
        &format!("the plan has more than {MAX_STAGES} stages"),
    )?;
    for parts in &plan.stages {
        ensure(!parts.is_empty(), "a stage has no parts")?;
        ensure(
            parts.len() <= MAX_PARTS,
            &format!("a stage has more than {MAX_PARTS} parts"),
        )?;
        let shares: u64 = parts.iter().map(|part| u64::from(part.share)).sum();
        ensure(
            shares == u64::from(SHARE_DENOMINATOR),
            &format!("the shares of a stage do not sum to {SHARE_DENOMINATOR}"),
        )?;
        let (mut allocated, mut output) = (0_u128, 0_u128);
        let mut stage_end = None;
        for (index, part) in parts.iter().enumerate() {
            ensure(
                (1..=SHARE_DENOMINATOR).contains(&part.share),
                &format!("a share is not an integer from 1 to {SHARE_DENOMINATOR}"),
            )?;
            // Every part but the last gets the floor of its share; the last takes the rest.
            let amount = if index == parts.len() - 1 {
                stage_amount - allocated
            } else {
                allocation(stage_amount, part.share)
            };
            ensure(
                quote_amount(part.amount_in, "a part's amount_in")? == amount,
                "a part's amount_in is not the router's allocation",
            )?;
            allocated += amount;
            // The router adds a stage's outputs up in a u128.
            output = output
                .checked_add(quote_amount(part.amount_out, "a part's amount_out")?)
                .ok_or_else(|| {
                    RouteError::InvalidQuote("a stage's output does not fit in u128".into())
                })?;
            let end = chain_end(part, &stage_token)?;
            let stage_end = *stage_end.get_or_insert(end);
            ensure(
                end == stage_end,
                "the chains of a stage end in different tokens",
            )?;
        }
        stage_token = stage_end.expect("a stage has parts");
        stage_amount = output;
    }
    ensure(
        stage_token == *buy_token,
        "the last stage does not end at token_out",
    )?;
    ensure(
        stage_amount == quote_amount(plan.amount_out, "amount_out")?,
        "amount_out is not the output of the last stage",
    )?;
    Ok(())
}

/// A route supplied by the caller. A split quote can have just one part.
/// Use [FillRoute::Split] to retain the split entry point in that case.
#[derive(Debug, Clone, Copy)]
pub enum FillRoute<'a> {
    /// A base64-encoded router swaps_chain. The settlement checks actual proceeds.
    ChainXdr(&'a str),
    /// Select a chain or a split according to the shape of the plan.
    Plan(&'a Plan),
    /// Require the typed settlement's Split variant, regardless of plan shape.
    Split(&'a Plan),
}

impl<'a> From<&'a Plan> for FillRoute<'a> {
    fn from(plan: &'a Plan) -> Self {
        Self::Plan(plan)
    }
}

impl<'a> From<&'a str> for FillRoute<'a> {
    fn from(chain: &'a str) -> Self {
        Self::ChainXdr(chain)
    }
}

fn chain_route(encoded: &str, pair: Option<(Contract, Contract)>) -> Result<ScVal, RouteError> {
    let hops =
        crate::path::decode_chain(encoded).map_err(|e| RouteError::InvalidQuote(e.to_string()))?;
    let mut input = pair.map(|(sell, _)| sell);
    let mut used = Vec::new();
    let mut route = Vec::with_capacity(hops.len());
    for hop in &hops {
        let mut tokens = hop.tokens.clone();
        tokens.sort_unstable();
        tokens.dedup();
        ensure(
            tokens.len() >= 2 && tokens.len() == hop.tokens.len(),
            "invalid pool tokens",
        )?;
        ensure(
            tokens.contains(&hop.output),
            "pool does not hold its output",
        )?;
        if let Some(token) = input {
            ensure(
                token != hop.output && tokens.contains(&token),
                "invalid chain input",
            )?;
        }
        let key = (tokens, hop.index);
        ensure(!used.contains(&key), "a chain uses a pool twice")?;
        used.push(key);
        input = Some(hop.output);
        route.push(crate::encode::settlement_hop(
            &hop.tokens,
            &hop.index,
            hop.output,
        ));
    }
    if let Some((_, buy)) = pair {
        ensure(input == Some(buy), "chain ends in the wrong token")?;
    }
    Ok(scval::vec(route))
}

/// Convert the router's swaps_chain XDR to the legacy settlement's vector of hops.
/// Use [fill_parameters] to also check both ends against a particular order.
pub fn route_scval_from_swap_chain(encoded: &str) -> Result<ScVal, RouteError> {
    chain_route(encoded, None)
}

/// Encode a settlement call from a validated registry record and an explicit route.
/// This helper does not simulate the call or check the order's current status.
pub fn fill_parameters<'a>(
    record: &crate::LimitOrderRecord,
    reward_to: &ScAddress,
    input: impl Into<FillRoute<'a>>,
    format: RouteFormat,
) -> Result<Vec<ScVal>, RouteError> {
    let order = record.order();
    let invalid = || RouteError::InvalidQuote("expected contract tokens".into());
    let sell = order.sell_contract().ok_or_else(invalid)?;
    let buy = order.buy_contract().ok_or_else(invalid)?;
    let route = match (input.into(), format) {
        (FillRoute::ChainXdr(encoded), format) => {
            let hops = chain_route(encoded, Some((sell, buy)))?;
            match format {
                RouteFormat::Legacy => Route::Legacy(hops.into()),
                RouteFormat::Typed => {
                    Route::Chained(scval::vec(vec![scval::symbol("Chained"), hops]).into())
                }
            }
        }
        (FillRoute::Plan(plan), RouteFormat::Legacy) => {
            legacy_route(plan, &sell, &buy, order.sell_amount)?
        }
        (FillRoute::Plan(plan), RouteFormat::Typed) => {
            route_for_plan(plan, &sell, &buy, order.sell_amount)?
        }
        (FillRoute::Split(plan), RouteFormat::Typed) => {
            split_route(plan, &sell, &buy, order.sell_amount)?
        }
        (FillRoute::Split(_), RouteFormat::Legacy) => {
            return Err(RouteError::InvalidQuote(
                "split routes require a typed settlement".into(),
            ));
        }
    };
    Ok(fill_arguments(&order.value, reward_to, &route))
}

/// The arguments of `fill(order, reward_to, route)`.
pub fn fill_arguments(order: &ScVal, reward_to: &ScAddress, route: &Route) -> Vec<ScVal> {
    vec![order.clone(), scval::address(reward_to), route.to_scval()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_is_the_exact_floor() {
        assert_eq!(allocation(1_000_000_000, 6_000), 600_000_000);
        assert_eq!(
            allocation(1_234_567_891, 3_333),
            1_234_567_891 * 3_333 / 10_000
        );
        assert_eq!(allocation(u128::MAX, 10_000), u128::MAX);
        assert_eq!(allocation(u128::MAX, 5_000), u128::MAX / 2);
    }
}
