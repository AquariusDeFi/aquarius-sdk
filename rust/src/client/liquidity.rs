//! Liquidity pools and positions. Reads use the router, pool contracts and
//! indexer. A prepared write carries a typed simulation preview and fixed
//! source-account authorization.
//!
//! ```no_run
//! use aquarius_sdk::{AquariusClient, Error, TxOptions, liquidity::{DepositAmounts, PoolType}};
//!
//! fn preview(client: &AquariusClient, options: &TxOptions) -> Result<(), Error> {
//!     let xlm = client.network().native();
//!     let aqua = client.network().reward_token();
//!     let pools = client.liquidity_pools_for_pair(xlm, aqua)?;
//!     for pool in pools.iter().filter(|p| p.kind() == PoolType::Volatile) {
//!         let reviewed = [(xlm, 10_000_000), (aqua, 20_000_000)];
//!         let deposit = pool.prepare_deposit(DepositAmounts::ByToken(&reviewed), 100, options)?;
//!         println!("{} shares estimated on {}", deposit.preview().shares, pool.address());
//!     }
//!     Ok(())
//! }
//! ```
//!
//! The estimate covers the simulated ledger. After [AquariusClient::execute],
//! decode the confirmed return value with [DepositResult::decode] or
//! [WithdrawResult::decode] for actual amounts.

mod concentrated;
mod create;
mod rewards;
mod ticks;
mod withdraw;

pub use concentrated::*;
pub use create::*;
pub use rewards::*;
pub use ticks::*;
pub use withdraw::*;

use super::{AquariusClient, Error, Quote};
use crate::{
    Contract, Hop, Receipt, Signer, SwapRequest, TxOptions,
    address::{parse_address, parse_hash},
    batch::{BatchCall, batch_operation},
    network::address_strkey,
    order::invocation,
    prepare::Prepared,
    route::allocation,
    scval::{self, as_i128, as_u128, as_vec, field, i128_val, u128_val},
    tx,
};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::OnceLock, time::Duration};
use stellar_xdr::{ScAddress, ScVal, SorobanAuthorizedInvocation};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PoolType {
    Volatile,
    Stable,
    Concentrated,
}

impl PoolType {
    fn parse(name: &str) -> Result<Self, Error> {
        match name {
            "constant_product" | "volatile" => Ok(Self::Volatile),
            "stable" => Ok(Self::Stable),
            "concentrated" => Ok(Self::Concentrated),
            _ => Err(Error::Invalid("unknown pool type")),
        }
    }
}

/// Sort by the binary contract IDs, independent of their displayed addresses.
pub fn sort_token_ids(tokens: &[Contract]) -> Vec<Contract> {
    let mut sorted = tokens.to_vec();
    sorted.sort_unstable();
    sorted
}

fn valid_tokens(kind: PoolType, tokens: &[Contract]) -> Result<(), Error> {
    if tokens.len() < 2
        || (kind != PoolType::Stable && tokens.len() != 2)
        || !tokens.windows(2).all(|p| p[0] < p[1])
    {
        return Err(Error::Invalid(
            "invalid pool size, order or duplicate tokens",
        ));
    }
    Ok(())
}

/// A pool bound to its client and network. Amount vectors follow tokens().
#[derive(Clone, Debug)]
pub struct Pool<'a> {
    client: &'a AquariusClient,
    address: Contract,
    index: [u8; 32],
    kind: PoolType,
    fee_bps: u32,
    tokens: Vec<Contract>,
    labels: Vec<String>,
    share_token: OnceLock<Contract>,
    tick_spacing: OnceLock<i32>,
}

#[derive(Clone, Debug)]
pub struct Position<'a> {
    pub pool: Pool<'a>,
    pub shares: u128,
}

/// Positional amounts are in contract ID byte order. With named amounts,
/// absent tokens receive zero and duplicate or foreign tokens are errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepositAmounts<'a> {
    Sorted(&'a [u128]),
    ByToken(&'a [(Contract, u128)]),
}

impl DepositAmounts<'_> {
    pub fn resolve(self, tokens: &[Contract]) -> Result<Vec<u128>, Error> {
        let amounts = match self {
            Self::Sorted(values) if values.len() == tokens.len() => values.to_vec(),
            Self::Sorted(_) => return Err(Error::Invalid("expected one amount per pool token")),
            Self::ByToken(values) => {
                let mut mapped = vec![None; tokens.len()];
                for &(token, amount) in values {
                    let i = tokens
                        .iter()
                        .position(|t| *t == token)
                        .ok_or(Error::Invalid("token is not in this pool"))?;
                    if mapped[i].replace(amount).is_some() {
                        return Err(Error::Invalid("duplicate token amount"));
                    }
                }
                mapped.into_iter().map(Option::unwrap_or_default).collect()
            }
        };
        if amounts.iter().any(|&a| a > i128::MAX as u128) {
            return Err(Error::Invalid("token amount exceeds i128"));
        }
        Ok(amounts)
    }
}

