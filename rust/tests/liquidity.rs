//! Offline router, pool and batch contract simulations.
use aquarius_sdk::{
    AquariusClient, Contract, Headroom, Network, TxOptions,
    liquidity::{
        ClaimKind, CreatePoolParams, CreationPayment, DepositAmounts, DepositRange, Pool, PoolType,
        RangeStatus, ScheduleIncentiveParams, WithdrawClaims,
    },
    prepare::Prepared,
    scval::{self, as_i128, as_u128, as_vec, from_base64, i128_val, to_base64, u128_val as amount},
    transport::{Transport, TransportError},
    tx,
    xdr::{
        HostFunction, InvokeContractArgs, OperationBody, ScMap, ScMapEntry, ScVal,
        SorobanAuthorizedFunction, SorobanAuthorizedInvocation, SorobanTransactionData,
        TransactionEnvelope, UInt256Parts,
    },
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;

const NET: Network = Network::Testnet;
const OPT: TxOptions = TxOptions {
    source: [17; 32],
    sequence: 123,
    base_fee: 100,
    max_time: 2_000_000_000,
};
const A: Contract = Contract([1; 32]);
const B: Contract = Contract([2; 32]);
const POOL: Contract = Contract([3; 32]);
const SHARE: Contract = Contract([4; 32]);
const HASH: [u8; 32] = [5; 32];
const HOLDER: &str = "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER";

fn amounts(numbers: &[u128]) -> ScVal {
    scval::vec(numbers.iter().copied().map(amount).collect())
}
fn deposit(used: &[u128], shares: u128) -> ScVal {
    scval::vec(vec![amounts(used), amount(shares)])
}
fn map(entries: Vec<(ScVal, ScVal)>) -> ScVal {
    ScVal::Map(Some(ScMap(
        entries
            .into_iter()
            .map(|(key, val)| ScMapEntry { key, val })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
    )))
}

enum Reply {
    Get(String, Value),
    Read(&'static str, ScVal),
    Enforce(&'static str, ScVal),
}
use Reply::*;
struct Mock(Mutex<VecDeque<Reply>>);
impl Transport for Mock {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let step = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        let (enforce, name, result) = match step {
            Get(suffix, result) => {
                assert_eq!(url, format!("{}{}", NET.endpoints().api, suffix));
                assert!(body.is_none());
                return Ok(result);
            }
            Read(name, result) => (false, name, result),
            Enforce(name, result) => (true, name, result),
        };
        assert_eq!(url, NET.endpoints().rpc);
        let req = body.unwrap();
        assert_eq!(req["method"], "simulateTransaction");
        let params = &req["params"];
        assert_eq!(params["authMode"].as_str(), enforce.then_some("enforce"));
        let TransactionEnvelope::Tx(envelope) =
            from_base64(params["transaction"].as_str().unwrap()).unwrap()
        else {
            panic!()
        };
        assert!(envelope.signatures.is_empty());
        let OperationBody::InvokeHostFunction(host) = &envelope.tx.operations[0].body else {
            panic!()
        };
        let HostFunction::InvokeContract(call) = &host.host_function else {
            panic!()
        };
        assert_eq!(call.function_name.0.as_slice(), name.as_bytes());
        if enforce {
            assert_eq!(host.auth.len(), 1);
            assert_eq!(contract_fn(&host.auth[0].root_invocation), call);
        }
        let result = json!({"latestLedger":150,"transactionData":to_base64(&SorobanTransactionData::default()),
            "minResourceFee":"1000","results":[{"auth":[],"xdr":to_base64(&result)}]});
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
    }
}

fn client(replies: Vec<Reply>) -> AquariusClient {
    AquariusClient::with_transport(NET, NET.endpoints(), Mock(Mutex::new(replies.into())))
        .with_headroom(Headroom {
            resource_fee: 0.0,
            instructions: 0.0,
        })
}
fn pool(client: &AquariusClient, kind: PoolType) -> Pool<'_> {
    Pool::new(client, POOL, HASH, kind, 30, vec![A, B]).unwrap()
}
fn root<T>(prepared: &Prepared<T>) -> &SorobanAuthorizedInvocation {
    let OperationBody::InvokeHostFunction(host) = &prepared.transaction().operations[0].body else {
        panic!()
    };
    &host.auth[0].root_invocation
}
fn contract_fn(auth: &SorobanAuthorizedInvocation) -> &InvokeContractArgs {
    let SorobanAuthorizedFunction::ContractFn(call) = &auth.function else {
        panic!()
    };
    call
}
fn assert_call(auth: &SorobanAuthorizedInvocation, contract: Contract, name: &str) -> Vec<ScVal> {
    let call = contract_fn(auth);
    assert_eq!(call.function_name.0.as_slice(), name.as_bytes());
    assert_eq!(call.contract_address, contract.to_sc_address());
    call.args.to_vec()
}

#[test]
fn discovery_checks_indexed_pools_and_reads_unindexed_information() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../testdata/pools_by_address_testnet.json")).unwrap();
    let row = &fixture["results"][0];
    let address: Contract = row["address"].as_str().unwrap().parse().unwrap();
    let hash = aquarius_sdk::address::parse_hash(row["index"].as_str().unwrap()).unwrap();
    let info = scval::structure(vec![
        ("pool_type", scval::symbol("stable")),
        ("fee", ScVal::U32(10)),
    ]);
    let c = client(vec![
        Read(
            "get_pools",
            map(vec![
                (scval::bytes(&hash), address.to_sc_val()),
                (scval::bytes(&HASH), POOL.to_sc_val()),
            ]),
        ),
        Get(
            format!("/pools/?address__in={address},{POOL}"),
            json!({"results":[row]}),
        ),
        Read("get_info", info),
        Read("get_reserves", amounts(&[123, 456])),
        Read("get_total_shares", amount(55)),
        Get(
            format!("/pools/?address__in={address}"),
            json!({"results":[row]}),
        ),
        Get(format!("/pools/user/{HOLDER}/"), fixture.clone()),
        Read("share_id", SHARE.to_sc_val()),
        Read("balance", i128_val(75)),
        Read("get_user_shares", amount(0)),
    ]);
    let pools = c
        .liquidity_pools_for_pair(NET.reward_token(), NET.native())
        .unwrap();
    assert_eq!(pools.len(), 2);
    assert_eq!(pools[0].address(), address);
    assert_eq!(pools[0].kind(), PoolType::Volatile);
    assert_eq!(pools[0].fee_bps(), 30);
    assert_eq!(pools[0].token_labels()[0], "native");
    assert_eq!(pools[1].kind(), PoolType::Stable);
    assert_eq!(pools[1].fee_bps(), 10);
    assert_eq!(pools[1].reserves().unwrap(), [123, 456]);
    assert_eq!(pools[1].total_shares().unwrap(), 55);
    assert_eq!(c.pool_by_address(address, None).unwrap().index(), hash);
    let held = c.positions(HOLDER).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].shares, 75);
}

