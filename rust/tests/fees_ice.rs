//! Offline provider and ICE contract calls with explicit source authorization.
use aquarius_sdk::{
    Amount, AquariusClient, Contract, Error, Headroom, Network, SwapKind, TxOptions,
    fees::{ClaimedFees, ProviderFeeConfig, deployed_collector},
    ice::{BalancePart, BalanceProxy, DELEGATION_FRACTION_DENOMINATOR, IceProxy},
    network::address_strkey,
    order::I128_MAX,
    prepare::{ContractFailure, Reason, SwapPreview},
    scval::{as_vec, from_base64, i128_val, to_base64, u128_val, vec as vector},
    transport::{Transport, TransportError},
    tx::account,
    xdr::{
        HostFunction, InvokeContractArgs, Operation, OperationBody, ScVal,
        SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanCredentials,
        SorobanTransactionData, TransactionEnvelope,
    },
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;

const NET: Network = Network::Testnet;
const COLLECTOR: Contract = Contract([17; 32]);
const OPT: TxOptions = TxOptions {
    source: [7; 32],
    sequence: 42,
    base_fee: 100,
    max_time: 2_000_000_000,
};

fn owner() -> ScVal {
    ScVal::Address(account(&OPT.source))
}
fn target() -> String {
    address_strkey(&account(&[8; 32]))
}

fn call(op: &Operation) -> (&InvokeContractArgs, &SorobanAuthorizedInvocation) {
    let OperationBody::InvokeHostFunction(host) = &op.body else {
        panic!()
    };
    let HostFunction::InvokeContract(call) = &host.host_function else {
        panic!()
    };
    let [entry] = host.auth.as_slice() else {
        panic!()
    };
    assert_eq!(entry.credentials, SorobanCredentials::SourceAccount);
    assert_eq!(
        entry.root_invocation.function,
        SorobanAuthorizedFunction::ContractFn(call.clone())
    );
    (call, &entry.root_invocation)
}

fn child(entry: &SorobanAuthorizedInvocation) -> &InvokeContractArgs {
    assert!(entry.sub_invocations.is_empty());
    let SorobanAuthorizedFunction::ContractFn(args) = &entry.function else {
        panic!()
    };
    args
}

fn check(call: &InvokeContractArgs, contract: Contract, method: &str, args: &[ScVal]) {
    assert_eq!(call.contract_address, contract.to_sc_address());
    assert_eq!(call.function_name.0.as_slice(), method.as_bytes());
    assert_eq!(call.args.as_slice(), args);
}

enum Response {
    Api(&'static str, u128, Value),
    Read(Contract, &'static str, Vec<ScVal>, ScVal),
    Write(ScVal),
    Failure(&'static str),
}

struct Mock(Mutex<VecDeque<Response>>);

impl Transport for Mock {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let req = body.unwrap();
        let reply = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        if let Response::Api(endpoint, n, mut data) = reply {
            assert_eq!(url, format!("{}/{endpoint}/", NET.endpoints().api));
            assert_eq!(req["amount"], n.to_string());
            assert_eq!(req["token_in_address"], NET.native().to_string());
            assert_eq!(req["token_out_address"], NET.reward_token().to_string());
            data["success"] = json!(true);
            return Ok(data);
        }
        assert_eq!(url, NET.endpoints().rpc);
        assert_eq!(req["method"], "simulateTransaction");
        let params = &req["params"];
        let TransactionEnvelope::Tx(env) =
            from_base64(params["transaction"].as_str().unwrap()).unwrap()
        else {
            panic!()
        };
        assert!(env.signatures.is_empty());
        let op = &env.tx.operations[0];
        let value = match reply {
            Response::Read(contract, method, args, value) => {
                let OperationBody::InvokeHostFunction(host) = &op.body else {
                    panic!()
                };
                let HostFunction::InvokeContract(read) = &host.host_function else {
                    panic!()
                };
                check(read, contract, method, &args);
                assert!(host.auth.is_empty());
                assert!(params.get("authMode").is_none());
                value
            }
            Response::Write(value) => {
                assert_eq!(params["authMode"], "enforce");
                assert_eq!(params["useUpgradedAuth"], true);
                call(op);
                value
            }
            Response::Failure(error) => {
                return Ok(
                    json!({"jsonrpc":"2.0","id":req["id"],"result":{"latestLedger":55,"error":error}}),
                );
            }
            Response::Api(..) => unreachable!(),
        };
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":{
            "latestLedger":55, "transactionData":to_base64(&SorobanTransactionData::default()),
            "minResourceFee":"10","results":[{"auth":[],"xdr":to_base64(&value)}],
        }}))
    }
}