/// The base units used and share tokens minted by a pool deposit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositResult {
    pub amounts: Vec<u128>,
    pub shares: u128,
}
impl DepositResult {
    /// Decode the simulated or confirmed contract return value.
    pub fn decode(value: &ScVal, token_count: usize) -> Option<Self> {
        let [used, shares] = as_vec(value)? else {
            return None;
        };
        Some(Self {
            amounts: amounts_from(used, token_count)?,
            shares: as_u128(shares)?,
        })
    }
}

fn contract(value: &ScVal) -> Option<Contract> {
    if let ScVal::Address(address) = value {
        Contract::from_sc_address(address)
    } else {
        None
    }
}

fn owner(options: &TxOptions) -> ScVal {
    scval::address(&tx::account(&options.source))
}
fn user(address: &str) -> Result<ScVal, Error> {
    Ok(scval::address(&parse_address(address)?))
}
fn tokens_val(tokens: &[Contract]) -> ScVal {
    scval::vec(tokens.iter().map(Contract::to_sc_val).collect())
}
fn amounts_val(amounts: &[u128]) -> ScVal {
    scval::vec(amounts.iter().map(|&a| u128_val(a)).collect())
}
fn amounts_from(value: &ScVal, count: usize) -> Option<Vec<u128>> {
    let v = as_vec(value)?;
    if v.len() != count {
        return None;
    }
    v.iter().map(as_u128).collect()
}
fn transfer(
    token: Contract,
    from: &ScVal,
    to: ScVal,
    amount: u128,
) -> Result<SorobanAuthorizedInvocation, Error> {
    let amount = i128::try_from(amount).map_err(|_| Error::Invalid("transfer exceeds i128"))?;
    Ok(invocation(
        &token.to_sc_address(),
        "transfer",
        vec![from.clone(), to, i128_val(amount)],
        vec![],
    ))
}
fn retained(bps: u32) -> Result<u32, Error> {
    10_000u32
        .checked_sub(bps)
        .filter(|&n| n > 0)
        .ok_or(Error::Invalid("slippage must be below 10,000 bps"))
}
fn batch_call(contract: Contract, method: &str, args: Vec<ScVal>) -> BatchCall {
    BatchCall {
        contract,
        method: method.into(),
        args,
    }
}

#[derive(Deserialize)]
struct IndexedPool {
    address: String,
    index: String,
    tokens_addresses: Vec<String>,
    #[serde(default)]
    tokens_str: Vec<String>,
    pool_type: String,
    fee: String,
}

impl IndexedPool {
    fn parse<'a>(row: &Value, client: &'a AquariusClient) -> Result<Pool<'a>, Error> {
        let raw: Self = serde_json::from_value(row.clone())
            .map_err(|_| Error::Invalid("invalid indexed pool"))?;
        let tokens = raw
            .tokens_addresses
            .iter()
            .map(|t| t.parse())
            .collect::<Result<Vec<_>, _>>()?;
        let fee = raw
            .fee
            .parse::<f64>()
            .ok()
            .filter(|n| (0.0..=1.0).contains(n))
            .ok_or(Error::Invalid("invalid pool fee"))?;
        let mut pool = Pool::new(
            client,
            raw.address.parse()?,
            parse_hash(&raw.index).ok_or(Error::Invalid("invalid indexed pool hash"))?,
            PoolType::parse(&raw.pool_type)?,
            (fee * 10_000.0).round() as u32,
            tokens,
        )?;
        pool.labels = raw.tokens_str;
        Ok(pool)
    }
}

