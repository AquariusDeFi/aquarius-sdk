//! Shared approval batches, detached wallet authorizations and settlement receipts.
use aquarius_sdk::{
    Asset, Contract, Network,
    address::{hex, parse_address, parse_hash},
    order::PlacementMode,
    orders::{
        AllowanceLimits, LimitOrderFill, OrderIntent, build_onchain_placement_operation,
        get_limit_order_fill_amounts, get_limit_order_fill_operation, normalize_signed_auth_entry,
        validate_limit_order_draft,
    },
    scval,
    xdr::{
        ContractEvent, HostFunction, OperationBody, OperationMetaV2, ScVal,
        SorobanAuthorizationEntry, SorobanCredentials, SorobanTransactionMeta, TransactionMeta,
        TransactionMetaV3, TransactionMetaV4,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const NET: Network = Network::Testnet;
const SETTLEMENT: Contract = Contract([1; 32]);
fn chain() -> Value {
    serde_json::from_str(include_str!(
        "../../testdata/limit_order_onchain_draft.json"
    ))
    .unwrap()
}
fn detached() -> Value {
    serde_json::from_str(include_str!("../../testdata/limit_order_auto_trust.json")).unwrap()
}
fn intent(data: &Value) -> OrderIntent {
    let buy = if let Some(code) = data["buy_code"].as_str() {
        Asset::classic(code, data["buy_issuer"].as_str().unwrap())
    } else {
        Asset::Contract(Contract([3; 32]))
    };
    OrderIntent {
        maker: stellar_strkey::ed25519::PublicKey::from_string(data["maker"].as_str().unwrap())
            .unwrap()
            .0,
        sell: Asset::Contract(data["sell_token"].as_str().unwrap().parse().unwrap()),
        sell_amount: 1000,
        buy,
        min_buy_amount: 900,
        valid_after_ledger: 100,
        expires_at_ledger: 200,
        expected_executor_reward_xlm: 5_000_000,
    }
}

#[test]
fn shared_placement_batch_pins_all_authorizations() {
    let data = chain();
    let draft = validate_limit_order_draft(
        &data,
        &intent(&data),
        NET,
        SETTLEMENT,
        PlacementMode::ContractOnChain,
        false,
    )
    .unwrap();
    let operation = build_onchain_placement_operation(
        &draft,
        Contract([5; 32]),
        &AllowanceLimits::new(250),
        &BTreeMap::new(),
    )
    .unwrap();
    let OperationBody::InvokeHostFunction(host) = operation.body else {
        panic!()
    };
    let HostFunction::InvokeContract(call) = host.host_function else {
        panic!()
    };
    let vectors: Value =
        serde_json::from_str(include_str!("../../testdata/limit_order_vectors.json")).unwrap();
    // The cross-language fixture uses 0x04 repeated as a synthetic XLM token ID.
    // Replace just that ID with the actual testnet native contract.
    let wire = |value: &Value| {
        let mut bytes = STANDARD.decode(value.as_str().unwrap()).unwrap();
        while let Some(i) = bytes.windows(32).position(|row| row == [4; 32]) {
            bytes[i..i + 32].copy_from_slice(&NET.native().0);
        }
        bytes
    };
    assert_eq!(call.args.len(), 3);
    for (index, arg) in call.args.iter().enumerate() {
        assert_eq!(
            scval::to_xdr(arg),
            wire(&vectors["placement_args_xdr"][index])
        );
    }
    assert_eq!(host.auth.len(), 1);
    assert_eq!(
        scval::to_xdr(&host.auth[0]),
        wire(&vectors["placement_auth_xdr"])
    );
}

#[test]
fn absolute_approvals_do_not_exceed_the_explicit_cap_or_expire_too_soon() {
    let data = chain();
    let draft = validate_limit_order_draft(
        &data,
        &intent(&data),
        NET,
        SETTLEMENT,
        PlacementMode::ContractOnChain,
        false,
    )
    .unwrap();
    let current = BTreeMap::from([(NET.native(), 5_000_001)]);
    let build = |limits: &AllowanceLimits| {
        build_onchain_placement_operation(&draft, Contract([5; 32]), limits, &current)
    };
    let mut limits = AllowanceLimits::new(200);
    assert!(build(&limits).is_err());
    limits.max_allowances = current.clone();
    assert!(build(&limits).is_ok());
    limits.expiration_ledger = 199;
    assert!(build(&limits).is_err());
}

#[test]
fn draft_is_bound_to_intent_network_and_maker() {
    let mut data = chain();
    let mut input = intent(&data);
    let validate = |row: &Value, intent: &OrderIntent| {
        validate_limit_order_draft(
            row,
            intent,
            NET,
            SETTLEMENT,
            PlacementMode::ContractOnChain,
            false,
        )
    };
    input.min_buy_amount += 1;
    assert!(validate(&data, &input).is_err());
    let input = intent(&data);
    for (key, value) in [
        ("executor_reward_xlm", json!("5000001")),
        ("placement_mode", json!("DETACHED")),
        ("status", json!("OPEN")),
        ("network_id", json!("00".repeat(32))),
        ("salt", json!("ff".repeat(32))),
        ("maker", json!("another")),
    ] {
        let mut changed = data.clone();
        changed[key] = value;
        assert!(validate(&changed, &input).is_err(), "{key}");
    }
    data["unsigned_authorization_xdr"] = json!("unexpected");
    assert!(validate(&data, &input).is_err());
}

#[test]
fn detached_auto_trust_requires_network_bound_classic_metadata() {
    let mut data = detached();
    let mut input = intent(&data);
    data["status"] = json!("DRAFT");
    data.as_object_mut().unwrap().remove("authorization_xdr");
    let validate = |input: &OrderIntent| {
        validate_limit_order_draft(&data, input, NET, SETTLEMENT, PlacementMode::Detached, true)
    };
    assert!(validate(&input).unwrap().includes_trustline());
    input.buy = Asset::Contract(input.buy.contract_id(NET).unwrap());
    assert!(validate(&input).is_err());
    let mut entry: SorobanAuthorizationEntry =
        scval::from_base64(data["unsigned_authorization_xdr"].as_str().unwrap()).unwrap();
    entry.root_invocation.sub_invocations = Default::default();
    data["unsigned_authorization_xdr"] = json!(scval::to_base64(&entry));
    assert!(
        validate_limit_order_draft(
            &data,
            &intent(&data),
            NET,
            SETTLEMENT,
            PlacementMode::Detached,
            true
        )
        .is_err()
    );
}

#[test]
fn detached_wallet_verifies_full_entry_and_raw_signature() {
    let data = detached();
    let maker = intent(&data).maker;
    let unsigned = data["unsigned_authorization_xdr"].as_str().unwrap();
    let signed = data["authorization_xdr"].as_str().unwrap();
    assert_eq!(
        normalize_signed_auth_entry(unsigned, signed, &maker, NET).unwrap(),
        signed
    );
    let entry: SorobanAuthorizationEntry = scval::from_base64(signed).unwrap();
    let SorobanCredentials::AddressV2(c) = entry.credentials else {
        panic!()
    };
    let signer = &scval::as_vec(&c.signature).unwrap()[0];
    let ScVal::Bytes(signature) = scval::field(signer, "signature").unwrap() else {
        panic!()
    };
    let raw = STANDARD.encode(signature.as_slice());
    assert_eq!(
        normalize_signed_auth_entry(unsigned, &raw, &maker, NET).unwrap(),
        signed
    );
    assert!(normalize_signed_auth_entry(unsigned, &raw, &maker, Network::Mainnet).is_err());
    assert!(normalize_signed_auth_entry(unsigned, &STANDARD.encode([0; 64]), &maker, NET).is_err());
    assert!(normalize_signed_auth_entry(unsigned, signed, &[9; 32], NET).is_err());
    assert!(
        normalize_signed_auth_entry(
            unsigned,
            data["legacy_authorization_xdr"].as_str().unwrap(),
            &maker,
            NET
        )
        .is_err()
    );
}

#[test]
fn confirmed_fill_reports_net_xlm_and_matches_only_the_bound_event() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../testdata/limit_order_filled_event.json")).unwrap();
    let raw = &fixture["fill"];
    let mut fill = LimitOrderFill {
        maker: parse_address(raw["maker"].as_str().unwrap()).unwrap(),
        order_id: parse_hash(raw["orderId"].as_str().unwrap()).unwrap(),
        transaction_hash: parse_hash(raw["transactionHash"].as_str().unwrap()).unwrap(),
        settlement: raw["settlementContract"].as_str().unwrap().parse().unwrap(),
        created_at: raw["createdAt"].as_str().unwrap().to_owned(),
    };
    let mut tx = json!({"status":"SUCCESS","txHash":hex(&fill.transaction_hash),"events":{"contractEventsXdr":[["malformed",fixture["eventXdr"]]]}});
    let amounts = get_limit_order_fill_amounts(&tx, &fill).unwrap();
    assert_eq!(amounts.sell_amount, 11_000_000_000_000);
    assert_eq!(amounts.buy_amount, 289_307_109_354);
    assert_eq!(amounts.buy_token, NET.native());
    let event: ContractEvent = scval::from_base64(fixture["eventXdr"].as_str().unwrap()).unwrap();
    let events: aquarius_sdk::xdr::VecM<ContractEvent> = vec![event].try_into().unwrap();
    let v3 = TransactionMeta::V3(TransactionMetaV3 {
        soroban_meta: Some(SorobanTransactionMeta {
            events: events.clone(),
            ..Default::default()
        }),
        ..Default::default()
    });
    let v4 = TransactionMeta::V4(TransactionMetaV4 {
        operations: vec![OperationMetaV2 {
            events,
            ..Default::default()
        }]
        .try_into()
        .unwrap(),
        ..Default::default()
    });
    for meta in [v3, v4] {
        tx["events"] = json!({});
        tx["resultMetaXdr"] = json!(scval::to_base64(&meta));
        assert_eq!(get_limit_order_fill_amounts(&tx, &fill).unwrap(), amounts);
    }
    tx["status"] = json!("FAILED");
    assert!(get_limit_order_fill_amounts(&tx, &fill).is_none());
    tx["status"] = json!("SUCCESS");
    fill.order_id = [0; 32];
    assert!(get_limit_order_fill_amounts(&tx, &fill).is_none());
}

#[test]
fn horizon_fill_operations_bind_maker_and_settlement() {
    let data = detached();
    let maker = data["maker"].as_str().unwrap();
    let op = json!({"type":"invoke_host_function","transaction_successful":true,"parameters":[
        {"value":scval::to_base64(&SETTLEMENT.to_sc_val())},
        {"value":scval::to_base64(&scval::symbol("fill"))},{"value":data["order_xdr"]}],
        "transaction_hash":"ab".repeat(32),"created_at":"2026-01-01T00:00:00Z"});
    let fill = get_limit_order_fill_operation(&op, SETTLEMENT, maker).unwrap();
    assert_eq!(hex(&fill.order_id), data["order_id"]);
    assert!(get_limit_order_fill_operation(&op, Contract([9; 32]), maker).is_none());
    assert!(get_limit_order_fill_operation(&op, SETTLEMENT, "other").is_none());
}