#[test]
fn deposit_guards_shares_and_authorizes_desired_transfers() {
    for kind in [PoolType::Volatile, PoolType::Stable] {
        let c = client(vec![
            Read("deposit", deposit(&[90, 0], 201)),
            Enforce("deposit", deposit(&[92, 0], 200)),
        ]);
        let pool = pool(&c, kind);
        let prepared = pool
            .prepare_deposit(DepositAmounts::ByToken(&[(A, 100)]), 100, &OPT)
            .unwrap();
        assert_eq!(prepared.preview().shares, 200);
        let args = assert_call(root(&prepared), NET.router(), "deposit");
        assert_eq!(args[1], scval::vec(vec![A.to_sc_val(), B.to_sc_val()]));
        assert_eq!(args[2], scval::bytes(&HASH));
        assert_eq!(args[3], amounts(&[100, 0]));
        assert_eq!(args[4], amount(198));
        let inner = &root(&prepared).sub_invocations[0];
        let args = assert_call(inner, POOL, "deposit");
        assert_eq!(args[2], amount(198));
        assert_eq!(
            inner.sub_invocations.len(),
            if kind == PoolType::Stable { 1 } else { 2 }
        );
        let transfer = assert_call(&inner.sub_invocations[0], A, "transfer");
        assert_eq!(transfer[1], POOL.to_sc_val());
        assert_eq!(transfer[2], i128_val(100));
    }
}

