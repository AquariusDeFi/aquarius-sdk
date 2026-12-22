//! Route plans with raw token amounts.

use crate::Contract;
use std::sync::Arc;

/// Shares of a stage's input are in basis points of this.
pub const SHARE_DENOMINATOR: u32 = 10_000;

/// One swap of a route: `token_in` for `token_out` through `pool`, which the router names
/// by its token set and its index in that set's pool map.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hop {
    pub pool: Contract,
    /// The pool's full token set, in the router's order.
    pub pool_tokens: Arc<[Contract]>,
    /// The router needs this index to select a pool for its token set.
    /// Plans with missing indices are rejected during validation.
    pub pool_index: Option<[u8; 32]>,
    pub token_in: Contract,
    pub token_out: Contract,
}

/// One part of a stage: a chain of hops that gets `share` of the stage's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPart {
    /// Basis points of the stage's input; the last part takes the remainder.
    pub share: u32,
    pub hops: Vec<Hop>,
    pub amount_in: u128,
    pub amount_out: u128,
}

/// A route as the router's `swap_split` executes it: stages in order, each splitting its
/// input among its parts by share, every part a chain of hops, with the amounts the router
/// computes for them. A plan of one stage with one part is a chain, which the settlement
/// can also take as `swap_chained`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub token_in: Contract,
    pub token_out: Contract,
    pub amount_in: u128,
    pub amount_out: u128,
    pub stages: Vec<Vec<PlanPart>>,
}

impl Plan {
    /// The plan of one swap through one pool.
    pub fn direct(hop: Hop, amount_in: u128, amount_out: u128) -> Self {
        Self {
            token_in: hop.token_in,
            token_out: hop.token_out,
            amount_in,
            amount_out,
            stages: vec![vec![PlanPart {
                share: SHARE_DENOMINATOR,
                hops: vec![hop],
                amount_in,
                amount_out,
            }]],
        }
    }

    pub fn parts(&self) -> impl Iterator<Item = &PlanPart> {
        self.stages.iter().flatten()
    }

    pub fn hops(&self) -> impl Iterator<Item = &Hop> {
        self.parts().flat_map(|part| &part.hops)
    }

    /// Whether the plan is one chain, a single stage with a single part.
    pub fn is_chain(&self) -> bool {
        self.stages.len() == 1 && self.stages[0].len() == 1
    }
}
