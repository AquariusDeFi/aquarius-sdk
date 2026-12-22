use aquarius_sdk::{
    Contract, Hop, Plan,
    network::TESTNET_PASSPHRASE,
    path::parse_split,
    scval::{bytes, i128_val, to_base64, u128_val, vec as vec_val},
    swap::{
        ReceiveTrustline, SwapKind, estimate_swap_operation, swap_operation,
        swap_operation_with_trustline,
    },
};
use serde_json::Value;
use stellar_xdr::{
    AccountId, HostFunction, InvokeContractArgs, Operation, OperationBody, PublicKey, ScAddress,
    ScVal, SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials, Uint256,
};

const SOURCE: [u8; 32] = [3; 32];
const ROUTER: Contract = Contract([4; 32]);

fn hop() -> Hop {
    let a = Contract([1; 32]);
    let b = Contract([2; 32]);
    let c = Contract([3; 32]);
    Hop {
        pool: Contract([5; 32]),
        pool_tokens: [a, b, c].into(),
        pool_index: Some([6; 32]),
        token_in: c,
        token_out: a,
    }
}

fn user() -> ScVal {
    ScVal::Address(ScAddress::Account(AccountId(
        PublicKey::PublicKeyTypeEd25519(Uint256(SOURCE)),
    )))
}

fn call(invocation: &SorobanAuthorizedInvocation) -> &InvokeContractArgs {
    let SorobanAuthorizedFunction::ContractFn(call) = &invocation.function else {
        panic!("expected contract invocation")
    };
    call
}

fn authorized_swap(operation: &Operation) -> &SorobanAuthorizedInvocation {
    assert_eq!(operation.source_account, None);
    let OperationBody::InvokeHostFunction(op) = &operation.body else {
        panic!("expected host invocation")
    };
    let [entry] = op.auth.as_slice() else {
        panic!("expected one authorization")
    };
    assert_eq!(entry.credentials, SorobanCredentials::SourceAccount);
    let root = &entry.root_invocation;
    assert_eq!(call(root).contract_address, ROUTER.to_sc_address());
    assert_eq!(
        op.host_function,
        HostFunction::InvokeContract(call(root).clone())
    );
    root
}

fn assert_transfer(invocation: &SorobanAuthorizedInvocation, to: Contract, amount: i128) {
    assert!(invocation.sub_invocations.is_empty());
    let transfer = call(invocation);
    assert_eq!(transfer.contract_address, hop().token_in.to_sc_address());
    assert_eq!(transfer.function_name.0.as_slice(), b"transfer");
    assert_eq!(
        transfer.args.as_slice(),
        &[user(), to.to_sc_val(), i128_val(amount)]
    );
}

