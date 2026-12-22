//! Unsigned Aquarius router operations with fixed source-account authorization.

use stellar_xdr::{
    AccountId, Operation, PublicKey, ScAddress, ScVal, SorobanAuthorizationEntry,
    SorobanCredentials, Uint256,
};

use crate::{
    Contract,
    network::classic_token,
    order::{I128_MAX, invocation},
    quote::{Hop, Plan},
    route::{RouteError, check_plan},
    scval::{bytes, i128_val, u128_val, vec as vec_val},
    tx,
};

/// The router entry point and interpretation of the swap guard.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SwapKind {
    /// One exact-input chain. The guard is the minimum output.
    Chained,
    /// One exact-output chain. The guard is the maximum input.
    StrictReceive,
    /// Exact input across one or more stages. The guard is the minimum total output.
    Split,
    /// A single pool, with the input transferred directly to that pool.
    Pool,
}

/// Trusted classic asset details for an optional receive trustline.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ReceiveTrustline<'a> {
    pub passphrase: &'a str,
    pub code: &'a str,
    pub issuer: &'a str,
}

fn invalid(reason: &str) -> RouteError {
    RouteError::InvalidQuote(reason.to_owned())
}

pub(crate) fn check_pool_order(hop: &Hop) -> Result<(), RouteError> {
    if !hop.pool_tokens.windows(2).all(|pair| pair[0] < pair[1]) {
        return Err(invalid(
            "pool tokens must be in strictly ascending router order",
        ));
    }
    Ok(())
}

fn pool_args(hop: &Hop, amount_in: u128) -> Result<Vec<ScVal>, RouteError> {
    let index = hop.pool_index.ok_or(RouteError::UnknownPool(hop.pool))?;
    Ok(vec![
        vec_val(hop.pool_tokens.iter().map(Contract::to_sc_val).collect()),
        hop.token_in.to_sc_val(),
        hop.token_out.to_sc_val(),
        bytes(&index),
        u128_val(amount_in),
    ])
}

/// Build a read-only `estimate_swap` call for one pool. Simulate it to obtain a u128 output.
pub fn estimate_swap_operation(
    router: Contract,
    hop: &Hop,
    amount_in: u128,
) -> Result<Operation, RouteError> {
    if !(1..=I128_MAX).contains(&amount_in) {
        return Err(invalid("amount_in must fit a positive i128"));
    }
    check_pool_order(hop)?;
    if hop.token_in == hop.token_out
        || !hop.pool_tokens.contains(&hop.token_in)
        || !hop.pool_tokens.contains(&hop.token_out)
    {
        return Err(invalid("expected two distinct tokens in the selected pool"));
    }
    Ok(tx::invocation(
        router,
        "estimate_swap",
        pool_args(hop, amount_in)?,
        vec![],
    ))
}

/// Build the router's exact-input split operation with a minimum total output.
/// For a collector, use [crate::ProviderFeeConfig::build_swap_split_operation].
pub fn build_swap_split_operation(
    router: Contract,
    source: [u8; 32],
    plan: &Plan,
    minimum: u128,
    trustline: Option<ReceiveTrustline<'_>>,
) -> Result<Operation, RouteError> {
    match trustline {
        Some(asset) => {
            swap_operation_with_trustline(router, source, plan, SwapKind::Split, minimum, asset)
        }
        None => swap_operation(router, source, plan, SwapKind::Split, minimum),
    }
}

/// Build a swap for a source account that can already receive the output token.
/// Pass a trusted router and the reviewed plan. All amounts are in raw units.
/// The router returns the actual input for strict receive and the output otherwise.
pub fn swap_operation(
    router: Contract,
    source: [u8; 32],
    plan: &Plan,
    kind: SwapKind,
    guard: u128,
) -> Result<Operation, RouteError> {
    build_swap(router, source, plan, kind, guard, None)
}