impl AquariusClient {
    fn indexed_pools(&self, addresses: &[Contract]) -> Result<BTreeMap<Contract, Pool<'_>>, Error> {
        let mut pools = BTreeMap::new();
        for row in &self.api().pools_by_addresses(addresses)? {
            let pool = IndexedPool::parse(row, self)?;
            if !addresses.contains(&pool.address) || pools.insert(pool.address, pool).is_some() {
                return Err(Error::Invalid("unexpected or repeated pool"));
            }
        }
        Ok(pools)
    }

    /// Resolve a pool by address. Supply the pair to include unindexed pools.
    pub fn pool_by_address(
        &self,
        address: Contract,
        pair: Option<[Contract; 2]>,
    ) -> Result<Pool<'_>, Error> {
        let pool = match pair {
            Some([sell, buy]) => self
                .liquidity_pools_for_pair(sell, buy)?
                .into_iter()
                .find(|p| p.address == address),
            None => self.indexed_pools(&[address])?.remove(&address),
        };
        pool.ok_or(Error::Invalid("pool not found"))
    }

    /// Discover on-chain pools and attach labels where available. New pools
    /// use get_info until the indexer has recorded them.
    pub fn liquidity_pools_for_pair(
        &self,
        sell: Contract,
        buy: Contract,
    ) -> Result<Vec<Pool<'_>>, Error> {
        let hops = self.pools_for_pair(sell, buy)?;
        let addresses = hops.iter().map(|p| p.pool).collect::<Vec<_>>();
        let mut indexed = self.indexed_pools(&addresses)?;
        let mut pools = Vec::with_capacity(hops.len());
        for hop in hops {
            let index = hop.pool_index.ok_or(Error::Invalid("missing pool index"))?;
            let pool = if let Some(pool) = indexed.remove(&hop.pool) {
                if pool.index != index || pool.tokens != hop.pool_tokens.as_ref() {
                    return Err(Error::Invalid("indexer disagrees with router"));
                }
                pool
            } else {
                let info = self.read_contract(
                    self.network.router(),
                    "get_info",
                    vec![tokens_val(&hop.pool_tokens), scval::bytes(&index)],
                )?;
                let (Some(ScVal::Symbol(kind)), Some(ScVal::U32(fee))) =
                    (field(&info, "pool_type"), field(&info, "fee"))
                else {
                    return Err(Error::Invalid("invalid router pool information"));
                };
                let name = std::str::from_utf8(kind.0.as_slice())
                    .map_err(|_| Error::Invalid("invalid pool type"))?;
                Pool::new(
                    self,
                    hop.pool,
                    index,
                    PoolType::parse(name)?,
                    *fee,
                    hop.pool_tokens.to_vec(),
                )?
            };
            pools.push(pool);
        }
        pools.sort_by_key(|pool| (pool.kind, pool.fee_bps));
        Ok(pools)
    }

    /// The indexer supplies candidate pools. Each share balance comes from RPC.
    pub fn positions(&self, holder: &str) -> Result<Vec<Position<'_>>, Error> {
        let mut positions = Vec::new();
        for row in &self.api().user_pools(holder)? {
            let pool = IndexedPool::parse(row, self)?;
            let shares = pool.share_balance(holder)?;
            if shares > 0 {
                positions.push(Position { pool, shares })
            }
        }
        Ok(positions)
    }
}

impl<'a> Pool<'a> {
    /// Bind a known pool and its sorted token set to this client.
    pub fn new(
        client: &'a AquariusClient,
        address: Contract,
        index: [u8; 32],
        kind: PoolType,
        fee_bps: u32,
        tokens: Vec<Contract>,
    ) -> Result<Self, Error> {
        valid_tokens(kind, &tokens)?;
        Ok(Self {
            client,
            address,
            index,
            kind,
            fee_bps,
            tokens,
            labels: vec![],
            share_token: OnceLock::new(),
            tick_spacing: OnceLock::new(),
        })
    }
    pub fn address(&self) -> Contract {
        self.address
    }
    pub fn index(&self) -> [u8; 32] {
        self.index
    }
    pub fn kind(&self) -> PoolType {
        self.kind
    }
    pub fn fee_bps(&self) -> u32 {
        self.fee_bps
    }
    pub fn tokens(&self) -> &[Contract] {
        &self.tokens
    }
    pub fn token_labels(&self) -> &[String] {
        &self.labels
    }
    fn router(&self) -> Contract {
        self.client.network.router()
    }
    fn base_args(&self) -> Vec<ScVal> {
        vec![tokens_val(&self.tokens), scval::bytes(&self.index)]
    }
    fn user_args(&self, user: ScVal) -> Vec<ScVal> {
        let mut args = vec![user];
        args.extend(self.base_args());
        args
    }
    fn require(&self, kind: PoolType) -> Result<(), Error> {
        if self.kind == kind {
            Ok(())
        } else {
            Err(Error::Invalid("operation unavailable for this pool type"))
        }
    }
    fn transfers(
        &self,
        user: &ScVal,
        amounts: &[u128],
    ) -> Result<Vec<SorobanAuthorizedInvocation>, Error> {
        self.tokens
            .iter()
            .zip(amounts)
            .filter(|&(_, a)| *a > 0 || self.kind == PoolType::Volatile)
            .map(|(&token, &a)| transfer(token, user, self.address.to_sc_val(), a))
            .collect()
    }
    fn read(&self, method: &str, args: Vec<ScVal>) -> Result<ScVal, Error> {
        self.client.read_contract(self.address, method, args)
    }
    fn prepare<T>(
        &self,
        method: &str,
        args: Vec<ScVal>,
        children: Vec<SorobanAuthorizedInvocation>,
        options: &TxOptions,
        validate: impl FnOnce(&ScVal) -> Option<T>,
    ) -> Result<Prepared<T>, Error> {
        let op = tx::source_invocation(self.address, method, args, children)?;
        self.client.prepare_operation(op, options, validate)
    }