#[test]
fn shared_split_operations_match_with_and_without_trust() {
    let data: Value =
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
    let router = data["router"].as_str().unwrap().parse().unwrap();
    let source = stellar_strkey::ed25519::PublicKey::from_string(data["source"].as_str().unwrap())
        .unwrap()
        .0;
    let request = &data["request"];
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
    let trust = ReceiveTrustline {
        passphrase: TESTNET_PASSPHRASE,
        code: data["trustline"]["assetCode"].as_str().unwrap(),
        issuer: data["trustline"]["issuer"].as_str().unwrap(),
    };

    let mut checked = 0;
    for (name, fixture) in data["plans"].as_object().unwrap() {
        let Some(expected) = fixture["operationXdr"].as_str() else {
            continue;
        };
        let response = &fixture["response"];
        let plan = parse_split(response, sell, buy, input).unwrap();
        let min = response["amount_out_min"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let plain = swap_operation(router, source, &plan, SwapKind::Split, min).unwrap();
        let authorized =
            swap_operation_with_trustline(router, source, &plan, SwapKind::Split, min, trust)
                .unwrap();
        assert_eq!(to_base64(&plain), expected, "{name}");
        assert_eq!(
            to_base64(&authorized),
            fixture["contractTrustOperationXdr"],
            "{name}"
        );
        if !plan.is_chain() {
            for mode in [SwapKind::Pool, SwapKind::Chained, SwapKind::StrictReceive] {
                assert!(swap_operation(router, source, &plan, mode, min).is_err());
            }
        }
        checked += 1;
    }
    assert_eq!(checked, 7);
}

#[test]
fn chained_swaps_bound_the_transfer_by_the_authorized_input() {
    let plan = Plan::direct(hop(), 50, 90);
    for (kind, name, amount, guard, transfer) in [
        (SwapKind::Chained, "swap_chained", 50, 85, 50),
        (
            SwapKind::StrictReceive,
            "swap_chained_strict_receive",
            90,
            55,
            55,
        ),
    ] {
        let operation = swap_operation(ROUTER, SOURCE, &plan, kind, guard).unwrap();
        let root = authorized_swap(&operation);
        assert_eq!(call(root).function_name.0.as_slice(), name.as_bytes());
        assert_eq!(
            call(root).args.as_slice(),
            &[
                user(),
                plan.swaps_chain().unwrap(),
                plan.token_in.to_sc_val(),
                u128_val(amount),
                u128_val(guard)
            ]
        );
        assert_eq!(root.sub_invocations.len(), 1);
        assert_transfer(&root.sub_invocations[0], ROUTER, transfer);
    }
}

#[test]
fn pool_estimate_and_swap_use_the_same_pool_and_authorize_the_nested_call() {
    let hop = hop();
    let estimate = estimate_swap_operation(ROUTER, &hop, 50).unwrap();
    let OperationBody::InvokeHostFunction(op) = estimate.body else {
        panic!()
    };
    assert!(op.auth.is_empty());
    let HostFunction::InvokeContract(read) = op.host_function else {
        panic!()
    };
    assert_eq!(read.contract_address, ROUTER.to_sc_address());
    assert_eq!(read.function_name.0.as_slice(), b"estimate_swap");
    assert_eq!(
        read.args.as_slice(),
        &[
            vec_val(hop.pool_tokens.iter().map(Contract::to_sc_val).collect()),
            hop.token_in.to_sc_val(),
            hop.token_out.to_sc_val(),
            bytes(&[6; 32]),
            u128_val(50),
        ]
    );

    let plan = Plan::direct(hop.clone(), 50, 90);
    let operation = swap_operation(ROUTER, SOURCE, &plan, SwapKind::Pool, 85).unwrap();
    let root = authorized_swap(&operation);
    assert_eq!(call(root).function_name.0.as_slice(), b"swap");
    let mut expected = vec![user()];
    expected.extend_from_slice(read.args.as_slice());
    expected.push(u128_val(85));
    assert_eq!(call(root).args.as_slice(), expected);
    assert_eq!(root.sub_invocations.len(), 1);
    let pool = &root.sub_invocations[0];
    assert_eq!(call(pool).contract_address, hop.pool.to_sc_address());
    assert_eq!(call(pool).function_name.0.as_slice(), b"swap");
    assert_eq!(
        call(pool).args.as_slice(),
        &[
            user(),
            ScVal::U32(2),
            ScVal::U32(0),
            u128_val(50),
            u128_val(85)
        ]
    );
    assert_eq!(pool.sub_invocations.len(), 1);
    assert_transfer(&pool.sub_invocations[0], hop.pool, 50);
}

#[test]
fn builders_reject_invalid_bounds_and_changed_plans() {
    let mut plan = Plan::direct(hop(), 50, 90);
    for amount in [0, 1 << 127] {
        assert!(estimate_swap_operation(ROUTER, &hop(), amount).is_err());
        assert!(swap_operation(ROUTER, SOURCE, &plan, SwapKind::StrictReceive, amount).is_err());
    }
    assert!(swap_operation(ROUTER, SOURCE, &plan, SwapKind::Split, 1 << 127).is_err());
    plan.stages[0][0].share -= 1;
    assert!(swap_operation(ROUTER, SOURCE, &plan, SwapKind::Split, 85).is_err());
    let mut changed = hop();
    changed.pool_tokens = [changed.token_in, changed.token_out].into();
    assert!(estimate_swap_operation(ROUTER, &changed, 50).is_err());
    let unsorted = Plan::direct(changed, 50, 90);
    assert!(swap_operation(ROUTER, SOURCE, &unsorted, SwapKind::Pool, 85).is_err());
    let mut unknown = hop();
    unknown.pool_index = None;
    assert!(estimate_swap_operation(ROUTER, &unknown, 50).is_err());
    let mut wrong_pair = hop();
    wrong_pair.token_out = wrong_pair.token_in;
    assert!(estimate_swap_operation(ROUTER, &wrong_pair, 50).is_err());
}

#[test]
fn exact_input_allows_zero_minimum_and_maximum_token_amount() {
    let plan = Plan::direct(hop(), i128::MAX as u128, 1);
    let operation = swap_operation(ROUTER, SOURCE, &plan, SwapKind::Chained, 0).unwrap();
    let root = authorized_swap(&operation);
    assert_eq!(call(root).args[4], u128_val(0));
    assert_transfer(&root.sub_invocations[0], ROUTER, i128::MAX);
}

#[test]
fn a_trust_authorization_requires_a_matching_asset_from_a_different_issuer() {
    let issuer = stellar_strkey::ed25519::PublicKey(SOURCE).to_string();
    let trust = ReceiveTrustline {
        passphrase: TESTNET_PASSPHRASE,
        code: "USD",
        issuer: issuer.as_str(),
    };
    let plan = Plan::direct(hop(), 50, 90);
    assert!(
        swap_operation_with_trustline(ROUTER, [7; 32], &plan, SwapKind::Chained, 85, trust)
            .is_err()
    );
    let mut own = hop();
    own.token_out =
        aquarius_sdk::network::classic_token(trust.passphrase, trust.code, trust.issuer).unwrap();
    let mut tokens = [own.token_in, own.token_out];
    tokens.sort();
    own.pool_tokens = tokens.into();
    let issued = Plan::direct(own, 50, 90);
    assert!(
        swap_operation_with_trustline(ROUTER, SOURCE, &issued, SwapKind::Chained, 85, trust)
            .is_err()
    );
    assert!(
        swap_operation_with_trustline(ROUTER, [7; 32], &issued, SwapKind::Chained, 85, trust)
            .is_ok()
    );
}
