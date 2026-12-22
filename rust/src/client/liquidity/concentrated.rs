//! Range position reads and guarded direct pool operations.
use super::*;
use num_bigint::BigUint;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot0 {
    pub sqrt_price_x96: BigUint,
    pub tick: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConcentratedPosition {
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: u128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PositionRangeStatus {
    pub status: RangeStatus,
    pub current_tick: i32,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub ticks_from_lower: i32,
    pub ticks_to_upper: i32,
}
impl PositionRangeStatus {
    pub fn in_range(&self) -> bool {
        self.status == RangeStatus::InRange
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionValue {
    pub total: Vec<u128>,
    pub fees: Vec<u128>,
    pub principal: Vec<u128>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcentratedDepositResult {
    pub amounts: Vec<u128>,
    pub liquidity: u128,
}
impl ConcentratedDepositResult {
    pub fn decode(value: &ScVal) -> Option<Self> {
        let result = DepositResult::decode(value, 2)?;
        Some(Self {
            amounts: result.amounts,
            liquidity: result.shares,
        })
    }
}

#[derive(Clone, Debug)]
pub struct ConcentratedDepositEstimate<'a> {
    pool: Pool<'a>,
    range: [i32; 2],
    desired: Vec<u128>,
    estimate: ConcentratedDepositResult,
}

impl ConcentratedDepositEstimate<'_> {
    pub fn range(&self) -> [i32; 2] {
        self.range
    }
    pub fn desired(&self) -> &[u128] {
        &self.desired
    }
    pub fn estimate(&self) -> &ConcentratedDepositResult {
        &self.estimate
    }

    /// Apply the stricter of the requested minimum and the slippage guard.
    pub fn prepare(
        &self,
        slippage_bps: u32,
        minimum_liquidity: u128,
        options: &TxOptions,
    ) -> Result<Prepared<ConcentratedDepositResult>, Error> {
        let minimum =
            minimum_liquidity.max(allocation(self.estimate.liquidity, retained(slippage_bps)?));
        let user = owner(options);
        let children = self.pool.transfers(&user, &self.desired)?;
        let mut args = range_args(user, self.range)?;
        args.extend([amounts_val(&self.desired), u128_val(minimum)]);
        self.pool
            .prepare("deposit_position", args, children, options, |value| {
                ConcentratedDepositResult::decode(value).filter(|r| {
                    r.liquidity >= minimum
                        && r.amounts
                            .iter()
                            .zip(&self.desired)
                            .all(|(used, max)| used <= max)
                })
            })
    }
}

/// A range withdrawal returns the principal plus accrued fees.
pub type ConcentratedWithdrawResult = WithdrawResult;
pub type ClaimFeesResult = WithdrawResult;

fn tick(value: &ScVal) -> Result<i32, Error> {
    match value {
        ScVal::I32(n) if (MIN_TICK..=MAX_TICK).contains(n) => Ok(*n),
        _ => Err(Error::Invalid("invalid tick")),
    }
}

fn tick_field(value: &ScVal, key: &str) -> Result<i32, Error> {
    tick(field(value, key).ok_or(Error::Invalid("missing tick"))?)
}

fn check_range([lo, hi]: [i32; 2]) -> Result<(), Error> {
    if lo < MIN_TICK || hi > MAX_TICK || lo >= hi {
        return Err(Error::Invalid("invalid tick range"));
    }
    Ok(())
}

pub(super) fn range_args(owner: ScVal, range: [i32; 2]) -> Result<Vec<ScVal>, Error> {
    check_range(range)?;
    Ok(vec![owner, ScVal::I32(range[0]), ScVal::I32(range[1])])
}

impl<'a> Pool<'a> {
    fn concentrated(&self, method: &str, args: Vec<ScVal>) -> Result<ScVal, Error> {
        self.require(PoolType::Concentrated)?;
        self.read(method, args)
    }

    pub fn tick_spacing(&self) -> Result<i32, Error> {
        if let Some(spacing) = self.tick_spacing.get() {
            return Ok(*spacing);
        }
        match self.concentrated("get_tick_spacing", vec![])? {
            ScVal::I32(n) if n > 0 => Ok(*self.tick_spacing.get_or_init(|| n)),
            _ => Err(Error::Invalid("invalid tick spacing")),
        }
    }

    pub fn slot0(&self) -> Result<Slot0, Error> {
        let result = self.concentrated("get_slot0", vec![])?;
        let tick = tick_field(&result, "tick")?;
        let Some(ScVal::U256(x)) = field(&result, "sqrt_price_x96") else {
            return Err(Error::Invalid("invalid sqrt price"));
        };
        let sqrt_price_x96 = [x.hi_hi, x.hi_lo, x.lo_hi, x.lo_lo]
            .into_iter()
            .fold(BigUint::default(), |acc, word| (acc << 64usize) + word);
        Ok(Slot0 {
            sqrt_price_x96,
            tick,
        })
    }
    pub fn current_tick(&self) -> Result<i32, Error> {
        Ok(self.slot0()?.tick)
    }
    pub fn position_range_status(&self, range: [i32; 2]) -> Result<PositionRangeStatus, Error> {
        check_range(range)?;
        let [tick_lower, tick_upper] = range;
        let current_tick = self.current_tick()?;
        let status = range_status(current_tick, tick_lower, tick_upper)?;
        Ok(PositionRangeStatus {
            status,
            current_tick,
            tick_lower,
            tick_upper,
            ticks_from_lower: current_tick - tick_lower,
            ticks_to_upper: tick_upper - current_tick,
        })
    }

    pub fn position_ranges(&self, holder: &str) -> Result<Vec<[i32; 2]>, Error> {
        let result = self.concentrated("get_user_position_snapshot", vec![user(holder)?])?;
        let Some(raw) = field(&result, "ranges") else {
            if matches!(result, ScVal::Map(Some(_))) {
                return Ok(vec![]);
            }
            return Err(Error::Invalid("invalid position snapshot"));
        };
        as_vec(raw)
            .ok_or(Error::Invalid("invalid position ranges"))?
            .iter()
            .map(|pos| {
                let range = [
                    tick_field(pos, "tick_lower")?,
                    tick_field(pos, "tick_upper")?,
                ];
                check_range(range)?;
                Ok(range)
            })
            .collect()
    }
    pub fn position(&self, holder: &str, range: [i32; 2]) -> Result<ConcentratedPosition, Error> {
        let result = self.concentrated("get_position", range_args(user(holder)?, range)?)?;
        let liquidity = field(&result, "liquidity")
            .or_else(|| field(&result, "L"))
            .and_then(as_u128)
            .ok_or(Error::Invalid("invalid position"))?;
        Ok(ConcentratedPosition {
            tick_lower: range[0],
            tick_upper: range[1],
            liquidity,
        })
    }
    pub fn position_fees(&self, holder: &str, range: [i32; 2]) -> Result<Vec<u128>, Error> {
        let result = self.concentrated("get_position_fees", range_args(user(holder)?, range)?)?;
        amounts_from(&result, 2).ok_or(Error::Invalid("invalid position fees"))
    }
    pub fn all_position_fees(&self, holder: &str) -> Result<Vec<u128>, Error> {
        let result = self.concentrated("get_all_position_fees", vec![user(holder)?])?;
        amounts_from(&result, 2).ok_or(Error::Invalid("invalid position fees"))
    }
    pub fn estimate_withdraw_position(
        &self,
        holder: &str,
        range: [i32; 2],
        liquidity: u128,
    ) -> Result<Vec<u128>, Error> {
        let mut args = range_args(user(holder)?, range)?;
        args.push(u128_val(liquidity));
        let result = self.concentrated("estimate_withdraw_position", args)?;
        amounts_from(&result, 2).ok_or(Error::Invalid("invalid range withdrawal estimate"))
    }
    pub fn position_value(&self, holder: &str, range: [i32; 2]) -> Result<PositionValue, Error> {
        let position = self.position(holder, range)?;
        let total = self.estimate_withdraw_position(holder, range, position.liquidity)?;
        let fees = self.position_fees(holder, range)?;
        let principal = total
            .iter()
            .zip(&fees)
            .map(|(&n, &fee)| n.saturating_sub(fee))
            .collect();
        Ok(PositionValue {
            total,
            fees,
            principal,
        })
    }

    /// The contract reports both the amounts needed and the expected liquidity.
    pub fn estimate_position_deposit(
        &self,
        range: DepositRange<'_>,
        amounts: DepositAmounts<'_>,
    ) -> Result<ConcentratedDepositEstimate<'a>, Error> {
        self.require(PoolType::Concentrated)?;
        let desired = amounts.resolve(&self.tokens)?;
        let range = range.resolve(self.tick_spacing()?)?;
        let result = self.read(
            "estimate_deposit_position",
            vec![
                ScVal::I32(range[0]),
                ScVal::I32(range[1]),
                amounts_val(&desired),
            ],
        )?;
        let estimate = ConcentratedDepositResult::decode(&result)
            .filter(|r| {
                r.amounts
                    .iter()
                    .zip(&desired)
                    .all(|(used, max)| used <= max)
            })
            .ok_or(Error::Invalid("invalid range deposit estimate"))?;
        Ok(ConcentratedDepositEstimate {
            pool: self.clone(),
            range,
            desired,
            estimate,
        })
    }

    /// Omit liquidity to withdraw the full range. An explicit minimum
    /// increases each per-token slippage guard where stricter.
    pub fn prepare_withdraw_position(
        &self,
        range: [i32; 2],
        liquidity: Option<u128>,
        slippage_bps: u32,
        minimums: Option<DepositAmounts<'_>>,
        options: &TxOptions,
    ) -> Result<Prepared<ConcentratedWithdrawResult>, Error> {
        self.require(PoolType::Concentrated)?;
        let keep = retained(slippage_bps)?;
        let holder = address_strkey(&tx::account(&options.source));
        let mut minimums = minimums
            .map(|m| m.resolve(&self.tokens))
            .transpose()?
            .unwrap_or_else(|| vec![0; 2]);
        let liquidity = match liquidity {
            Some(n) => n,
            None => self.position(&holder, range)?.liquidity,
        };
        let estimate = self.estimate_withdraw_position(&holder, range, liquidity)?;
        for (min, n) in minimums.iter_mut().zip(estimate) {
            *min = (*min).max(allocation(n, keep));
        }
        let mut args = range_args(owner(options), range)?;
        args.extend([u128_val(liquidity), amounts_val(&minimums)]);
        self.prepare("withdraw_position", args, vec![], options, |value| {
            WithdrawResult::checked(value, &minimums)
        })
    }
    pub fn prepare_claim_position_fees(
        &self,
        range: [i32; 2],
        options: &TxOptions,
    ) -> Result<Prepared<ClaimFeesResult>, Error> {
        self.require(PoolType::Concentrated)?;
        self.prepare(
            "claim_position_fees",
            range_args(owner(options), range)?,
            vec![],
            options,
            |value| WithdrawResult::decode(value, 2),
        )
    }
    pub fn prepare_claim_all_position_fees(
        &self,
        options: &TxOptions,
    ) -> Result<Prepared<ClaimFeesResult>, Error> {
        self.require(PoolType::Concentrated)?;
        self.prepare(
            "claim_all_position_fees",
            vec![owner(options)],
            vec![],
            options,
            |value| WithdrawResult::decode(value, 2),
        )
    }
}