fn client(replies: Vec<Response>) -> AquariusClient {
    AquariusClient::with_transport(NET, NET.endpoints(), Mock(Mutex::new(replies.into())))
        .with_headroom(Headroom {
            instructions: 0.0,
            resource_fee: 0.0,
        })
}

fn path(amount: u128) -> Value {
    let mut response: Value = serde_json::from_str(include_str!(
        "../../testdata/find_path_testnet_xlm_aqua.json"
    ))
    .unwrap();
    response["amount"] = json!(amount.to_string());
    response
}

fn config() -> ProviderFeeConfig {
    ProviderFeeConfig::new(COLLECTOR, 30, 10_000).unwrap()
}

#[test]
fn fee_rounding_is_exact_beyond_u64_and_rejects_overflow() {
    assert!(ProviderFeeConfig::new(COLLECTOR, 0, 0).is_err());
    assert!(ProviderFeeConfig::new(COLLECTOR, 10, 10).is_err());
    assert!(config().with_recipient("bad").is_err());
    assert_eq!(config().net_amount(1001).unwrap(), 997);
    assert_eq!(config().gross_amount(997).unwrap(), 1000);
    assert!(config().gross_amount(I128_MAX).is_err());
    assert!(config().gross_amount(u128::MAX).is_err());
    assert!(config().net_amount(I128_MAX + 1).is_err());
    for (fraction, denominator) in [(0, 1), (1, 3), (30, 10_000), (u32::MAX - 1, u32::MAX)] {
        let fee = ProviderFeeConfig::new(COLLECTOR, fraction, denominator).unwrap();
        for n in [0, 1, 1000, 1 << 99, I128_MAX] {
            let net = fee.net_amount(n).unwrap();
            let gross = fee.gross_amount(net).unwrap();
            assert!(gross <= n);
            assert_eq!(fee.net_amount(gross).unwrap(), net);
            if gross > 0 {
                assert!(fee.net_amount(gross - 1).unwrap() < net)
            }
        }
    }
}

#[test]
fn provider_chain_pays_the_reviewed_recipient_and_bounds_transfers() {
    let api = client(vec![
        Response::Api("find-path", 100, path(1000)),
        Response::Write(u128_val(997)),
    ]);
    let fee = config().with_recipient(&target()).unwrap();
    let quote = api
        .quote_with_fee(
            NET.native(),
            NET.reward_token(),
            Amount::ExactIn(100),
            100,
            &fee,
        )
        .unwrap();
    assert_eq!(
        (quote.amount_in(), quote.amount_out(), quote.guard()),
        (100, 997, 987)
    );
    assert!(
        api.prepare_provider_swap_with_trustline(&quote, &OPT, "AQUA", NET.reward_issuer())
            .is_err()
    );
    let prepared = api.prepare_provider_swap(&quote, &OPT).unwrap();
    let (main, entry) = call(&prepared.transaction().operations[0]);
    check(
        main,
        COLLECTOR,
        "swap_chained_to",
        &[
            owner(),
            ScVal::Address(account(&[8; 32])),
            quote.plan().swaps_chain().unwrap(),
            NET.native().to_sc_val(),
            u128_val(100),
            u128_val(987),
            ScVal::U32(30),
        ],
    );
    assert_eq!(entry.sub_invocations.len(), 1);
    check(
        child(&entry.sub_invocations[0]),
        NET.native(),
        "transfer",
        &[owner(), COLLECTOR.to_sc_val(), i128_val(100)],
    );
    assert_eq!(prepared.preview().amount_out, 997);
    assert!(quote.decode_return(&u128_val(986)).is_err());
}

