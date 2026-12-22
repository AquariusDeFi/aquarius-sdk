//! Atomic allowance updates and order placement.

use super::{
    AquariusClient, Contract, Error, I128_MAX, LIMIT_ORDER_MAX_TTL_LEDGERS, LimitOrderDraft,
    PlacementMode, PreparedOrderTransaction, TxOptions, order, scval,
};
use crate::{
    batch::{BatchCall, batch_operation},
    rpc::PrepareRpc,
    xdr::{
        ContractDataDurability, LedgerEntryData, LedgerKey, LedgerKeyContractData, Operation,
        ScVal, SorobanAuthorizedInvocation,
    },
};
use std::collections::{BTreeMap, HashSet};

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

fn guard_call(guard: Contract, target: BatchCall, expected: ScVal) -> BatchCall {
    call(
        guard,
        "assert_result",
        vec![
            scval::vec(vec![]),
            target.contract.to_sc_val(),
            scval::symbol(&target.method),
            scval::vec(target.args),
            expected,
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

fn allowance_key(draft: &LimitOrderDraft, token: Contract) -> LedgerKey {
    let owner = scval::address(&draft.order.maker);
    let key = scval::vec(vec![
        scval::symbol("Allowance"),
        scval::structure(vec![
            ("from", owner),
            ("spender", draft.settlement.to_sc_val()),
        ]),
    ]);
    LedgerKey::ContractData(LedgerKeyContractData {
        contract: token.to_sc_address(),
        key,
        durability: ContractDataDurability::Temporary,
    })
}

/// Logical approval expiry and the storage entry TTL are independent.
fn read_grants(
    client: &AquariusClient,
    draft: &LimitOrderDraft,
    tokens: &[Contract],
) -> Result<(u32, Vec<Grant>), Error> {
    let invalid = || Error::Invalid("could not verify token allowance and expiration");
    let keys: Vec<_> = tokens
        .iter()
        .map(|t| scval::to_base64(&allowance_key(draft, *t)))
        .collect();
    let reply = client.rpc().get_ledger_entries(&keys)?;
    let latest = reply.latest_ledger;
    let mut grants = vec![Grant::default(); tokens.len()];
    let mut seen = HashSet::new();
    for entry in reply.entries {
        let Some(index) = keys.iter().position(|k| k == &entry.key) else {
            return Err(invalid());
        };
        if !seen.insert(index) {
            return Err(invalid());
        }
        let Some(LedgerEntryData::ContractData(data)) = order::canonical_xdr(&entry.xdr) else {
            return Err(invalid());
        };
        let key = LedgerKey::ContractData(LedgerKeyContractData {
            contract: data.contract,
            key: data.key,
            durability: data.durability,
        });
        if scval::to_base64(&key) != entry.key {
            return Err(invalid());
        }
        let ScVal::Map(Some(map)) = data.val else {
            return Err(invalid());
        };
        let [amount_field, expiration_field] = map.as_slice() else {
            return Err(invalid());
        };
        if amount_field.key != scval::symbol("amount")
            || (expiration_field.key != scval::symbol("expiration_ledger")
                && expiration_field.key != scval::symbol("live_until_ledger"))
        {
            return Err(invalid());
        }
        let amount = scval::as_i128(&amount_field.val)
            .and_then(|a| u128::try_from(a).ok())
            .ok_or_else(invalid)?;
        let ScVal::U32(expiration) = expiration_field.val else {
            return Err(invalid());
        };
        let live = entry.live_until_ledger_seq.ok_or_else(invalid)?;
        if live < latest
            || (amount > 0 && live < expiration)
            || expiration > latest.saturating_add(LIMIT_ORDER_MAX_TTL_LEDGERS)
        {
            return Err(invalid());
        }
        if expiration >= latest {
            grants[index] = Grant { amount, expiration }
        }
    }
    Ok((latest, grants))
}

/// Wallet placement adds the order's budget to existing approvals. Read storage
/// to avoid shortening other orders' allowances. Pin the reads in the same batch.
pub(super) fn prepare_guarded(
    client: &AquariusClient,
    batcher: Contract,
    guard: Contract,
    draft: &LimitOrderDraft,
    options: &TxOptions,
) -> Result<PreparedOrderTransaction, Error> {
    draft.check(client, &options.source, PlacementMode::ContractOnChain)?;
    let required = draft.required_allowances()?;
    let tokens: Vec<_> = required.iter().map(|(token, _)| *token).collect();
    let views: Vec<_> = tokens
        .iter()
        .map(|token| allowance_call(draft, *token))
        .collect();
    let allowances = client.read_batch_with(batcher, &views)?;
    let (ledger, previous) = read_grants(client, draft, &tokens)?;
    let settings = client.settlement_config()?;
    let expiration = draft.order.expires_at_ledger;
    let reward = draft.order.executor_reward_xlm;
    if settings.executor_reward_xlm != reward
        || expiration < ledger
        || expiration
            > ledger.saturating_add(settings.max_order_ttl.min(LIMIT_ORDER_MAX_TTL_LEDGERS))
    {
        return Err(Error::Invalid("execution reward or ledger window changed"));
    }
    let mut guards = vec![
        guard_call(
            guard,
            call(draft.settlement, "get_executor_reward", vec![]),
            scval::u128_val(reward),
        ),
        guard_call(
            guard,
            call(
                draft.settlement,
                "get_order_state",
                vec![scval::address(&draft.order.maker), scval::bytes(&draft.id)],
            ),
            ScVal::Void,
        ),
    ];
    let mut grants = Vec::new();
    for (index, (token, needed)) in required.iter().enumerate() {
        let old = previous[index];
        let value = allowances
            .get(index)
            .ok_or(Error::Invalid("missing allowance"))?;
        if scval::as_i128(value) != Some(old.amount as i128) {
            return Err(Error::Invalid("token allowance changed"));
        }
        guards.push(guard_call(guard, views[index].clone(), value.clone()));
        let amount = old
            .amount
            .checked_add(*needed)
            .filter(|a| *a <= I128_MAX)
            .ok_or(Error::Invalid("total token allowance exceeds i128"))?;
        grants.push((
            *token,
            Grant {
                amount,
                expiration: old.expiration.max(expiration),
            },
        ));
    }
    let count = guards.len() + grants.len() + 1 + usize::from(draft.trust);
    let operation = placement(draft, batcher, guards, &grants, true)?;
    let prepared = client.prepare_operation(operation, options, |value| {
        (scval::as_vec(value)?.len() == count).then_some(draft.id)
    })?;
    let (current, refreshed) = read_grants(client, draft, &tokens)?;
    if current < ledger || refreshed != previous {
        return Err(Error::Invalid("token allowances changed after simulation"));
    }
    Ok(prepared)
}
