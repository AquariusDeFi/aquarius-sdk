//! Registry and authorization checks against shared SDK vectors.
use aquarius_sdk::{
    Contract,
    network::{TESTNET_PASSPHRASE, native_token, network_id},
    order::{
        OrderStatus, PlacementMode, ReceiptError, RecordContext, RecordError, parse_record,
        required_router_min,
    },
    rpc::simulate_params,
    scval,
    xdr::{ScMap, ScVal, SorobanCredentials},
};
use serde_json::{Value, json};

fn detached() -> Value {
    serde_json::from_str(include_str!("../../testdata/limit_order_auto_trust.json")).unwrap()
}

fn context(fixture: &Value) -> RecordContext {
    RecordContext::new(
        TESTNET_PASSPHRASE,
        fixture["settlement_address"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    )
}

fn with_field(value: &ScVal, field: &str, replacement: ScVal) -> ScVal {
    let ScVal::Map(Some(map)) = value else {
        panic!("expected a Soroban struct");
    };
    let mut entries = map.to_vec();
    let key = scval::symbol(field);
    entries.iter_mut().find(|e| e.key == key).unwrap().val = replacement;
    ScVal::Map(Some(ScMap(entries.try_into().unwrap())))
}

#[test]
fn detached_proofs_preserve_the_order_id() {
    let mut data = detached();
    let ctx = context(&data);
    for proof in ["authorization_xdr", "legacy_authorization_xdr"] {
        data["authorization_xdr"] = data[proof].clone();
        let record = parse_record(&data, &ctx).unwrap();
        assert_eq!(record.order_id(), data["order_id"]);
        assert_eq!(record.order().placement_mode, PlacementMode::Detached);
        assert!(record.authorization().is_some());
    }
    data["authorization_xdr"] = data["unsigned_authorization_xdr"].clone();
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );
    data["authorization_xdr"] = Value::Null;
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );
    data["status"] = json!("FILLED");
    let filled = parse_record(&data, &ctx).unwrap();
    assert_eq!(filled.status(), OrderStatus::Filled);
    assert!(filled.authorization().is_none());
}

#[test]
fn detached_proofs_bind_the_maker_expiry_and_exact_transfer_tree() {
    let mut data = detached();
    let ctx = context(&data);
    let record = parse_record(&data, &ctx).unwrap();
    let proof = record.authorization().unwrap();
    let mut other_maker = proof.clone();
    let SorobanCredentials::AddressV2(credentials) = &mut other_maker.credentials else {
        panic!("expected address v2 credentials");
    };
    credentials.address = ctx.settlement.to_sc_address();
    data["authorization_xdr"] = json!(scval::to_base64(&other_maker));
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );

    let mut altered = proof.clone();
    let SorobanCredentials::AddressV2(credentials) = &mut altered.credentials else {
        panic!("expected address v2 credentials");
    };
    credentials.signature_expiration_ledger += 1;
    data["authorization_xdr"] = json!(scval::to_base64(&altered));
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );

    let mut altered = proof.clone();
    let mut calls = altered.root_invocation.sub_invocations.to_vec();
    calls.swap(1, 2);
    altered.root_invocation.sub_invocations = calls.try_into().unwrap();
    data["authorization_xdr"] = json!(scval::to_base64(&altered));
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );
}

#[test]
fn a_record_stays_bound_to_the_validated_network_and_contracts() {
    let data = detached();
    let ctx = context(&data);
    let record = parse_record(&data, &ctx).unwrap();
    let network = network_id(TESTNET_PASSPHRASE);
    let other = Contract([42; 32]);
    assert!(record.matches_context(&network, ctx.settlement, ctx.xlm_token));
    assert!(!record.matches_context(&[0; 32], ctx.settlement, ctx.xlm_token));
    assert!(!record.matches_context(&network, other, ctx.xlm_token));
    assert!(!record.matches_context(&network, ctx.settlement, other));
}

#[test]
fn the_network_settlement_amount_and_id_must_match() {
    let data = detached();
    let ctx = context(&data);
    for (field, replacement) in [
        ("network_id", "00".repeat(32)),
        ("settlement_address", Contract([42; 32]).to_string()),
        ("sell_amount", "0".into()),
        ("order_id", "00".repeat(32)),
    ] {
        let mut changed = data.clone();
        changed[field] = json!(replacement);
        assert!(parse_record(&changed, &ctx).is_err(), "{field}");
    }
}

#[test]
fn registry_fields_use_canonical_json_and_base64() {
    let data = detached();
    let ctx = context(&data);
    for (field, replacement) in [
        ("sell_amount", json!(1000)),
        ("sell_amount", json!("01000")),
        ("sell_amount", json!(" 1000")),
        ("sell_amount", json!("1_000")),
        ("version", json!(true)),
        ("version", json!("1")),
        ("valid_after_ledger", json!(100.0)),
        ("expires_at_ledger", json!("200")),
        ("salt", json!(data["salt"].as_str().unwrap().to_uppercase())),
        (
            "order_id",
            json!(data["order_id"].as_str().unwrap().to_uppercase()),
        ),
        (
            "order_xdr",
            json!(format!(" {}", data["order_xdr"].as_str().unwrap())),
        ),
        (
            "authorization_xdr",
            json!(format!("{}\n", data["authorization_xdr"].as_str().unwrap())),
        ),
    ] {
        let mut changed = data.clone();
        changed[field] = replacement;
        assert!(parse_record(&changed, &ctx).is_err(), "{field}");
    }
}