#[test]
fn strict_receive_requests_gross_but_approves_the_net_amount() {
    for recipient in [None, Some(Contract([42; 32]))] {
        let api = client(vec![
            Response::Api("find-path-strict-receive", 1000, path(999)),
            Response::Write(u128_val(998)),
        ]);
        let fee = if let Some(contract) = recipient {
            config().with_recipient(&contract.to_string()).unwrap()
        } else {
            config()
        };
        let quote = api
            .quote_with_fee(
                NET.native(),
                NET.reward_token(),
                Amount::ExactOut(997),
                100,
                &fee,
            )
            .unwrap();
        assert_eq!(
            (quote.amount_in(), quote.amount_out(), quote.guard()),
            (999, 997, 1009)
        );
        let prepared = api.prepare_provider_swap(&quote, &OPT).unwrap();
        let (main, entry) = call(&prepared.transaction().operations[0]);
        let mut args = vec![owner()];
        if let Some(contract) = recipient {
            args.push(contract.to_sc_val())
        }
        args.extend([
            quote.plan().swaps_chain().unwrap(),
            NET.native().to_sc_val(),
            u128_val(997),
            u128_val(1009),
            ScVal::U32(30),
        ]);
        let method = if recipient.is_some() {
            "swap_chained_strict_receive_to"
        } else {
            "swap_chained_strict_receive"
        };
        check(main, COLLECTOR, method, &args);
        check(
            child(&entry.sub_invocations[0]),
            NET.native(),
            "transfer",
            &[owner(), COLLECTOR.to_sc_val(), i128_val(1009)],
        );
        assert_eq!(
            prepared.preview(),
            &SwapPreview {
                amount_in: 998,
                amount_out: 997
            }
        );
        assert!(quote.decode_return(&u128_val(1010)).is_err());
    }
}

#[test]
fn reviewed_responses_and_optional_trustline_are_bound_to_the_source() {
    let api = client(vec![Response::Write(u128_val(1))]);
    let quote = api
        .quote_with_fee_from_path(
            NET.native(),
            NET.reward_token(),
            Amount::ExactIn(100),
            100,
            &config(),
            &path(1000),
        )
        .unwrap();
    let op = quote
        .operation(OPT.source, Some(("AQUA", NET.reward_issuer())))
        .unwrap();
    let (main, entry) = call(&op);
    assert_eq!(main.function_name.0.as_slice(), b"swap_chained");
    assert_eq!(entry.sub_invocations.len(), 2);
    check(
        child(&entry.sub_invocations[0]),
        NET.reward_token(),
        "trust",
        &[owner()],
    );
    assert!(
        quote
            .operation(OPT.source, Some(("WRONG", NET.reward_issuer())))
            .is_err()
    );
    assert!(
        AquariusClient::new(Network::Mainnet)
            .prepare_provider_swap(&quote, &OPT)
            .is_err()
    );
    assert!(
        matches!(api.prepare_provider_swap(&quote,&OPT),Err(Error::Prepare(e)) if e.reason==Reason::InvalidReceipt)
    );
}

#[test]
fn provider_split_uses_gross_stages_and_a_net_guard() {
    let plans: Value =
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
    let response = plans["plans"]["diamond"]["response"].clone();
    let n = 200_000_000_003_u128;
    let api = client(vec![
        Response::Api("find-path-split", n, response),
        Response::Write(u128_val(58_029_507_394_061)),
    ]);
    let quote = api
        .quote_split_with_fee(NET.native(), NET.reward_token(), n, 50, &config())
        .unwrap();
    assert_eq!(quote.kind(), SwapKind::Split);
    assert_eq!(quote.amount_out(), 58_029_507_394_061 * 997 / 1000);
    assert_eq!(quote.guard(), quote.amount_out() * 995 / 1000);
    let prepared = api
        .prepare_provider_swap_with_trustline(&quote, &OPT, "AQUA", NET.reward_issuer())
        .unwrap();
    let (main, entry) = call(&prepared.transaction().operations[0]);
    assert_eq!(entry.sub_invocations.len(), 2);
    check(
        child(&entry.sub_invocations[0]),
        NET.reward_token(),
        "trust",
        &[owner()],
    );
    check(
        child(&entry.sub_invocations[1]),
        NET.native(),
        "transfer",
        &[owner(), COLLECTOR.to_sc_val(), i128_val(n as i128)],
    );
    check(
        main,
        COLLECTOR,
        "swap_split",
        &[
            owner(),
            quote.plan().split_stages().unwrap(),
            NET.native().to_sc_val(),
            NET.reward_token().to_sc_val(),
            u128_val(n),
            u128_val(quote.guard()),
            ScVal::U32(30),
        ],
    );
    let fee = config().with_recipient(&target()).unwrap();
    let build = |plan: &aquarius_sdk::Plan, minimum| {
        fee.build_swap_split_operation(NET, OPT.source, plan, minimum, None)
    };
    let op = build(quote.plan(), 0).unwrap();
    let (redirected, _) = call(&op);
    assert_eq!(redirected.function_name.0.as_slice(), b"swap_split_to");
    assert_eq!(redirected.args[1], ScVal::Address(account(&[8; 32])));
    let mut bad = quote.plan().clone();
    bad.stages[0][0].share = 0;
    assert!(build(&bad, 0).is_err());
    assert!(build(quote.plan(), I128_MAX + 1).is_err());
}