#[test]
fn invalid_inputs_fail_before_requests() {
    let c = client(vec![]);
    let p = pool(&c, PoolType::Concentrated);
    assert!(
        p.prepare_deposit(DepositAmounts::Sorted(&[1, 2]), 100, &OPT)
            .is_err()
    );
    assert!(p.estimate_withdraw_one_coin(1).is_err());
    assert!(Pool::new(&c, POOL, HASH, PoolType::Stable, 1, vec![B, A]).is_err());
    assert!(Pool::new(&c, POOL, HASH, PoolType::Stable, 1, vec![B, B]).is_err());
    assert!(c.prepare_claim(&[], &OPT).is_err());
    let p = pool(&c, PoolType::Stable);
    for amounts in [
        DepositAmounts::Sorted(&[1]),
        DepositAmounts::ByToken(&[(B, 1), (B, 2)]),
        DepositAmounts::ByToken(&[(POOL, 1)]),
        DepositAmounts::Sorted(&[1, u128::MAX]),
    ] {
        assert!(p.prepare_deposit(amounts, 100, &OPT).is_err())
    }
    assert!(
        p.prepare_deposit(DepositAmounts::Sorted(&[1, 2]), 10000, &OPT)
            .is_err()
    );
    assert!(p.prepare_withdraw(0, 100, &OPT).is_err());
    assert!(p.tick_spacing().is_err());
    let params = ScheduleIncentiveParams {
        token: B,
        tps: i128::MAX as u128,
        start_at: 1,
        duration_seconds: 2,
        swap_chain_xdr: None,
    };
    assert!(p.prepare_schedule_incentive(params, &OPT).is_err());
}

#[test]
fn withdraw_guards_all_tokens_and_legacy_concentrated_skips_burn() {
    for kind in [PoolType::Stable, PoolType::Concentrated] {
        let mut steps = vec![Read("withdraw", amounts(&[101, 200]))];
        if kind == PoolType::Stable {
            steps.push(Read("share_id", SHARE.to_sc_val()))
        }
        steps.push(Enforce("withdraw", amounts(&[99, 198])));
        let c = client(steps);
        let prepared = pool(&c, kind).prepare_withdraw(25, 100, &OPT).unwrap();
        let args = assert_call(root(&prepared), NET.router(), "withdraw");
        assert_eq!(args[4], amounts(&[99, 198]));
        let inner = &root(&prepared).sub_invocations[0];
        assert_call(inner, POOL, "withdraw");
        if kind == PoolType::Stable {
            let burn = assert_call(&inner.sub_invocations[0], SHARE, "burn");
            assert_eq!(burn[1], i128_val(25));
        } else {
            assert!(inner.sub_invocations.is_empty())
        }
    }
}

#[test]
fn stable_withdrawal_modes_and_claims() {
    let c = client(vec![
        Read("batch", amounts(&[123, 456])),
        Read("calc_withdraw_one_coin", amount(456)),
        Read("share_id", SHARE.to_sc_val()),
        Enforce(
            "batch",
            scval::vec(vec![amounts(&[0, 455]), amount(1), map(vec![])]),
        ),
        Read("balance", i128_val(200)),
        Read("remove_liquidity_imbalance", amount(101)),
        Enforce("batch", scval::vec(vec![amount(102)])),
        Read("withdraw", amounts(&[10, 20])),
        Enforce(
            "batch",
            scval::vec(vec![amounts(&[10, 20]), amount(1), map(vec![])]),
        ),
    ]);
    let p = pool(&c, PoolType::Stable);
    let both = WithdrawClaims {
        rewards: true,
        incentives: true,
    };
    assert_eq!(p.estimate_withdraw_one_coin(20).unwrap(), [123, 456]);
    let coin = p
        .prepare_withdraw_one_coin(20, B, 100, 454, both, &OPT)
        .unwrap();
    assert_eq!(*coin.preview(), 455);
    let children = &root(&coin).sub_invocations;
    assert_eq!(children.len(), 3);
    let args = assert_call(&children[0], POOL, "withdraw_one_coin");
    assert_eq!(args[2], ScVal::U32(1));
    assert_eq!(args[3], amount(454));
    assert_call(&children[1], POOL, "claim");
    assert_call(&children[2], POOL, "gauges_claim");
    let imbalanced = p
        .prepare_withdraw_imbalanced(
            DepositAmounts::Sorted(&[1, 2]),
            100,
            None,
            WithdrawClaims::default(),
            &OPT,
        )
        .unwrap();
    let withdraw = &root(&imbalanced).sub_invocations[0];
    let args = assert_call(withdraw, POOL, "remove_liquidity_imbalance");
    assert_eq!(args[2], amount(103));
    let burn = assert_call(&withdraw.sub_invocations[0], SHARE, "burn");
    assert_eq!(burn[1], i128_val(103));
    assert_eq!(*imbalanced.preview(), 102);
    let together = p.prepare_withdraw_and_claim(25, 100, both, &OPT).unwrap();
    assert_eq!(together.preview().amounts, [10, 20]);
    assert_eq!(root(&together).sub_invocations.len(), 3);
}

