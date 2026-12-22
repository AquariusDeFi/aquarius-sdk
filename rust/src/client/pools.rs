//! Pool discovery and estimates come from the router. Labels come from the API.
use super::{AquariusClient, Error, Quote, check_request, token_amount};
use crate::{Amount, Contract, Hop, Plan, SwapKind, path, scval, swap, tx};
use std::collections::HashSet;
use stellar_xdr::ScVal;

/// Display data only. Keep the router's pool index and token order for execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolMetadata {
    pub address: Contract,
    pub pool_type: String,
    /// Decimal fee fraction as returned by the indexer.
    pub fee: String,
}

impl AquariusClient {
    /// Discover two-token pools with get_pools. Hops preserve the requested direction.
    pub fn pools_for_pair(&self, sell: Contract, buy: Contract) -> Result<Vec<Hop>, Error> {
        if sell == buy {
            return Err(Error::Invalid("tokens must differ"));
        }
        let mut tokens = [sell, buy];
        tokens.sort();
        let args = vec![scval::vec(tokens.iter().map(Contract::to_sc_val).collect())];
        let op = tx::invocation(self.network.router(), "get_pools", args, vec![]);
        let ScVal::Map(Some(entries)) = self.read_router(op)? else {
            return Err(Error::Invalid("invalid pool map"));
        };
        let mut pools = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries.iter() {
            let (ScVal::Bytes(index), ScVal::Address(address)) = (&entry.key, &entry.val) else {
                return Err(Error::Invalid("invalid pool map entry"));
            };
            let pool_index = index
                .as_slice()
                .try_into()
                .map_err(|_| Error::Invalid("invalid pool index"))?;
            let pool =
                Contract::from_sc_address(address).ok_or(Error::Invalid("invalid pool address"))?;
            if !seen.insert(pool_index) {
                return Err(Error::Invalid("duplicate pool index"));
            }
            pools.push(Hop {
                pool,
                pool_index: Some(pool_index),
                pool_tokens: tokens.into(),
                token_in: sell,
                token_out: buy,
            });
        }
        Ok(pools)
    }

    /// Fetch indexed labels for the requested addresses. Some pools may not be indexed yet.
    pub fn pools_by_addresses(&self, addresses: &[Contract]) -> Result<Vec<PoolMetadata>, Error> {
        let rows = self.api().pools_by_addresses(addresses)?;
        let mut requested: HashSet<_> = addresses.iter().copied().collect();
        rows.iter()
            .map(|row| {
                let text = |key: &str| {
                    row[key]
                        .as_str()
                        .ok_or(Error::Invalid("invalid pool metadata"))
                };
                let address = text("address")?
                    .parse()
                    .map_err(|_| Error::Invalid("invalid pool address"))?;
                if !requested.remove(&address) {
                    return Err(Error::Invalid("unexpected or repeated pool"));
                }
                Ok(PoolMetadata {
                    address,
                    pool_type: text("pool_type")?.to_owned(),
                    fee: text("fee")?.to_owned(),
                })
            })
            .collect()
    }

    /// Ask the router to estimate one chosen pool, without a path API call.
    pub fn quote_pool(
        &self,
        hop: &Hop,
        amount_in: u128,
        slippage_bps: u32,
    ) -> Result<Quote, Error> {
        check_request(hop.token_in, hop.token_out, amount_in, slippage_bps)?;
        let op = swap::estimate_swap_operation(self.network.router(), hop, amount_in)?;
        let amount_out =
            token_amount(&self.read_router(op)?).ok_or(Error::Invalid("invalid pool estimate"))?;
        let plan = Plan::direct(hop.clone(), amount_in, amount_out);
        let guard = path::guard(Amount::ExactIn(amount_in), &plan, slippage_bps)?;
        Ok(Quote {
            network: self.network,
            plan,
            kind: SwapKind::Pool,
            guard,
        })
    }
}