#[test]
fn collector_reads_distinguish_missing_balances_from_failed_calls() {
    let api = client(vec![
        Response::Read(COLLECTOR, "get_fee_destination", vec![], owner()),
        Response::Read(COLLECTOR, "get_router", vec![], NET.router().to_sc_val()),
        Response::Read(
            COLLECTOR,
            "get_max_swap_fee_fraction",
            vec![],
            ScVal::U32(100),
        ),
        Response::Read(
            NET.native(),
            "balance",
            vec![COLLECTOR.to_sc_val()],
            i128_val(12345),
        ),
        Response::Failure("HostError: Error(Storage, MissingValue)"),
        Response::Failure("HostError: Error(Contract, #205)"),
        Response::Read(
            NET.native(),
            "balance",
            vec![COLLECTOR.to_sc_val()],
            i128_val(-1),
        ),
        Response::Read(
            NET.native(),
            "balance",
            vec![COLLECTOR.to_sc_val()],
            i128_val(0),
        ),
    ]);
    let collector = api.fee_collector(COLLECTOR);
    assert_eq!(collector.fee_config(30, 10_000).unwrap(), config());
    assert_eq!(
        collector.fee_destination().unwrap(),
        address_strkey(&account(&OPT.source))
    );
    assert_eq!(collector.router().unwrap(), NET.router());
    assert_eq!(collector.max_fee_fraction().unwrap(), 100);
    assert_eq!(collector.balance(NET.native()).unwrap(), 12345);
    assert_eq!(collector.balance(NET.native()).unwrap(), 0);
    assert!(
        matches!(collector.balance(NET.native()),Err(Error::Prepare(e)) if e.failure==Some(ContractFailure::Paused(205)))
    );
    assert!(collector.balance(NET.native()).is_err());
    assert!(
        collector
            .prepare_claim_and_swap(NET.native(), NET.reward_token(), 100, &OPT)
            .is_err()
    );
}

#[test]
fn deploy_and_claim_authorize_only_the_operator_call() {
    let api = client(vec![
        Response::Write(COLLECTOR.to_sc_val()),
        Response::Write(u128_val(555)),
        Response::Read(
            NET.native(),
            "balance",
            vec![COLLECTOR.to_sc_val()],
            i128_val(100),
        ),
        Response::Api("find-path", 100, path(1000)),
        Response::Write(u128_val(999)),
    ]);
    assert_ne!(
        NET.collector_factory(),
        Network::Mainnet.collector_factory()
    );
    assert!(
        api.prepare_deploy_fee_collector(3000, 10_000, None, None, &OPT)
            .is_err()
    );
    let deploy = api
        .prepare_deploy_fee_collector(100, 10_000, None, None, &OPT)
        .unwrap();
    assert_eq!(*deploy.preview(), COLLECTOR);
    assert!(deployed_collector(&owner()).is_err());
    let (main, entry) = call(&deploy.transaction().operations[0]);
    check(
        main,
        NET.collector_factory(),
        "deploy_swap_fee_contract",
        &[owner(), owner(), ScVal::U32(100), ScVal::U32(10_000)],
    );
    assert!(entry.sub_invocations.is_empty());
    let collector = api.fee_collector(COLLECTOR);
    let claim = collector.prepare_claim(NET.native(), &OPT).unwrap();
    let (main, entry) = call(&claim.transaction().operations[0]);
    check(
        main,
        COLLECTOR,
        "claim_fees",
        &[owner(), NET.native().to_sc_val()],
    );
    assert_eq!(
        claim.preview(),
        &ClaimedFees {
            amount_in: 555,
            amount_out: 555
        }
    );
    assert!(entry.sub_invocations.is_empty());
    let converted = collector
        .prepare_claim_and_swap(NET.native(), NET.reward_token(), 100, &OPT)
        .unwrap();
    let (main, entry) = call(&converted.transaction().operations[0]);
    let chain = from_base64(path(1000)["swap_chain_xdr"].as_str().unwrap()).unwrap();
    check(
        main,
        COLLECTOR,
        "claim_fees_and_swap",
        &[owner(), chain, NET.native().to_sc_val(), u128_val(990)],
    );
    assert!(entry.sub_invocations.is_empty());
    assert_eq!(
        converted.preview(),
        &ClaimedFees {
            amount_in: 100,
            amount_out: 999
        }
    );
}