#[test]
fn concentrated_reads_and_estimates_come_from_pool() {
    let slot = scval::structure(vec![
        ("tick", ScVal::I32(60)),
        (
            "sqrt_price_x96",
            ScVal::U256(UInt256Parts {
                hi_hi: 0,
                hi_lo: 1,
                lo_hi: 0,
                lo_lo: 0,
            }),
        ),
    ]);
    let range = scval::structure(vec![
        ("tick_lower", ScVal::I32(-60)),
        ("tick_upper", ScVal::I32(60)),
    ]);
    let c = client(vec![
        Read("get_user_shares", amount(777)),
        Read("get_slot0", slot.clone()),
        Read("get_slot0", slot),
        Read(
            "get_user_position_snapshot",
            scval::structure(vec![("ranges", scval::vec(vec![range]))]),
        ),
        Read(
            "get_position",
            scval::structure(vec![("liquidity", amount(40))]),
        ),
        Read("estimate_withdraw_position", amounts(&[8, 12])),
        Read("get_position_fees", amounts(&[10, 1])),
        Read("get_all_position_fees", amounts(&[15, 16])),
    ]);
    let pool = pool(&c, PoolType::Concentrated);
    assert_eq!(pool.share_balance(HOLDER).unwrap(), 777);
    assert_eq!(pool.slot0().unwrap().sqrt_price_x96.bits(), 129);
    let status = pool.position_range_status([-60, 60]).unwrap();
    assert_eq!(status.status, RangeStatus::Above);
    assert!(!status.in_range());
    assert_eq!(pool.position_ranges(HOLDER).unwrap(), [[-60, 60]]);
    let value = pool.position_value(HOLDER, [-60, 60]).unwrap();
    assert_eq!(value.total, [8, 12]);
    assert_eq!(value.principal, [0, 11]);
    assert_eq!(pool.all_position_fees(HOLDER).unwrap(), [15, 16]);
}

