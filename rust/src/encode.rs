//! Plans as the router and the limit order settlement take them.
//!
//! The router names a hop's pool by its full token set and its index in that set's pool
//! map, and takes `swap_chained` a chain of `(Vec<Address>, BytesN<32>, Address)` hops and
//! `swap_split` stages of `(chain, share)` parts, every tuple as a vector. The settlement's
//! `fill` takes a `Route`: `Split`, stages of `RoutePart { hops, share_bps }` whose hops are
//! `RouteHop { pool_index, pool_tokens, token_out }`, or `Chained`, the hops of one chain.

use std::fmt;

use stellar_xdr::{ScBytes, ScMap, ScMapEntry, ScVal};

use crate::{
    Contract,
    quote::{Hop, Plan, PlanPart},
    scval::{symbol, vec as vec_val},
};

/// A plan the router cannot take as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeError(pub String);

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EncodeError {}

fn bytes(index: &[u8; 32]) -> ScVal {
    ScVal::Bytes(ScBytes(
        index
            .to_vec()
            .try_into()
            .expect("32 bytes fit a bytes value"),
    ))
}

fn field(name: &str, val: ScVal) -> ScMapEntry {
    ScMapEntry {
        key: symbol(name),
        val,
    }
}

/// A `#[contracttype]` struct: a map whose fields are in the order of their names.
fn map(fields: Vec<ScMapEntry>) -> ScVal {
    ScVal::Map(Some(ScMap(
        fields.try_into().expect("a struct's fields fit a map"),
    )))
}

pub(crate) fn settlement_hop(tokens: &[Contract], index: &[u8; 32], output: Contract) -> ScVal {
    map(vec![
        field("pool_index", bytes(index)),
        field(
            "pool_tokens",
            vec_val(tokens.iter().map(Contract::to_sc_val).collect()),
        ),
        field("token_out", output.to_sc_val()),
    ])
}

impl Hop {
    fn index(&self) -> Result<&[u8; 32], EncodeError> {
        self.pool_index.as_ref().ok_or_else(|| {
            EncodeError(format!(
                "the router does not list pool {}, so no hop can name it",
                self.pool
            ))
        })
    }

    fn tokens(&self) -> ScVal {
        vec_val(
            self.pool_tokens
                .iter()
                .map(|token| token.to_sc_val())
                .collect(),
        )
    }

    /// The router's `(Vec<Address>, BytesN<32>, Address)` for this hop.
    pub fn router_hop(&self) -> Result<ScVal, EncodeError> {
        Ok(vec_val(vec![
            self.tokens(),
            bytes(self.index()?),
            self.token_out.to_sc_val(),
        ]))
    }

    /// The settlement's `RouteHop { pool_index, pool_tokens, token_out }`.
    pub fn route_hop(&self) -> Result<ScVal, EncodeError> {
        Ok(settlement_hop(
            &self.pool_tokens,
            self.index()?,
            self.token_out,
        ))
    }
}

fn chain(part: &PlanPart) -> Result<ScVal, EncodeError> {
    Ok(vec_val(
        part.hops
            .iter()
            .map(Hop::router_hop)
            .collect::<Result<_, _>>()?,
    ))
}

impl Plan {
    fn only_part(&self) -> Result<&PlanPart, EncodeError> {
        match self.stages.as_slice() {
            [stage] => match stage.as_slice() {
                [part] => Ok(part),
                _ => Err(EncodeError("a chain is one part of one stage".into())),
            },
            _ => Err(EncodeError("a chain is one part of one stage".into())),
        }
    }

    /// The `swaps_chain` argument of the router's `swap_chained`, for a plan of one part.
    pub fn swaps_chain(&self) -> Result<ScVal, EncodeError> {
        chain(self.only_part()?)
    }

    /// The `stages` argument of the router's `swap_split`: every part pairs its chain with
    /// its share.
    pub fn split_stages(&self) -> Result<ScVal, EncodeError> {
        let mut stages = Vec::with_capacity(self.stages.len());
        for parts in &self.stages {
            let mut encoded = Vec::with_capacity(parts.len());
            for part in parts {
                encoded.push(vec_val(vec![chain(part)?, ScVal::U32(part.share)]));
            }
            stages.push(vec_val(encoded));
        }
        Ok(vec_val(stages))
    }

    /// The settlement's `Route::Split` of the plan.
    pub fn split_route(&self) -> Result<ScVal, EncodeError> {
        let mut stages = Vec::with_capacity(self.stages.len());
        for parts in &self.stages {
            let mut encoded = Vec::with_capacity(parts.len());
            for part in parts {
                let hops = part
                    .hops
                    .iter()
                    .map(Hop::route_hop)
                    .collect::<Result<_, _>>()?;
                encoded.push(map(vec![
                    field("hops", vec_val(hops)),
                    field("share_bps", ScVal::U32(part.share)),
                ]));
            }
            stages.push(vec_val(encoded));
        }
        Ok(vec_val(vec![symbol("Split"), vec_val(stages)]))
    }

    /// A legacy settlement takes a vector of hops for a single chain.
    pub fn legacy_route(&self) -> Result<ScVal, EncodeError> {
        let hops = self
            .only_part()?
            .hops
            .iter()
            .map(Hop::route_hop)
            .collect::<Result<_, _>>()?;
        Ok(vec_val(hops))
    }

    /// The settlement's `Route::Chained`, for a plan of one part.
    pub fn chained_route(&self) -> Result<ScVal, EncodeError> {
        Ok(vec_val(vec![symbol("Chained"), self.legacy_route()?]))
    }
}