#[test]
fn ice_reads_preserve_signed_balances_and_credit_precision() {
    let ids = NET.ice_contracts();
    assert_eq!(ids.aqua_token, NET.reward_token());
    assert_eq!(ids.batch, NET.batch());
    let owner_key = address_strkey(&account(&OPT.source));
    let power = 1_i128 << 95;
    let fraction = 2_500_000;
    let row = vector(vec![
        ScVal::Address(account(&[8; 32])),
        ScVal::U32(fraction),
        ScVal::U64(u64::MAX),
    ]);
    let api = client(vec![
        Response::Read(ids.ice, "balance", vec![owner()], i128_val(power)),
        Response::Read(
            ids.govern,
            "get_incoming_balance",
            vec![owner()],
            i128_val(55),
        ),
        Response::Read(
            ids.upvote,
            "get_retained_balance",
            vec![owner()],
            i128_val(67),
        ),
        Response::Read(ids.upvote, "delegations", vec![owner()], vector(vec![row])),
        Response::Read(
            ids.govern,
            "delegations",
            vec![owner()],
            vector(vec![ScVal::Void]),
        ),
        Response::Read(ids.ice, "balance", vec![owner()], u128_val(1)),
    ]);
    let ice = api.ice();
    assert_eq!(
        ice.balance(&owner_key, BalanceProxy::Ice, BalancePart::Total)
            .unwrap(),
        power
    );
    assert_eq!(
        ice.balance(&owner_key, BalanceProxy::Govern, BalancePart::Incoming)
            .unwrap(),
        55
    );
    assert_eq!(
        ice.balance(&owner_key, BalanceProxy::Upvote, BalancePart::Retained)
            .unwrap(),
        67
    );
    let list = ice.delegations(&owner_key, IceProxy::Upvote).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].delegate, target());
    assert_eq!(
        (list[0].fraction, list[0].mature_credit),
        (fraction, u64::MAX)
    );
    assert!(ice.delegations(&owner_key, IceProxy::Govern).is_err());
    assert!(
        ice.balance(&owner_key, BalanceProxy::Ice, BalancePart::Total)
            .is_err()
    );
}

#[test]
fn lock_and_shelf_authorize_only_the_exact_aqua_transfer() {
    let api = client(vec![
        Response::Write(ScVal::U32(1)),
        Response::Write(ScVal::U32(2)),
    ]);
    let ice = api.ice();
    let ids = ice.contracts();
    assert_ne!(ids, Network::Mainnet.ice_contracts());
    assert!(ice.prepare_create_lock(0, 0, &OPT).is_err());
    for (prepared, method, t) in [
        (
            ice.prepare_create_lock(u64::MAX, 123, &OPT).unwrap(),
            "create_lock",
            123,
        ),
        (
            ice.prepare_active_lock(u64::MAX, 604800, &OPT).unwrap(),
            "create_shelf",
            604800,
        ),
    ] {
        let (main, entry) = call(&prepared.transaction().operations[0]);
        check(
            main,
            ids.locker,
            method,
            &[owner(), ScVal::U64(u64::MAX), ScVal::U64(t)],
        );
        assert_eq!(entry.sub_invocations.len(), 1);
        check(
            child(&entry.sub_invocations[0]),
            ids.aqua_token,
            "transfer",
            &[
                owner(),
                ids.locker.to_sc_val(),
                i128_val(i128::from(u64::MAX)),
            ],
        );
    }
}