#[test]
fn prepared_range_deposit_withdraw_and_claim() {
    let c = client(vec![
        Read("get_tick_spacing", ScVal::I32(60)),
        Read("estimate_deposit_position", deposit(&[0, 480], 1000)),
        Enforce("deposit_position", deposit(&[0, 475], 998)),
        Read("get_position", scval::structure(vec![("L", amount(123))])),
        Read("estimate_withdraw_position", amounts(&[100, 200])),
        Enforce("withdraw_position", amounts(&[100, 200])),
        Enforce("claim_position_fees", amounts(&[5, 10])),
        Enforce("claim_all_position_fees", amounts(&[15, 20])),
    ]);
    let p = pool(&c, PoolType::Concentrated);
    let estimate = p
        .estimate_position_deposit(
            DepositRange::Ticks(-60, 60),
            DepositAmounts::Sorted(&[0, 500]),
        )
        .unwrap();
    assert_eq!(p.tick_spacing().unwrap(), 60);
    assert_eq!(estimate.estimate().liquidity, 1000);
    let prepared = estimate.prepare(100, 995, &OPT).unwrap();
    let args = assert_call(root(&prepared), POOL, "deposit_position");
    assert_eq!(args[4], amount(995));
    assert_eq!(root(&prepared).sub_invocations.len(), 1);
    let transfer = assert_call(&root(&prepared).sub_invocations[0], B, "transfer");
    assert_eq!(transfer[2], i128_val(500));
    let withdraw = p
        .prepare_withdraw_position(
            [-60, 60],
            None,
            100,
            Some(DepositAmounts::ByToken(&[(B, 200)])),
            &OPT,
        )
        .unwrap();
    let args = assert_call(root(&withdraw), POOL, "withdraw_position");
    assert_eq!(args[3], amount(123));
    assert_eq!(args[4], amounts(&[99, 200]));
    assert_eq!(
        p.prepare_claim_position_fees([-60, 60], &OPT)
            .unwrap()
            .preview()
            .amounts,
        [5, 10]
    );
    assert_eq!(
        p.prepare_claim_all_position_fees(&OPT)
            .unwrap()
            .preview()
            .amounts,
        [15, 20]
    );
}

#[test]
fn rewards_incentives_and_multiple_claims() {
    let info = scval::structure(vec![
        ("to_claim", i128_val(12)),
        ("last_time", i128_val(987)),
        ("extra", i128_val(-1)),
    ]);
    let incentive = scval::structure(vec![
        ("tps", i128_val(11)),
        ("expired_at", i128_val(1000)),
        ("user_reward", i128_val(25)),
    ]);
    let c = client(vec![
        Read("get_user_reward", amount(12)),
        Read("get_rewards_info", info),
        Read("get_rewards_state", ScVal::Bool(false)),
        Read("estimate_working_balance", amounts(&[55, 123])),
        Read("estimate_working_balance", amounts(&[10, 100])),
        Read(
            "gauges_get_reward_info",
            map(vec![(A.to_sc_val(), incentive)]),
        ),
        Read("batch", scval::vec(vec![ScVal::U64(86400), amount(10)])),
        Enforce("set_rewards_state", ScVal::Void),
        Enforce("claim", amount(15)),
        Enforce("gauges_claim", map(vec![(A.to_sc_val(), amount(26))])),
        Enforce("batch", scval::vec(vec![])),
    ]);
    let p = pool(&c, PoolType::Volatile);
    let conc = Pool::new(&c, SHARE, [6; 32], PoolType::Concentrated, 30, vec![A, B]).unwrap();
    assert_eq!(p.pending_rewards(HOLDER).unwrap(), 12);
    let r = p.rewards_info(HOLDER).unwrap();
    assert_eq!((r.to_claim, r.last_time, r.raw["extra"]), (12, 987, -1));
    assert!(!p.rewards_enabled(HOLDER).unwrap());
    assert_eq!(
        p.estimate_working_balance(HOLDER, 100)
            .unwrap()
            .working_balance,
        55
    );
    assert_eq!(
        conc.estimate_position_working_balance(HOLDER, [-60, 60], 5)
            .unwrap()
            .working_supply,
        100
    );
    let gauge = p.incentives(HOLDER).unwrap()[0];
    assert_eq!((gauge.token, gauge.user_reward), (A, 25));
    assert_eq!(c.incentives_config().unwrap().min_duration_seconds, 86400);
    p.prepare_set_rewards_enabled(true, &OPT).unwrap();
    let claim = p.prepare_claim_rewards(&OPT).unwrap();
    assert_eq!(*claim.preview(), 15);
    assert_call(&root(&claim).sub_invocations[0], POOL, "claim");
    let incentive = p.prepare_claim_incentives(&OPT).unwrap();
    assert_eq!(incentive.preview()[&A], 26);
    let batch = c
        .prepare_claim(
            &[
                (&p, ClaimKind::Rewards),
                (&p, ClaimKind::Incentives),
                (&conc, ClaimKind::PositionFees),
            ],
            &OPT,
        )
        .unwrap();
    let args = assert_call(root(&batch), NET.batch(), "batch");
    assert_eq!(as_vec(&args[1]).unwrap().len(), 3);
    assert_eq!(args[2], ScVal::Bool(false));
    assert_call(
        &root(&batch).sub_invocations[2],
        SHARE,
        "claim_all_position_fees",
    );
}

