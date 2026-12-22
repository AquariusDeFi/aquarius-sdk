use aquarius_sdk::{
    Contract,
    path::{Amount::*, PathError, guard, parse_chain, parse_split},
    scval,
};
use serde_json::{Value, json};

fn chain() -> (Value, Contract, Contract) {
    let response: Value = serde_json::from_str(include_str!(
        "../../testdata/find_path_testnet_xlm_aqua.json"
    ))
    .unwrap();
    let tokens = response["tokens_addresses"].as_array().unwrap();
    let sell = tokens.first().unwrap().as_str().unwrap().parse().unwrap();
    let buy = tokens.last().unwrap().as_str().unwrap().parse().unwrap();
    (response, sell, buy)
}

#[test]
fn exact_in_and_strict_receive_keep_the_forward_chain() {
    let (mut data, sell, buy) = chain();
    let input = 10_001;
    let output = 28_761_343_822;
    let send = parse_chain(&data, sell, buy, ExactIn(input)).unwrap();
    assert_eq!((send.amount_in, send.amount_out), (input, output));
    assert_eq!(send.hops().count(), 3);
    assert_eq!(
        scval::to_base64(&send.swaps_chain().unwrap()),
        data["swap_chain_xdr"]
    );
    assert_eq!(
        guard(ExactIn(input), &send, 5).unwrap(),
        output * 9_995 / 10_000
    );
    data["amount"] = json!(input);
    // Bounds come from the caller's slippage, regardless of API fee settings.
    data["amount_with_fee"] = json!(1);
    let receive = parse_chain(&data, sell, buy, ExactOut(output)).unwrap();
    assert_eq!(receive, send);
    assert_eq!(guard(ExactOut(output), &receive, 5).unwrap(), 10_007);
    assert!(parse_chain(&data, buy, sell, ExactOut(output)).is_err());
}

#[test]
fn no_route_is_distinct_from_invalid_quotes() {
    let (mut data, sell, buy) = chain();
    let parse = |v: &Value| parse_chain(v, sell, buy, ExactIn(1));
    assert_eq!(parse(&json!({"success": false})), Err(PathError::NoRoute));
    assert!(matches!(parse(&json!({})), Err(PathError::Invalid(_))));
    for bad in [
        json!(-1),
        json!(1.5),
        json!(false),
        json!("001"),
        json!("1e4"),
        json!(0),
    ] {
        data["amount"] = bad;
        assert!(parse(&data).is_err());
    }
    data["amount"] = json!("1");
    assert!(parse(&data).is_ok());
    data["swap_chain_xdr"] = json!(format!("{} ", data["swap_chain_xdr"].as_str().unwrap()));
    assert!(parse(&data).is_err());
}

#[test]
fn bounds_are_exact_near_the_signed_token_limit() {
    let (mut data, sell, buy) = chain();
    let max = i128::MAX as u128;
    data["amount"] = json!(max);
    let plan = parse_chain(&data, sell, buy, ExactIn(max)).unwrap();
    assert_eq!(guard(ExactIn(max), &plan, 9_999), Ok(max / 10_000));
    assert_eq!(guard(ExactOut(max), &plan, 0), Ok(max));
    assert_eq!(
        guard(ExactOut(max), &plan, 1),
        Err(PathError::AmountOutOfRange)
    );
    assert_eq!(
        guard(ExactIn(max), &plan, 10_000),
        Err(PathError::InvalidSlippage)
    );
    assert!(guard(ExactIn(max - 1), &plan, 0).is_err());
    data["amount"] = json!(max + 1);
    assert!(parse_chain(&data, sell, buy, ExactOut(1)).is_err());
    data["amount"] = json!(1);
    let plan = parse_chain(&data, sell, buy, ExactIn(1)).unwrap();
    assert_eq!(guard(ExactIn(1), &plan, 1), Ok(0));
}

// Each fixture replaces a value at a mixed object/array path or deletes a field.
fn patch(data: &mut Value, change: &Value) {
    let mut target = data;
    let path = change["path"].as_array().unwrap();
    for (index, key) in path.iter().enumerate() {
        if change["delete"] == true && index + 1 == path.len() {
            target
                .as_object_mut()
                .unwrap()
                .remove(key.as_str().unwrap())
                .unwrap();
            return;
        }
        target = if let Some(key) = key.as_str() {
            &mut target[key]
        } else {
            &mut target[key.as_u64().unwrap() as usize]
        };
    }
    *target = change["value"].clone();
}