    pub fn reserves(&self) -> Result<Vec<u128>, Error> {
        let value = self
            .client
            .read_contract(self.router(), "get_reserves", self.base_args())?;
        amounts_from(&value, self.tokens.len()).ok_or(Error::Invalid("invalid pool reserves"))
    }
    pub fn total_shares(&self) -> Result<u128, Error> {
        let value =
            self.client
                .read_contract(self.router(), "get_total_shares", self.base_args())?;
        as_u128(&value).ok_or(Error::Invalid("invalid total shares"))
    }
    pub fn share_token(&self) -> Result<Contract, Error> {
        if let Some(token) = self.share_token.get() {
            return Ok(*token);
        }
        let value = self
            .client
            .read_contract(self.router(), "share_id", self.base_args())?;
        let token = contract(&value).ok_or(Error::Invalid("invalid share token address"))?;
        Ok(*self.share_token.get_or_init(|| token))
    }
    /// Concentrated pools track raw liquidity directly. Fungible pools
    /// return the balance of their separate share token.
    pub fn share_balance(&self, holder: &str) -> Result<u128, Error> {
        let holder = user(holder)?;
        if self.kind == PoolType::Concentrated {
            return as_u128(&self.read("get_user_shares", vec![holder])?)
                .ok_or(Error::Invalid("invalid pool liquidity"));
        }
        let value = self
            .client
            .read_contract(self.share_token()?, "balance", vec![holder])?;
        as_i128(&value)
            .and_then(|n| u128::try_from(n).ok())
            .ok_or(Error::Invalid("invalid share balance"))
    }

    /// Select a swap direction in this pool.
    pub fn hop(&self, sell: Contract, buy: Contract) -> Result<Hop, Error> {
        if sell == buy || !self.tokens.contains(&sell) || !self.tokens.contains(&buy) {
            return Err(Error::Invalid("expected distinct tokens in this pool"));
        }
        Ok(Hop {
            pool: self.address,
            pool_tokens: self.tokens.clone().into(),
            pool_index: Some(self.index),
            token_in: sell,
            token_out: buy,
        })
    }

    /// Request a single-pool estimate on the router.
    pub fn quote(
        &self,
        sell: Contract,
        buy: Contract,
        amount_in: u128,
        slippage_bps: u32,
    ) -> Result<Quote, Error> {
        self.client
            .quote_pool(&self.hop(sell, buy)?, amount_in, slippage_bps)
    }

    /// Execute an exact-input swap in this pool, with the supplied signer.
    pub fn swap(
        &self,
        request: &SwapRequest,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Receipt, Error> {
        let network = self.client.network;
        let hop = self.hop(
            request.sell.contract_id(network)?,
            request.buy.contract_id(network)?,
        )?;
        self.client.swap_pool(&hop, request, signer, timeout)
    }

    /// Simulate a router deposit, apply the minimum shares guard, then
    /// enforce the complete authorization including token transfers.
    pub fn prepare_deposit(
        &self,
        amounts: DepositAmounts<'_>,
        slippage_bps: u32,
        options: &TxOptions,
    ) -> Result<Prepared<DepositResult>, Error> {
        if self.kind == PoolType::Concentrated {
            return Err(Error::Invalid("use a range deposit for concentrated pools"));
        }
        let keep = retained(slippage_bps)?;
        let desired = amounts.resolve(&self.tokens)?;
        let user = owner(options);
        let mut args = self.user_args(user.clone());
        args.extend([amounts_val(&desired), u128_val(0)]);
        let estimate = self
            .client
            .read_contract(self.router(), "deposit", args.clone())?;
        let estimate = DepositResult::decode(&estimate, self.tokens.len())
            .ok_or(Error::Invalid("invalid deposit estimate"))?;
        let minimum = allocation(estimate.shares, keep);
        let guard = u128_val(minimum);
        args.pop();
        args.push(guard.clone());
        let children = self.transfers(&user, &desired)?;
        let deposit = invocation(
            &self.address.to_sc_address(),
            "deposit",
            vec![user, amounts_val(&desired), guard],
            children,
        );
        let op = tx::source_invocation(self.router(), "deposit", args, vec![deposit])?;
        self.client.prepare_operation(op, options, |value| {
            DepositResult::decode(value, self.tokens.len()).filter(|r| {
                r.shares >= minimum
                    && r.amounts
                        .iter()
                        .zip(&desired)
                        .all(|(used, max)| used <= max)
            })
        })
    }
}