#[test]
fn gauge_derivation_and_scheduled_funding_match_shared_testnet_example() {
    // Same testnet pool and reward gauge as the JavaScript batch tests.
    let pool_id: Contract = "CA3ONLQ2ICEVLKPN6DVOISTH4P2Q6K5EDH6RFTVVQ3LCJ6CZLT2FD466"
        .parse()
        .unwrap();
    let gauge: Contract = "CAFKAOVPNWXCKWX27D6AMSMICAHFRERI3O56XVKJYZ26P7UJLCGIQZ5R"
        .parse()
        .unwrap();
    let reward = NET.reward_token();
    let c = client(vec![
        Read(
            "get_gauges",
            map(vec![(reward.to_sc_val(), SHARE.to_sc_val())]),
        ),
        Read("get_gauges", map(vec![])),
        Read(
            "get_rewards_info",
            scval::structure(vec![("working_supply", i128_val(7_466_711_709))]),
        ),
        Enforce("pool_gauge_schedule_reward", gauge.to_sc_val()),
        Read("get_incentives_vault_addr", SHARE.to_sc_val()),
        Enforce("pool_gauge_schedule_reward", POOL.to_sc_val()),
    ]);
    let p = Pool::new(
        &c,
        pool_id,
        HASH,
        PoolType::Volatile,
        30,
        vec![NET.native(), reward],
    )
    .unwrap();
    assert_eq!(p.gauge_for(reward).unwrap(), SHARE);
    let params = ScheduleIncentiveParams {
        token: reward,
        tps: 10_000_000,
        start_at: 1_789_475_057,
        duration_seconds: 86_400,
        swap_chain_xdr: None,
    };
    let schedule = p.prepare_schedule_incentive(params, &OPT).unwrap();
    let inner = &root(&schedule).sub_invocations[0];
    assert_call(inner, pool_id, "gauge_schedule_reward");
    let schedule_gauge = &inner.sub_invocations[0];
    let gauge_args = assert_call(schedule_gauge, gauge, "schedule_rewards_config");
    assert_eq!(as_u128(&gauge_args[5]), Some(7_466_711_709));
    let args = assert_call(&schedule_gauge.sub_invocations[0], reward, "transfer");
    assert_eq!(args[1], gauge.to_sc_val());
    assert_eq!(as_i128(&args[2]), Some(864_000_000_000));
    let schedule = pool(&c, PoolType::Concentrated)
        .prepare_schedule_incentive(params, &OPT)
        .unwrap();
    let inner = &root(&schedule).sub_invocations[0];
    assert_call(inner, POOL, "tick_schedule_reward");
    let args = assert_call(&inner.sub_invocations[0], reward, "transfer");
    assert_eq!(args[1], SHARE.to_sc_val());
}

fn fees() -> ScVal {
    scval::vec(vec![
        NET.reward_token().to_sc_val(),
        amount(10),
        amount(20),
        amount(30),
        ScVal::Address(tx::account(&[8; 32])),
    ])
}