#[test]
fn order_xdr_requires_valid_token_contracts_and_typed_positive_amounts() {
    let mut data = detached();
    let ctx = context(&data);
    let record = parse_record(&data, &ctx).unwrap();
    let order = record.order();
    for (field, replacement) in [
        ("buy_token", scval::address(&order.maker)),
        ("sell_token", scval::address(&order.buy_token)),
        ("sell_amount", scval::u128_val(0)),
        ("min_buy_amount", scval::i128_val(900)),
        (
            "executor_reward_xlm",
            scval::u128_val(i128::MAX as u128 + 1),
        ),
        (
            "valid_after_ledger",
            ScVal::U32(order.expires_at_ledger + 1),
        ),
        ("version", ScVal::U64(1)),
    ] {
        let invalid = with_field(&order.value, field, replacement);
        data["order_xdr"] = json!(scval::to_base64(&invalid));
        assert_eq!(
            parse_record(&data, &ctx),
            Err(RecordError::InvalidOrder),
            "{field}"
        );
    }
}

#[test]
fn an_onchain_record_requires_a_public_status_and_placement_reference() {
    let mut data: Value = serde_json::from_str(include_str!(
        "../../testdata/limit_order_onchain_draft.json"
    ))
    .unwrap();
    let ctx = context(&data);
    assert!(parse_record(&data, &ctx).is_err());
    data["status"] = json!("OPEN");
    assert!(parse_record(&data, &ctx).is_err());
    data["placement_ledger"] = json!(101);
    data["placement_transaction_hash"] = json!("ab".repeat(32));
    let record = parse_record(&data, &ctx).unwrap();
    assert_eq!(record.status(), OrderStatus::Open);
    assert_eq!(
        record.order().placement_mode,
        PlacementMode::ContractOnChain
    );
    assert!(record.authorization().is_none());
    assert_eq!(record.placement_ledger(), Some(101));
    assert_eq!(
        record.placement_transaction_hash(),
        data["placement_transaction_hash"].as_str()
    );
    for invalid in [
        json!(0),
        json!(true),
        json!("101"),
        json!(101.5),
        json!(1_u64 << 32),
    ] {
        let mut changed = data.clone();
        changed["placement_ledger"] = invalid;
        assert_eq!(
            parse_record(&changed, &ctx),
            Err(RecordError::InvalidField("placement_ledger"))
        );
    }
    data["placement_transaction_hash"] = json!("AB".repeat(32));
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidField("placement_transaction_hash"))
    );
    data["placement_transaction_hash"] = json!("ab".repeat(32));
    data["authorization_xdr"] = detached()["authorization_xdr"].clone();
    assert_eq!(
        parse_record(&data, &ctx),
        Err(RecordError::InvalidAuthorization)
    );
}

#[test]
fn a_fill_receipt_binds_the_order_payout_reward_and_recipient() {
    let data = detached();
    let record = parse_record(&data, &context(&data)).unwrap();
    let order = record.order();
    let recipient = Contract([42; 32]);
    let receipt = scval::structure(vec![
        ("order_id", scval::bytes(record.id())),
        ("reward_to", recipient.to_sc_val()),
        ("reward_xlm", scval::u128_val(order.executor_reward_xlm)),
        ("router_output", scval::u128_val(1_u128 << 70)),
        (
            "maker_buy_delta_before_reward",
            scval::u128_val(order.min_buy_amount),
        ),
    ]);
    let validate = |value: &ScVal| record.validate_fill_receipt(&recipient.strkey(), value);
    let parsed = validate(&receipt).unwrap();
    assert_eq!(parsed.order_id, *record.id());
    assert_eq!(parsed.reward_xlm, order.executor_reward_xlm);
    assert_eq!(parsed.router_output, 1_u128 << 70);
    assert_eq!(parsed.maker_buy_delta_before_reward, order.min_buy_amount);
    for (field, replacement) in [
        ("order_id", scval::bytes(&[0; 32])),
        ("reward_to", scval::address(&order.maker)),
        ("reward_xlm", scval::u128_val(order.executor_reward_xlm + 1)),
        (
            "maker_buy_delta_before_reward",
            scval::u128_val(order.min_buy_amount - 1),
        ),
    ] {
        assert_eq!(
            validate(&with_field(&receipt, field, replacement)),
            Err(ReceiptError::Mismatch),
            "{field}"
        );
    }
    for (field, replacement) in [
        ("order_id", scval::bytes(&[0; 31])),
        ("reward_xlm", ScVal::Bool(true)),
        ("maker_buy_delta_before_reward", scval::i128_val(900)),
        ("router_output", ScVal::U32(900)),
    ] {
        assert_eq!(
            validate(&with_field(&receipt, field, replacement)),
            Err(ReceiptError::Invalid),
            "{field}"
        );
    }

    let ScVal::Map(Some(map)) = &receipt else {
        unreachable!()
    };
    let mut entries = map.to_vec();
    entries.swap(0, 1);
    let unordered = ScVal::Map(Some(ScMap(entries.clone().try_into().unwrap())));
    assert_eq!(validate(&unordered), Err(ReceiptError::Invalid));
    entries[0] = entries[1].clone();
    let duplicate = ScVal::Map(Some(ScMap(entries.try_into().unwrap())));
    assert_eq!(validate(&duplicate), Err(ReceiptError::Invalid));
}

#[test]
fn xlm_rewards_only_raise_the_minimum_when_buying_xlm() {
    let xlm = native_token(TESTNET_PASSPHRASE);
    assert_eq!(required_router_min(&xlm, 100, 7, &xlm), Some(107));
    assert_eq!(
        required_router_min(&Contract([1; 32]), 100, 7, &xlm),
        Some(100)
    );
    assert_eq!(required_router_min(&xlm, u128::MAX, 1, &xlm), None);
}

#[test]
fn fill_simulations_enforce_the_attached_authorization() {
    assert_eq!(
        simulate_params("unsigned"),
        json!({
            "transaction": "unsigned", "authMode": "enforce", "useUpgradedAuth": true
        })
    );
}
