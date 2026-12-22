//! Atomic allowance updates and order placement.

use super::{
    AquariusClient, Contract, Error, I128_MAX, LimitOrderDraft, PlacementMode,
    PreparedOrderTransaction, TxOptions, order, scval,
};
use crate::{
    batch::{BatchCall, batch_operation},
    xdr::{Operation, ScVal, SorobanAuthorizedInvocation},
};
use std::collections::BTreeMap;

/// Explicit approval limits for programmatic on-chain placement. The default
/// cap for each token is the amount required by this order alone.
#[derive(Clone, Debug)]
pub struct AllowanceLimits {
    pub expiration_ledger: u32,
    pub max_allowances: BTreeMap<Contract, u128>,
}

impl AllowanceLimits {
    pub fn new(expiration_ledger: u32) -> Self {
        Self {
            expiration_ledger,
            max_allowances: BTreeMap::new(),
        }
    }
    fn check(&self, draft: &LimitOrderDraft) -> Result<(), Error> {
        if self.expiration_ledger < draft.order.expires_at_ledger {
            return Err(Error::Invalid("token approvals expire before the order"));
        }
        Ok(())
    }
}

impl LimitOrderDraft {
    /// Token allowances in operation order, combining XLM sales and execution rewards.
    pub fn required_allowances(&self) -> Result<Vec<(Contract, u128)>, Error> {
        if self.order.placement_mode != PlacementMode::ContractOnChain {
            return Err(Error::Invalid(
                "detached orders do not need token allowances",
            ));
        }
        let sell = self
            .order
            .sell_contract()
            .ok_or(Error::Invalid("invalid sell token"))?;
        let native = self.network.native();
        let reward = self.order.executor_reward_xlm;
        if sell == native {
            let amount = self
                .order
                .sell_amount
                .checked_add(reward)
                .filter(|n| *n <= I128_MAX)
                .ok_or(Error::Invalid("XLM allowance exceeds i128"))?;
            Ok(vec![(native, amount)])
        } else {
            Ok(vec![(sell, self.order.sell_amount), (native, reward)])
        }
    }
}

fn call(contract: Contract, method: &str, args: Vec<ScVal>) -> BatchCall {
    BatchCall {
        contract,
        method: method.to_owned(),
        args,
    }
}

fn allowance_call(draft: &LimitOrderDraft, token: Contract) -> BatchCall {
    call(
        token,
        "allowance",
        vec![
            scval::address(&draft.order.maker),
            draft.settlement.to_sc_val(),
        ],
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Grant {
    amount: u128,
    expiration: u32,
}

fn placement(
    draft: &LimitOrderDraft,
    batcher: Contract,
    mut calls: Vec<BatchCall>,
    grants: &[(Contract, Grant)],
    return_results: bool,
) -> Result<Operation, Error> {
    let mut children: Vec<SorobanAuthorizedInvocation> = Vec::new();
    let maker = scval::address(&draft.order.maker);
    let mut append = |call: BatchCall| {
        // The settlement requires authorization for the ID and expiry only.
        let skip = usize::from(call.method == "place_contract_order");
        children.push(order::invocation(
            &call.contract.to_sc_address(),
            &call.method,
            call.args[skip..].to_vec(),
            vec![],
        ));
        calls.push(call);
    };
    if draft.trust {
        let buy = draft
            .order
            .buy_contract()
            .ok_or(Error::Invalid("invalid buy token"))?;
        append(call(buy, "trust", vec![maker.clone()]));
    }
    for (token, grant) in grants {
        let amount =
            i128::try_from(grant.amount).map_err(|_| Error::Invalid("allowance exceeds i128"))?;
        append(call(
            *token,
            "approve",
            vec![
                maker.clone(),
                draft.settlement.to_sc_val(),
                scval::i128_val(amount),
                ScVal::U32(grant.expiration),
            ],
        ));
    }
    append(call(
        draft.settlement,
        "place_contract_order",
        vec![
            maker,
            scval::bytes(&draft.id),
            ScVal::U32(draft.order.expires_at_ledger),
        ],
    ));
    batch_operation(batcher, &draft.maker, &calls, children, return_results)
}

/// Build an absolute approval batch from the caller's current allowances.
/// Preserving a larger allowance requires approving an explicit cap.
pub fn build_onchain_placement_operation(
    draft: &LimitOrderDraft,
    batcher: Contract,
    limits: &AllowanceLimits,
    current: &BTreeMap<Contract, u128>,
) -> Result<Operation, Error> {
    limits.check(draft)?;
    let mut grants = Vec::new();
    for (token, needed) in draft.required_allowances()? {
        let amount = needed.max(current.get(&token).copied().unwrap_or_default());
        let limit = limits.max_allowances.get(&token).copied().unwrap_or(needed);
        if amount > limit || limit > I128_MAX {
            return Err(Error::Invalid(
                "required or existing allowance exceeds approved limit",
            ));
        }
        grants.push((
            token,
            Grant {
                amount,
                expiration: limits.expiration_ledger,
            },
        ));
    }
    placement(draft, batcher, vec![], &grants, false)
}

impl AquariusClient {
    /// Recheck the reward and read current allowances before explicit placement.
    pub fn prepare_onchain_placement(
        &self,
        draft: &LimitOrderDraft,
        limits: &AllowanceLimits,
        options: &TxOptions,
    ) -> Result<PreparedOrderTransaction, Error> {
        self.prepare_onchain_placement_with(self.network.batch(), draft, limits, options)
    }

    pub fn prepare_onchain_placement_with(
        &self,
        batcher: Contract,
        draft: &LimitOrderDraft,
        limits: &AllowanceLimits,
        options: &TxOptions,
    ) -> Result<PreparedOrderTransaction, Error> {
        draft.check(self, &options.source, PlacementMode::ContractOnChain)?;
        limits.check(draft)?;
        if self.get_limit_order_executor_reward()? != draft.order.executor_reward_xlm {
            return Err(Error::Invalid("execution reward changed"));
        }
        let mut current = BTreeMap::new();
        for (token, _) in draft.required_allowances()? {
            let view = allowance_call(draft, token);
            let value = self.read_contract(token, &view.method, view.args)?;
            let allowance = scval::as_i128(&value)
                .and_then(|a| u128::try_from(a).ok())
                .ok_or(Error::Invalid("invalid token allowance"))?;
            current.insert(token, allowance);
        }
        let operation = build_onchain_placement_operation(draft, batcher, limits, &current)?;
        self.prepare_operation(operation, options, |value| {
            scval::as_vec(value)?.is_empty().then_some(draft.id)
        })
    }
}