#[test]
fn create_pool_estimates_the_batch_then_binds_first_deposit_and_fee() {
    for (kind, init_method, fee) in [
        (PoolType::Volatile, "init_standard_pool", 10),
        (PoolType::Stable, "init_stableswap_pool", 20),
        (PoolType::Concentrated, "init_concentrated_pool", 30),
    ] {
        let init = scval::vec(vec![scval::bytes(&HASH), POOL.to_sc_val()]);
        let c = client(vec![
            Read("batch", fees()),
            Read(init_method, init.clone()),
            Read(
                "batch",
                scval::vec(vec![init.clone(), deposit(&[100, 200], 601)]),
            ),
            Enforce("batch", scval::vec(vec![init, deposit(&[100, 200], 600)])),
        ]);
        let req = CreatePoolParams {
            kind,
            tokens: &[B, A],
            fee_bps: 30,
            amounts: DepositAmounts::ByToken(&[(A, 100), (B, 200)]),
            slippage_bps: 100,
            range: (kind == PoolType::Concentrated).then_some(DepositRange::Ticks(-60, 60)),
            expected_payment: Some(CreationPayment {
                token: NET.reward_token(),
                destination: tx::account(&[8; 32]),
                amount: fee,
            }),
        };
        let prepared = c.prepare_create_pool(req, &OPT).unwrap();
        assert_eq!(prepared.preview().minted, 600);
        assert_eq!(prepared.preview().pool.address(), POOL);
        assert_eq!(prepared.preview().pool.tokens(), [A, B]);
        let auth = &root(&prepared).sub_invocations;
        assert_call(&auth[0], NET.router(), init_method);
        let payment = assert_call(&auth[0].sub_invocations[0], NET.reward_token(), "transfer");
        assert_eq!(payment[2], i128_val(fee as i128));
        let deposit_method = if kind == PoolType::Concentrated {
            "deposit_position"
        } else {
            "deposit"
        };
        let args = assert_call(&auth[1], POOL, deposit_method);
        assert_eq!(args.last(), Some(&amount(594)));
        assert_eq!(auth[1].sub_invocations.len(), 2);
    }
}

#[test]
fn creation_stops_on_a_changed_fee_or_disagreement_between_simulations() {
    let wrong = CreationPayment {
        token: NET.reward_token(),
        destination: tx::account(&[8; 32]),
        amount: 11,
    };
    let mut params = CreatePoolParams {
        kind: PoolType::Volatile,
        tokens: &[A, B],
        fee_bps: 30,
        amounts: DepositAmounts::Sorted(&[100, 100]),
        slippage_bps: 100,
        range: None,
        expected_payment: Some(wrong),
    };
    let c = client(vec![Read("batch", fees())]);
    assert!(c.prepare_create_pool(params.clone(), &OPT).is_err());
    params.expected_payment = None;
    let init = scval::vec(vec![scval::bytes(&HASH), POOL.to_sc_val()]);
    let changed = scval::vec(vec![scval::bytes(&HASH), SHARE.to_sc_val()]);
    let c = client(vec![
        Read("batch", fees()),
        Read("init_standard_pool", init),
        Read(
            "batch",
            scval::vec(vec![changed, deposit(&[100, 100], 100)]),
        ),
    ]);
    assert!(c.prepare_create_pool(params, &OPT).is_err());
}

#[test]
fn confirmed_batches_decode_actual_results_and_reject_wrong_counts() {
    let c = client(vec![]);
    let p = pool(&c, PoolType::Stable);
    let claims = WithdrawClaims {
        rewards: true,
        incentives: true,
    };
    let returned = scval::vec(vec![amounts(&[0, 500]), amount(1), map(vec![])]);
    assert_eq!(p.decode_withdraw_one_coin(&returned, B, claims), Some(500));
    assert_eq!(
        p.decode_withdraw_and_claim(&returned, claims)
            .unwrap()
            .amounts,
        [0, 500]
    );
    assert_eq!(
        p.decode_withdraw_one_coin(&returned, B, WithdrawClaims::default()),
        None
    );
    assert_eq!(claims.decode_imbalanced(&returned), None);
    assert_eq!(
        claims.decode_imbalanced(&scval::vec(vec![amount(33), amount(1), map(vec![])])),
        Some(33)
    );
    assert_eq!(
        Pool::decode_incentive_claim(&map(vec![(A.to_sc_val(), amount(99))])).unwrap()[&A],
        99
    );
}

#[test]
fn selected_pool_quote_keeps_the_requested_direction() {
    let c = client(vec![Read("estimate_swap", amount(125))]);
    let p = pool(&c, PoolType::Stable);
    assert!(p.hop(A, A).is_err());
    assert!(p.hop(POOL, A).is_err());
    let quote = p.quote(B, A, 100, 100).unwrap();
    assert_eq!(quote.guard(), 123);
    assert_eq!(quote.plan().hops().next(), Some(&p.hop(B, A).unwrap()));
    assert_eq!(aquarius_sdk::liquidity::sort_token_ids(&[B, A]), p.tokens());
}