#[test]
fn individual_position_calls_and_delegations_go_directly_to_the_contract() {
    let api = client((0..5).map(|_| Response::Write(ScVal::Void)).collect());
    let ice = api.ice();
    let ids = ice.contracts();
    for (prepared, method, id) in [
        (
            ice.prepare_start_unlock(2, &OPT).unwrap(),
            "commit_shelf",
            2,
        ),
        (ice.prepare_stop_unlock(3, &OPT).unwrap(), "rearm_shelf", 3),
        (
            ice.prepare_withdraw(&[u32::MAX], &OPT).unwrap(),
            "withdraw",
            u32::MAX,
        ),
    ] {
        let (main, entry) = call(&prepared.transaction().operations[0]);
        check(main, ids.locker, method, &[owner(), ScVal::U32(id)]);
        assert!(entry.sub_invocations.is_empty());
    }
    let add = ice
        .prepare_delegate(&target(), &[(IceProxy::Upvote, 500)], &OPT)
        .unwrap();
    let (main, entry) = call(&add.transaction().operations[0]);
    check(
        main,
        ids.upvote,
        "delegate",
        &[owner(), ScVal::Address(account(&[8; 32])), ScVal::U32(500)],
    );
    assert!(entry.sub_invocations.is_empty());
    let remove = ice
        .prepare_undelegate(&COLLECTOR.to_string(), &[IceProxy::Govern], &OPT)
        .unwrap();
    let (main, entry) = call(&remove.transaction().operations[0]);
    check(
        main,
        ids.govern,
        "undelegate",
        &[owner(), COLLECTOR.to_sc_val()],
    );
    assert!(entry.sub_invocations.is_empty());
}

#[test]
fn batched_positions_follow_request_order_and_govern_precedes_upvote() {
    let api = client((0..3).map(|_| Response::Write(vector(vec![]))).collect());
    let mut ids = NET.ice_contracts();
    ids.batch = Contract([42; 32]);
    let ice = api.ice_with_contracts(ids);
    let a = ice.prepare_withdraw(&[6, 2], &OPT).unwrap();
    let b = ice
        .prepare_delegate(
            &target(),
            &[(IceProxy::Upvote, 1), (IceProxy::Govern, 3)],
            &OPT,
        )
        .unwrap();
    let c = ice
        .prepare_undelegate(&target(), &[IceProxy::Upvote, IceProxy::Govern], &OPT)
        .unwrap();
    let delegate = ScVal::Address(account(&[8; 32]));
    for (prepared, method, targets, values) in [
        (
            a,
            "withdraw",
            [ids.locker, ids.locker],
            [vec![owner(), ScVal::U32(6)], vec![owner(), ScVal::U32(2)]],
        ),
        (
            b,
            "delegate",
            [ids.govern, ids.upvote],
            [
                vec![owner(), delegate.clone(), ScVal::U32(3)],
                vec![owner(), delegate.clone(), ScVal::U32(1)],
            ],
        ),
        (
            c,
            "undelegate",
            [ids.govern, ids.upvote],
            [vec![owner(), delegate.clone()], vec![owner(), delegate]],
        ),
    ] {
        let (main, entry) = call(&prepared.transaction().operations[0]);
        assert_eq!(main.contract_address, ids.batch.to_sc_address());
        assert_eq!(main.function_name.0.as_slice(), b"batch");
        assert_eq!(main.args[0], vector(vec![owner()]));
        assert_eq!(main.args[2], ScVal::Bool(false));
        let calls = as_vec(&main.args[1]).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(entry.sub_invocations.len(), 2);
        for i in 0..2 {
            check(
                child(&entry.sub_invocations[i]),
                targets[i],
                method,
                &values[i],
            );
            assert_eq!(
                calls[i],
                vector(vec![
                    targets[i].to_sc_val(),
                    aquarius_sdk::scval::symbol(method),
                    vector(values[i].clone())
                ])
            );
        }
    }
}

#[test]
fn invalid_ice_changes_are_rejected_without_rpc() {
    let api = client(vec![]);
    let ice = api.ice();
    assert!(ice.prepare_withdraw(&[], &OPT).is_err());
    assert!(ice.prepare_withdraw(&[2, 2], &OPT).is_err());
    assert!(ice.prepare_undelegate(&target(), &[], &OPT).is_err());
    assert!(
        ice.prepare_undelegate(&target(), &[IceProxy::Govern, IceProxy::Govern], &OPT)
            .is_err()
    );
    let valid = &[(IceProxy::Govern, 1)];
    for to in [
        "not an account".to_owned(),
        COLLECTOR.to_string(),
        address_strkey(&account(&OPT.source)),
    ] {
        assert!(ice.prepare_delegate(&to, valid, &OPT).is_err());
    }
    for fraction in [0, DELEGATION_FRACTION_DENOMINATOR + 1] {
        assert!(
            ice.prepare_delegate(&target(), &[(IceProxy::Govern, fraction)], &OPT)
                .is_err()
        );
    }
    assert!(
        ice.prepare_delegate(
            &target(),
            &[(IceProxy::Upvote, 2), (IceProxy::Upvote, 4)],
            &OPT
        )
        .is_err()
    );
}
