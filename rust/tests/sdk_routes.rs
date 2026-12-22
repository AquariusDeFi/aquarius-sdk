//! Shared router and settlement encodings for exact-input swaps.

use aquarius_sdk::{path::parse_split, route, scval};
use serde_json::Value;

#[test]
fn shared_settlement_routes() {
    let quotes: Value =
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
    let expected: Value =
        serde_json::from_str(include_str!("../../testdata/settlement-routes.json")).unwrap();
    let request = &quotes["request"];
    let sell = request["token_in_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let buy = request["token_out_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let input = request["amount"].as_str().unwrap().parse().unwrap();
    for (name, fixture) in quotes["plans"].as_object().unwrap() {
        let data = &fixture["response"];
        let parsed = parse_split(data, sell, buy, input);
        if matches!(name.as_str(), "fiveHops" | "fiveParts" | "fiveStages") {
            assert!(parsed.is_err(), "{name}");
            continue;
        }
        let plan = parsed.unwrap();
        let auto = route::route_for_plan(&plan, &sell, &buy, input);
        let split = route::split_route(&plan, &sell, &buy, input);
        let golden = &expected["split"][name.as_str()];
        assert_eq!(
            scval::to_base64(&split.unwrap().to_scval()),
            *golden,
            "{name}"
        );
        assert_eq!(
            scval::to_base64(&plan.split_stages().unwrap()),
            data["stages_xdr"],
            "{name}"
        );
        let selected = auto.unwrap();
        if plan.is_chain() {
            assert!(matches!(selected, route::Route::Chained(_)), "{name}");
            assert_eq!(
                scval::to_base64(&plan.swaps_chain().unwrap()),
                data["stages"][0][0]["swap_chain_xdr"],
                "{name}"
            );
            if name == "single" {
                assert_eq!(scval::to_base64(&selected.to_scval()), expected["chained"]);
                let encoded = data["stages"][0][0]["swap_chain_xdr"].as_str().unwrap();
                let converted = route::route_scval_from_swap_chain(encoded).unwrap();
                assert_eq!(scval::to_base64(&converted), expected["legacy"]);
                let legacy = route::legacy_route(&plan, &sell, &buy, input).unwrap();
                assert_eq!(scval::to_base64(&legacy.to_scval()), expected["legacy"]);
            }
        } else {
            assert_eq!(scval::to_base64(&selected.to_scval()), *golden, "{name}");
            assert!(route::legacy_route(&plan, &sell, &buy, input).is_err());
        }
    }
}
