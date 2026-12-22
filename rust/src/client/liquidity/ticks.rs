//! Conversions for concentrated liquidity ranges. The pool contract supplies
//! the deposit and withdrawal amounts.

use crate::Error;
use num_bigint::BigUint;

pub const MAX_TICK: i32 = 887_272;
pub const MIN_TICK: i32 = -MAX_TICK;

// floor(2^128 / sqrt(1.0001)^(2^i)), matching the fixed-point SDK convention.
const INV_SQRT_Q128: [u128; 20] = [
    0xfffcb933bd6fad37aa2d162d1a594001,
    0xfff97272373d413259a46990580e2139,
    0xfff2e50f5f656932ef12357cf3c7fdcb,
    0xffe5caca7e10e4e61c3624eaa0941ccf,
    0xffcb9843d60f6159c9db58835c926643,
    0xff973b41fa98c081472e6896dfb254bf,
    0xff2ea16466c96a3843ec78b326b52860,
    0xfe5dee046a99a2a811c461f1969c3052,
    0xfcbe86c7900a88aedcffc83b479aa3a3,
    0xf987a7253ac413176f2b074cf7815e53,
    0xf3392b0822b70005940c7a398e4b70f2,
    0xe7159475a2c29b7443b29c7fa6e889d8,
    0xd097f3bdfd2022b8845ad8f792aa5825,
    0xa9f746462d870fdf8a65dc1f90e061e4,
    0x70d869a156d2a1b890bb3df62baf32f6,
    0x31be135f97d08fd981231505542fcfa5,
    0x09aa508b5b7a84e1c677de54f3e99bc8,
    0x005d6af8dedb81196699c329225ee604,
    0x00002216e584f5fa1ea926041bedfe97,
    0x00000000048a170391f7dc42444e8fa2,
];

/// Q64.96 square root of the raw price at a tick.
pub fn sqrt_ratio_x96(tick: i32) -> Result<BigUint, Error> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return Err(Error::Invalid("tick exceeds the supported range"));
    }
    let mut ratio = BigUint::from(1u8) << 128usize;
    for (i, c) in INV_SQRT_Q128.iter().enumerate() {
        if tick.unsigned_abs() & (1 << i) != 0 {
            ratio = (ratio * *c) >> 128usize;
        }
    }
    if tick > 0 {
        ratio = (BigUint::from(1u8) << 256usize) / ratio;
    }
    Ok(ratio >> 32usize)
}

/// The greatest representable tick at or below a positive decimal price.
/// Pass token decimals to convert token1/token0 display prices to base units.
pub fn tick_from_price(price: &str, decimals: Option<[u8; 2]>) -> Result<i32, Error> {
    let price = price.trim();
    let price = price.strip_prefix('+').unwrap_or(price);
    let invalid = || Error::Invalid("invalid positive decimal price");
    let (mantissa, exponent) = match price.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| invalid())?),
        None => (price, 0),
    };
    let (whole, frac) = match mantissa.split_once('.') {
        Some((_, "")) => return Err(invalid()),
        Some(pair) => pair,
        None => (mantissa, ""),
    };
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let digits = format!("{whole}{frac}");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Err(invalid());
    }
    let [d0, d1] = decimals.unwrap_or_default();
    let shift = i64::from(exponent) + i64::from(d1) - i64::from(d0) - frac.len() as i64;
    let magnitude = digits.len() as i64 + shift;
    let below = || Error::Invalid("price is below the minimum tick");
    // All supported prices fall inside [1e-39, 1e39). This check bounds
    // allocations even for scientific notation with a very large exponent.
    if magnitude < -38 {
        return Err(below());
    }
    if magnitude > 39 {
        return Ok(MAX_TICK);
    }
    // Squared Q96 values have at most 192 decimal places. Extra digits
    // cannot affect a floor comparison with such a boundary.
    let significant = digits.len().min((192 + magnitude) as usize);
    let numerator =
        BigUint::parse_bytes(&digits.as_bytes()[..significant], 10).ok_or_else(invalid)?;
    let exponent = magnitude - significant as i64;
    let scale = BigUint::from(10u8).pow(exponent.unsigned_abs() as u32);
    let scaled = numerator << 192usize;
    let squared = if exponent >= 0 {
        scaled * scale
    } else {
        scaled / scale
    };
    let threshold = squared.sqrt();
    if threshold < sqrt_ratio_x96(MIN_TICK)? {
        return Err(below());
    }
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK);
    while lo < hi {
        let middle = (lo + hi + 1).div_euclid(2);
        if sqrt_ratio_x96(middle)? <= threshold {
            lo = middle
        } else {
            hi = middle - 1
        }
    }
    Ok(lo)
}

/// Display price for labels. Guards use integer token amounts.
pub fn price_at_tick(tick: i32, decimals: Option<[u8; 2]>) -> Result<f64, Error> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return Err(Error::Invalid("tick exceeds the supported range"));
    }
    let [d0, d1] = decimals.unwrap_or_default();
    Ok(1.0001_f64.powf(f64::from(tick)) * 10_f64.powi(i32::from(d0) - i32::from(d1)))
}

pub fn tick_spacing_for_fee(fee_bps: u32) -> Result<i32, Error> {
    match fee_bps {
        10 => Ok(20),
        30 => Ok(60),
        100 => Ok(200),
        _ => Err(Error::Invalid("unsupported concentrated pool fee tier")),
    }
}

/// Snap down or up to the nearest spacing-aligned tick inside the bounds.
pub fn snap_tick(tick: i32, spacing: i32, up: bool) -> Result<i32, Error> {
    if spacing <= 0 {
        return Err(Error::Invalid("spacing must be positive"));
    }
    let tick = tick.clamp(MIN_TICK, MAX_TICK);
    let n = tick.div_euclid(spacing) + i32::from(up && tick.rem_euclid(spacing) != 0);
    let limit = MAX_TICK / spacing;
    Ok(n.clamp(-limit, limit) * spacing)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeStatus {
    Below,
    InRange,
    Above,
}

/// Returns the position of a tick in the half-open interval [lower, upper).
pub fn range_status(tick: i32, lower: i32, upper: i32) -> Result<RangeStatus, Error> {
    if lower >= upper {
        return Err(Error::Invalid("tick range must be increasing"));
    }
    Ok(if tick < lower {
        RangeStatus::Below
    } else if tick >= upper {
        RangeStatus::Above
    } else {
        RangeStatus::InRange
    })
}

/// Deposit range in ticks or raw token1/token0 price units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepositRange<'a> {
    Ticks(i32, i32),
    Prices(&'a str, &'a str),
}

impl DepositRange<'_> {
    pub fn resolve(self, spacing: i32) -> Result<[i32; 2], Error> {
        if spacing <= 0 {
            return Err(Error::Invalid("spacing must be positive"));
        }
        let (lower, upper) = match self {
            Self::Ticks(l, u) => (l, u),
            Self::Prices(l, u) => (
                snap_tick(tick_from_price(l, None)?, spacing, false)?,
                snap_tick(tick_from_price(u, None)?, spacing, true)?,
            ),
        };
        if lower < MIN_TICK
            || upper > MAX_TICK
            || lower >= upper
            || lower % spacing != 0
            || upper % spacing != 0
        {
            return Err(Error::Invalid("invalid or unaligned tick range"));
        }
        Ok([lower, upper])
    }
}