#[test]
fn shared_split_quote_behavior() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
    let behavior: Value =
        serde_json::from_str(include_str!("../../testdata/split-behavior.json")).unwrap();
    for case in behavior["quotes"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let base = case["base"].as_str().unwrap();
        let mut data = fixtures["plans"].get(base).unwrap_or(&fixtures[base])["response"].clone();
        for change in case["patch"].as_array().into_iter().flatten() {
            patch(&mut data, change);
        }
        let request = |key: &str| {
            case["request"]
                .get(key)
                .unwrap_or(&fixtures["request"][key])
        };
        let address = |key| request(key).as_str().unwrap().parse::<Contract>();
        let (Ok(sell), Ok(buy)) = (address("token_in_address"), address("token_out_address"))
        else {
            // These cases fail at the typed request boundary.
            assert_eq!(case["error"], "quote", "{name}");
            continue;
        };
        let amount = request("amount")
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        let result = parse_split(&data, sell, buy, amount);
        match case["error"].as_str() {
            Some("noRoute") => assert_eq!(result, Err(PathError::NoRoute), "{name}"),
            Some("quote") => assert!(
                result.is_err() && result != Err(PathError::NoRoute),
                "{name}"
            ),
            None => {
                let plan = result.unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(
                    plan.amount_out.to_string(),
                    case["expected"]["amountOut"],
                    "{name}"
                );
                let shares: Vec<Vec<_>> = plan
                    .stages
                    .iter()
                    .map(|stage| stage.iter().map(|p| p.share).collect())
                    .collect();
                assert_eq!(json!(shares), case["expected"]["shares"], "{name}");
                if !plan.is_chain() {
                    assert!(guard(ExactOut(plan.amount_out), &plan, 0).is_err());
                }
            }
            Some(other) => panic!("unexpected case: {other}"),
        }
    }
}

// Type-check values that the dynamic-language builders receive as strings,
// then pass the same pair, stages, guard and trustline to the Rust builder.
fn build_fixture(data: &Value, case: &Value) -> Result<(), &'static str> {
    use aquarius_sdk::{ReceiveTrustline, build_swap_split_operation, normalize_swap_split_plan};
    use stellar_strkey::ed25519::PublicKey;
    let options = &case["options"];
    // Parse legacy batch IDs at the typed boundary. The router now
    // authorizes trust directly, so the builder needs no batch argument.
    if let Some(batch) = options.get("batch").filter(|v| !v.is_null()) {
        batch
            .as_str()
            .ok_or("swap")?
            .parse::<Contract>()
            .map_err(|_| "swap")?;
    }
    let base = &data["plans"][case["base"].as_str().unwrap()]["response"];
    let mut response = base.clone();
    for change in case["patch"].as_array().into_iter().flatten() {
        patch(&mut response, change);
    }
    let request = &data["request"];
    let sell = request["token_in_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let buy = options
        .get("tokenOut")
        .unwrap_or(&request["token_out_address"])
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let input = request["amount"].as_str().unwrap().parse().unwrap();
    let plan = normalize_swap_split_plan(&response, sell, buy, input).map_err(|_| "quote")?;
    let param = |name| {
        options
            .get(name)
            .unwrap_or(&data[name])
            .as_str()
            .ok_or("swap")
    };
    let source = PublicKey::from_string(param("source")?)
        .map_err(|_| "swap")?
        .0;
    let router = param("router")?.parse().map_err(|_| "swap")?;
    let minimum = options
        .get("minimum")
        .unwrap_or(&base["amount_out_min"])
        .as_str()
        .ok_or("swap")?
        .parse()
        .map_err(|_| "swap")?;
    let trust = if case["trust"] == true {
        let asset = options.get("trustline").unwrap_or(&data["trustline"]);
        Some(ReceiveTrustline {
            passphrase: asset["networkPassphrase"].as_str().ok_or("swap")?,
            code: asset["assetCode"].as_str().ok_or("swap")?,
            issuer: asset["issuer"].as_str().ok_or("swap")?,
        })
    } else {
        None
    };
    build_swap_split_operation(router, source, &plan, minimum, trust).map_err(|_| "swap")?;
    Ok(())
}

#[test]
fn shared_split_builder_behavior() {
    let data: Value =
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
    let cases: Value =
        serde_json::from_str(include_str!("../../testdata/split-behavior.json")).unwrap();
    for case in cases["builds"].as_array().unwrap() {
        assert_eq!(
            build_fixture(&data, case).err(),
            case["error"].as_str(),
            "{}",
            case["name"]
        );
    }
}