/// Like [swap_operation], with an additional `trust(source)` authorization.
/// Supply the classic asset selected by the caller and the configured network passphrase.
/// The derived Stellar Asset Contract must equal the plan's output token.
pub fn swap_operation_with_trustline(
    router: Contract,
    source: [u8; 32],
    plan: &Plan,
    kind: SwapKind,
    guard: u128,
    trustline: ReceiveTrustline<'_>,
) -> Result<Operation, RouteError> {
    let issuer = stellar_strkey::ed25519::PublicKey::from_string(trustline.issuer)
        .map_err(|_| invalid("invalid receive asset issuer"))?;
    if issuer.0 == source {
        return Err(invalid("the source issues the receive asset"));
    }
    let token = classic_token(trustline.passphrase, trustline.code, trustline.issuer)
        .map_err(|_| invalid("invalid receive asset"))?;
    if token != plan.token_out {
        return Err(invalid("the receive asset does not match the output token"));
    }
    build_swap(router, source, plan, kind, guard, Some(token))
}

fn build_swap(
    router: Contract,
    source: [u8; 32],
    plan: &Plan,
    kind: SwapKind,
    guard: u128,
    trust: Option<Contract>,
) -> Result<Operation, RouteError> {
    check_plan(plan, &plan.token_in, &plan.token_out, plan.amount_in)?;
    for hop in plan.hops() {
        check_pool_order(hop)?;
    }
    if guard > I128_MAX || (kind == SwapKind::StrictReceive && guard == 0) {
        return Err(invalid("swap guard is outside the token amount range"));
    }

    let user = ScVal::Address(ScAddress::Account(AccountId(
        PublicKey::PublicKeyTypeEd25519(Uint256(source)),
    )));
    let mut children = Vec::new();
    if let Some(asset) = trust {
        children.push(invocation(
            &asset.to_sc_address(),
            "trust",
            vec![user.clone()],
            vec![],
        ));
    }
    // Strict receive pulls the maximum input and refunds the unspent difference.
    let debit = if kind == SwapKind::StrictReceive {
        guard
    } else {
        plan.amount_in
    };
    let debit = i128::try_from(debit).map_err(|_| invalid("input transfer exceeds i128"))?;
    let transfer = |to: Contract| {
        invocation(
            &plan.token_in.to_sc_address(),
            "transfer",
            vec![user.clone(), to.to_sc_val(), i128_val(debit)],
            vec![],
        )
    };

    let mut args = vec![user.clone()];
    let name = match kind {
        SwapKind::Chained | SwapKind::StrictReceive => {
            let (name, amount) = if kind == SwapKind::StrictReceive {
                ("swap_chained_strict_receive", plan.amount_out)
            } else {
                ("swap_chained", plan.amount_in)
            };
            args.extend([
                plan.swaps_chain()?,
                plan.token_in.to_sc_val(),
                u128_val(amount),
            ]);
            children.push(transfer(router));
            name
        }
        SwapKind::Split => {
            args.extend([
                plan.split_stages()?,
                plan.token_in.to_sc_val(),
                plan.token_out.to_sc_val(),
                u128_val(plan.amount_in),
            ]);
            children.push(transfer(router));
            "swap_split"
        }
        SwapKind::Pool => {
            let mut hops = plan.hops();
            let (Some(hop), None) = (hops.next(), hops.next()) else {
                return Err(invalid("a single-pool swap requires exactly one hop"));
            };
            args.extend(pool_args(hop, plan.amount_in)?);
            let position = |token| {
                hop.pool_tokens
                    .binary_search(&token)
                    .ok()
                    .and_then(|i| u32::try_from(i).ok())
                    .map(ScVal::U32)
                    .ok_or_else(|| invalid("invalid token position in pool"))
            };
            // router.swap invokes pool.swap, which pulls the input from the source.
            children.push(invocation(
                &hop.pool.to_sc_address(),
                "swap",
                vec![
                    user.clone(),
                    position(hop.token_in)?,
                    position(hop.token_out)?,
                    u128_val(plan.amount_in),
                    u128_val(guard),
                ],
                vec![transfer(hop.pool)],
            ));
            "swap"
        }
    };
    args.push(u128_val(guard));
    let auth = SorobanAuthorizationEntry {
        credentials: SorobanCredentials::SourceAccount,
        root_invocation: invocation(&router.to_sc_address(), name, args.clone(), children),
    };
    Ok(tx::invocation(router, name, args, vec![auth]))
}
