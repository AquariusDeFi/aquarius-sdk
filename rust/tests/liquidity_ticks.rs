use aquarius_sdk::liquidity::{
    DepositRange, MAX_TICK, MIN_TICK, RangeStatus, price_at_tick, range_status, snap_tick,
    sqrt_ratio_x96, tick_from_price, tick_spacing_for_fee,
};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Fixture {
    sqrt_ratio_x96: BTreeMap<i32, String>,
    tick_from_price: Vec<Price>,
    tick_from_price_with_decimals: Vec<Price>,
    snap: Vec<Snap>,
}
#[derive(Deserialize)]
struct Price {
    price: String,
    decimals: Option<[u8; 2]>,
    tick: i32,
}
#[derive(Deserialize)]
struct Snap {
    tick: i32,
    spacing: i32,
    up: bool,
    snapped: i32,
}

#[test]
fn shared_tick_vectors() {
    let fixture: Fixture =
        serde_json::from_str(include_str!("../../testdata/concentrated_tick_math.json")).unwrap();
    for (tick, ratio) in fixture.sqrt_ratio_x96 {
        assert_eq!(sqrt_ratio_x96(tick).unwrap().to_string(), ratio);
    }
    for case in fixture
        .tick_from_price
        .into_iter()
        .chain(fixture.tick_from_price_with_decimals)
    {
        assert_eq!(
            tick_from_price(&case.price, case.decimals).unwrap(),
            case.tick
        );
    }
    for case in fixture.snap {
        assert_eq!(
            snap_tick(case.tick, case.spacing, case.up).unwrap(),
            case.snapped
        );
    }
}

#[test]
fn decimals_and_tick_boundaries() {
    assert_eq!(tick_from_price(" +10001E-4 ", None).unwrap(), 1);
    assert_eq!(tick_from_price("1e-11", Some([7, 18])).unwrap(), 0);
    assert_eq!(price_at_tick(0, Some([7, 8])).unwrap(), 0.1);
    assert_eq!(tick_from_price("1e2147483647", None).unwrap(), MAX_TICK);
    for value in [
        "1e-2147483648",
        "-1",
        "0",
        "NaN",
        "1.2.3",
        "1.e+5",
        ".0",
        "infinity",
        "1e-40",
    ] {
        assert!(tick_from_price(value, None).is_err(), "{value}");
    }
    assert!(sqrt_ratio_x96(MAX_TICK + 1).is_err());
    assert!(price_at_tick(MIN_TICK - 1, None).is_err());
    assert!(snap_tick(7, 0, false).is_err());
    assert_eq!(snap_tick(i32::MIN, 60, false).unwrap(), -887220);
    assert_eq!(snap_tick(i32::MAX, 60, true).unwrap(), 887220);
}

#[test]
fn aligned_ranges_are_half_open() {
    assert_eq!(range_status(-60, -60, 60).unwrap(), RangeStatus::InRange);
    assert_eq!(range_status(-61, -60, 60).unwrap(), RangeStatus::Below);
    assert_eq!(range_status(60, -60, 60).unwrap(), RangeStatus::Above);
    assert!(range_status(0, 1, 1).is_err());
    assert_eq!(
        DepositRange::Prices("0.9999", "1.0001")
            .resolve(60)
            .unwrap(),
        [-60, 60]
    );
    assert!(DepositRange::Ticks(-1, 60).resolve(60).is_err());
    assert!(DepositRange::Ticks(120, 60).resolve(60).is_err());
    assert!(DepositRange::Ticks(-60, 60).resolve(0).is_err());
    assert!(tick_spacing_for_fee(3).is_err());
    for (fee, spacing) in [(10, 20), (30, 60), (100, 200)] {
        assert_eq!(tick_spacing_for_fee(fee).unwrap(), spacing)
    }
}
