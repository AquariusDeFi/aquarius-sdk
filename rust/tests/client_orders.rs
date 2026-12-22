//! An order, a caller-provided plan and a synthetic settlement simulation.
use aquarius_sdk::{
    AquariusClient, Contract, Error, Hop, Network, Plan, RouteFormat, TxOptions,
    order::{LimitOrderRecord, RecordContext, parse_record},
    prepare::Reason,
    scval::{self, to_base64, u128_val},
    transport::{Transport, TransportError},
    xdr::{
        AccountId, ConfigSettingContractComputeV0, ConfigSettingEntry, HostFunction,
        LedgerEntryData, OperationBody, PublicKey, ScAddress, ScVal, SorobanTransactionData,
        TransactionEnvelope, TransactionExt, Uint256,
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const NET: Network = Network::Testnet;
const OPTIONS: TxOptions = TxOptions {
    source: [17; 32],
    sequence: 123,
    base_fee: 100,
    max_time: 2_000_000_000,
};

fn detached() -> Value {
    serde_json::from_str(include_str!("../../testdata/limit_order_auto_trust.json")).unwrap()
}

fn record() -> LimitOrderRecord {
    let data = detached();
    let settlement = data["settlement_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    parse_record(&data, &RecordContext::new(NET.passphrase(), settlement)).unwrap()
}

fn plan(record: &LimitOrderRecord) -> Plan {
    let order = record.order();
    let token_in = order.sell_contract().unwrap();
    let token_out = order.buy_contract().unwrap();
    let mut tokens = [token_in, token_out];
    tokens.sort();
    let hop = Hop {
        pool: Contract([6; 32]),
        pool_tokens: tokens.into(),
        pool_index: Some([7; 32]),
        token_in,
        token_out,
    };
    Plan::direct(hop, order.sell_amount, order.min_buy_amount + 5)
}

struct Registry {
    pages: Vec<(&'static str, Value)>,
    index: AtomicUsize,
}

impl Transport for Registry {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        assert!(body.is_none());
        let (suffix, data) = &self.pages[self.index.fetch_add(1, Ordering::Relaxed)];
        assert_eq!(url, format!("{}/orders/{suffix}", NET.endpoints().registry));
        Ok(data.clone())
    }
}

fn pages(pages: Vec<(&'static str, Value)>) -> AquariusClient {
    AquariusClient::with_transport(
        NET,
        NET.endpoints(),
        Registry {
            pages,
            index: AtomicUsize::new(0),
        },
    )
    .with_settlement(record().settlement(), RouteFormat::Typed)
}

const FIRST: &str = "?limit=100&status=open";
const MORE: &str = "?limit=100&status=open&cursor=1%26x%3D2";

#[test]
fn registry_checks_exact_ids_and_escapes_opaque_cursors() {
    let client = pages(vec![
        (FIRST, json!({"orders":[detached()],"next_cursor":"1&x=2"})),
        (MORE, json!({"orders":[],"next_cursor":null})),
    ]);
    assert_eq!(client.open_limit_orders(None).unwrap(), [record()]);
    let other = "00".repeat(32);
    let client = pages(vec![(
        concat!(
            "00000000000000000000000000000000",
            "00000000000000000000000000000000/"
        ),
        detached(),
    )]);
    assert!(client.get_limit_order("../").is_err());
    assert!(client.get_limit_order(&other).is_err());
}

#[test]
fn refuses_duplicate_orders_and_repeated_or_malformed_cursors() {
    let page = json!({"orders":[detached()],"next_cursor":"1&x=2"});
    for second in [
        json!({"orders":[detached()],"next_cursor":null}),
        json!({"orders":[],"next_cursor":"1&x=2"}),
        json!({"orders":[],"next_cursor":false}),
        json!({"orders":[],"next_cursor":""}),
    ] {
        let client = pages(vec![(FIRST, page.clone()), (MORE, second)]);
        assert!(matches!(
            client.open_limit_orders(None),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn single_page_rejects_a_repeated_cursor_even_when_the_page_is_empty() {
    for page in [
        json!({"orders":[], "next_cursor":"7"}),
        json!({"orders":[], "next_cursor":7}),
        json!({"orders":[detached()], "next_cursor":7}),
    ] {
        let client = pages(vec![("?limit=100&cursor=7", page)]);
        assert!(matches!(
            client.list_limit_orders(None, None, Some("7"), 100),
            Err(Error::Invalid("repeated registry cursor"))
        ));
    }
}

#[test]
fn single_page_accepts_a_new_numeric_cursor_or_no_cursor() {
    let client = pages(vec![
        ("?limit=100&cursor=7", json!({"orders":[], "next_cursor":8})),
        ("?limit=100", json!({"orders":[], "next_cursor":null})),
    ]);
    let page = client
        .list_limit_orders(None, None, Some("7"), 100)
        .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("8"));
    let page = client.list_limit_orders(None, None, None, 100).unwrap();
    assert!(page.next_cursor.is_none());
}

#[test]
fn invalid_plans_and_wrong_settlements_fail_before_rpc() {
    let record = record();
    let client = pages(vec![]);
    let mut invalid = plan(&record);
    invalid.amount_out = record.order().min_buy_amount - 1;
    invalid.stages[0][0].amount_out = invalid.amount_out;
    assert!(
        matches!(client.prepare_fill(&record,&invalid,&OPTIONS),Err(Error::Prepare(e)) if e.reason==Reason::InvalidRoute)
    );
    let mut invalid = plan(&record);
    invalid.amount_in += 1;
    assert!(matches!(
        client.prepare_fill(&record, &invalid, &OPTIONS),
        Err(Error::Route(_))
    ));
    let mut invalid = plan(&record);
    invalid.token_out = Contract([22; 32]);
    assert!(matches!(
        client.prepare_fill(&record, &invalid, &OPTIONS),
        Err(Error::Route(_))
    ));
    let client = client.with_settlement(Contract([55; 32]), RouteFormat::Typed);
    assert!(
        matches!(client.prepare_fill(&record,&plan(&record),&OPTIONS),Err(Error::Prepare(e)) if e.reason==Reason::InvalidContext)
    );
}

struct Simulation {
    order: LimitOrderRecord,
    plan: Plan,
    format: RouteFormat,
    compute_reads: Arc<AtomicUsize>,
    valid_receipt: bool,
}

impl Transport for Simulation {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        // Providing a plan must never trigger a path request.
        assert_eq!(url, NET.endpoints().rpc);
        let req = body.unwrap();
        let params = &req["params"];
        let result = match req["method"].as_str().unwrap() {
            "getLedgerEntries" => {
                self.compute_reads.fetch_add(1, Ordering::Relaxed);
                let compute = LedgerEntryData::ConfigSetting(
                    ConfigSettingEntry::ContractComputeV0(ConfigSettingContractComputeV0 {
                        ledger_max_instructions: 1_000_000,
                        tx_max_instructions: 120_000,
                        fee_rate_per_instructions_increment: 5,
                        tx_memory_limit: 1_000_000,
                    }),
                );
                json!({"entries":[{"key":params["keys"][0],"xdr":to_base64(&compute),"lastModifiedLedgerSeq":120}],"latestLedger":150})
            }
            "simulateTransaction" => {
                let record = &self.order;
                let plan = &self.plan;
                assert_eq!(params["authMode"], "enforce");
                assert_eq!(params["useUpgradedAuth"], true);
                let TransactionEnvelope::Tx(envelope) =
                    scval::from_base64(params["transaction"].as_str().unwrap()).unwrap()
                else {
                    panic!()
                };
                assert!(envelope.signatures.is_empty());
                let OperationBody::InvokeHostFunction(host) = &envelope.tx.operations[0].body
                else {
                    panic!()
                };
                assert_eq!(
                    host.auth.as_slice(),
                    record
                        .authorization()
                        .map(std::slice::from_ref)
                        .unwrap_or_default()
                );
                let HostFunction::InvokeContract(call) = &host.host_function else {
                    panic!()
                };
                assert_eq!(call.contract_address, record.settlement().to_sc_address());
                assert_eq!(call.function_name.0.as_slice(), b"fill");
                assert_eq!(call.args[0], record.order().value);
                let recipient = ScVal::Address(ScAddress::Account(AccountId(
                    PublicKey::PublicKeyTypeEd25519(Uint256(OPTIONS.source)),
                )));
                assert_eq!(call.args[1], recipient);
                let route = match self.format {
                    RouteFormat::Legacy => plan.legacy_route().unwrap(),
                    RouteFormat::Typed if plan.is_chain() => plan.chained_route().unwrap(),
                    RouteFormat::Typed => plan.split_route().unwrap(),
                };
                assert_eq!(call.args[2], route);
                let receipt = scval::structure(vec![
                    ("maker_buy_delta_before_reward", u128_val(plan.amount_out)),
                    ("order_id", scval::bytes(record.id())),
                    (
                        "reward_to",
                        if self.valid_receipt {
                            recipient
                        } else {
                            record.settlement().to_sc_val()
                        },
                    ),
                    ("reward_xlm", u128_val(record.order().executor_reward_xlm)),
                    ("router_output", u128_val(plan.amount_out)),
                ]);
                let mut data = SorobanTransactionData::default();
                data.resources.instructions = 100_000;
                json!({"latestLedger":150,"transactionData":to_base64(&data),"minResourceFee":"1000",
                    "results":[{"auth":[],"xdr":to_base64(&receipt)}]})
            }
            _ => panic!("unexpected RPC call"),
        };
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
    }
}

#[test]
fn external_routes_preserve_authorization_and_apply_capped_headroom() {
    let record = record();
    for format in [RouteFormat::Legacy, RouteFormat::Typed] {
        let reads = Arc::new(AtomicUsize::new(0));
        let transport = Simulation {
            order: record.clone(),
            plan: plan(&record),
            format,
            compute_reads: reads.clone(),
            valid_receipt: true,
        };
        let client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
            .with_settlement(record.settlement(), format);
        let plan = plan(&record);
        let xdr = to_base64(&plan.swaps_chain().unwrap());
        for route in [
            aquarius_sdk::FillRoute::Plan(&plan),
            aquarius_sdk::FillRoute::ChainXdr(&xdr),
        ] {
            let fill = client.prepare_fill(&record, route, &OPTIONS).unwrap();
            assert_eq!(fill.simulation_ledger(), 150);
            assert_eq!(fill.preview().order_id, *record.id());
            let TransactionExt::V1(data) = &fill.transaction().ext else {
                panic!()
            };
            assert_eq!(data.resources.instructions, 120_000);
            assert_eq!(data.resource_fee, 1515);
            assert_eq!(fill.maximum_fee(), u64::from(OPTIONS.base_fee) + 1515);
            let OperationBody::InvokeHostFunction(host) = &fill.transaction().operations[0].body
            else {
                panic!()
            };
            assert_eq!(
                host.auth.as_slice(),
                std::slice::from_ref(record.authorization().unwrap())
            );
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn fee_bump_limits_instruction_and_resource_margins_after_inclusion() {
    let record = record();
    let format = RouteFormat::Typed;
    let transport = Simulation {
        order: record.clone(),
        plan: plan(&record),
        format,
        compute_reads: Arc::default(),
        valid_receipt: true,
    };
    let mut client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
        .with_settlement(record.settlement(), format);
    let inclusion = u64::from(OPTIONS.base_fee) * 2;
    for (available, instructions) in [(1_009, 100_000), (1_010, 120_000)] {
        client = client.with_fee_bump(aquarius_sdk::FeeBump::new(inclusion + available).unwrap());
        let fill = client
            .prepare_fill(&record, &plan(&record), &OPTIONS)
            .unwrap();
        let TransactionExt::V1(data) = &fill.transaction().ext else {
            panic!()
        };
        assert_eq!(data.resources.instructions, instructions);
        assert_eq!(data.resource_fee as u64, available);
        assert_eq!(fill.maximum_fee(), inclusion + available);
    }
}

#[test]
fn wrong_reward_recipient_in_receipt_stops_assembly() {
    let record = record();
    let transport = Simulation {
        order: record.clone(),
        plan: plan(&record),
        format: RouteFormat::Typed,
        compute_reads: Arc::default(),
        valid_receipt: false,
    };
    let client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
        .with_settlement(record.settlement(), RouteFormat::Typed);
    assert!(
        matches!(client.prepare_fill(&record,&plan(&record),&OPTIONS),Err(Error::Prepare(e)) if e.reason==Reason::InvalidReceipt)
    );
}

#[test]
fn shared_ledger_entries_use_the_rpc_sequence_fields() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../testdata/split-resources.json")).unwrap();
    for config in fixture["configs"].as_object().unwrap().values() {
        let reply: aquarius_sdk::rpc::LedgerEntries =
            serde_json::from_value(config.clone()).unwrap();
        assert_eq!(reply.entries[0].last_modified_ledger_seq, 1);
    }
}

#[test]
fn split_fill_of_an_onchain_order_needs_no_detached_proof() {
    let mut row: Value = serde_json::from_str(include_str!(
        "../../testdata/limit_order_onchain_draft.json"
    ))
    .unwrap();
    row["status"] = json!("OPEN");
    row["placement_ledger"] = json!(101);
    row["placement_transaction_hash"] = json!("ab".repeat(32));
    let context = RecordContext::new(
        NET.passphrase(),
        row["settlement_address"].as_str().unwrap().parse().unwrap(),
    );
    let record = parse_record(&row, &context).unwrap();
    assert!(record.authorization().is_none());
    let mut route = plan(&record);
    let mut left = route.stages[0][0].clone();
    left.share = 5000;
    left.amount_in /= 2;
    left.amount_out /= 2;
    let mut right = left.clone();
    right.amount_out = route.amount_out - left.amount_out;
    right.hops[0].pool = Contract([15; 32]);
    right.hops[0].pool_index = Some([16; 32]);
    route.stages[0] = vec![left, right];
    let legacy = pages(vec![]).with_settlement(context.settlement, RouteFormat::Legacy);
    assert!(legacy.prepare_fill(&record, &route, &OPTIONS).is_err());
    let transport = Simulation {
        order: record.clone(),
        plan: route.clone(),
        format: RouteFormat::Typed,
        compute_reads: Arc::default(),
        valid_receipt: true,
    };
    let client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
        .with_settlement(context.settlement, RouteFormat::Typed);
    let fill = client.prepare_fill(&record, &route, &OPTIONS).unwrap();
    assert_eq!(fill.preview().router_output, route.amount_out);
}

#[test]
fn explicit_split_preserves_a_single_stage_and_raw_routes_are_bound_to_the_order() {
    use aquarius_sdk::{FillRoute, fill_parameters, route_scval_from_swap_chain, tx::account};
    let order = record();
    let reward = account(&OPTIONS.source);
    let mut plan = plan(&order);
    let split = FillRoute::Split(&plan);
    assert_eq!(
        fill_parameters(&order, &reward, split, RouteFormat::Typed).unwrap()[2],
        plan.split_route().unwrap()
    );
    assert!(fill_parameters(&order, &reward, split, RouteFormat::Legacy).is_err());
    let input = plan.token_in;
    plan.stages[0][0].hops[0].token_out = input;
    let wrong = to_base64(&plan.swaps_chain().unwrap());
    assert!(fill_parameters(&order, &reward, wrong.as_str(), RouteFormat::Typed).is_err());
    for bad in [
        "%%",
        &to_base64(&scval::vec(vec![])),
        &to_base64(&scval::vec(vec![ScVal::U32(0)])),
    ] {
        assert!(route_scval_from_swap_chain(bad).is_err());
    }
}

#[test]
fn externally_assembled_fill_matches_the_simulated_operation() {
    use aquarius_sdk::{OrderStatus, fill_parameters, tx};
    let order = record();
    let plan = plan(&order);
    let params = fill_parameters(
        &order,
        &tx::account(&OPTIONS.source),
        &plan,
        RouteFormat::Typed,
    )
    .unwrap();
    let auth = order.authorization().cloned().into_iter().collect();
    let operation = tx::contract_operation(order.settlement(), "fill", params, Some(auth)).unwrap();
    let unsigned = OPTIONS.build(operation);
    let transport = Simulation {
        order: order.clone(),
        plan: plan.clone(),
        format: RouteFormat::Typed,
        compute_reads: Arc::new(AtomicUsize::new(0)),
        valid_receipt: true,
    };
    let client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
        .with_settlement(order.settlement(), RouteFormat::Typed);
    assert_eq!(
        OrderStatus::parse(detached().get("status")),
        Some(order.status())
    );
    assert_eq!(OrderStatus::parse(Some(&json!("UNKNOWN"))), None);
    let prepared = client.prepare_fill(&order, &plan, &OPTIONS).unwrap();
    let simulated = prepared.transaction();
    assert_eq!(simulated.operations, unsigned.operations);
    assert_eq!(simulated.source_account, unsigned.source_account);
    assert_eq!(simulated.seq_num, unsigned.seq_num);
    assert_eq!(simulated.cond, unsigned.cond);
    assert_eq!(unsigned.fee, OPTIONS.base_fee);
    assert_eq!(unsigned.ext, TransactionExt::V0);
    assert!(matches!(simulated.ext, TransactionExt::V1(_)));
}

#[test]
fn fill_preserves_automatic_restore_footprint_and_maker_auth_with_a_legacy_preamble() {
    use aquarius_sdk::xdr::{
        Hash, LedgerKey, LedgerKeyContractCode, SorobanResourcesExtV0, SorobanTransactionDataExt,
    };

    fn automatic_restore() -> SorobanTransactionData {
        let mut data = SorobanTransactionData::default();
        data.resources.instructions = 100_000;
        data.resources.footprint.read_write =
            vec![LedgerKey::ContractCode(LedgerKeyContractCode {
                hash: Hash([7; 32]),
            })]
            .try_into()
            .unwrap();
        data.ext = SorobanTransactionDataExt::V1(SorobanResourcesExtV0 {
            archived_soroban_entries: vec![0].try_into().unwrap(),
        });
        data
    }

    struct WithRestore(Simulation);
    impl Transport for WithRestore {
        fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
            let mut reply = self.0.request(url, body)?;
            if body.unwrap()["method"] == "simulateTransaction" {
                let result = &mut reply["result"];
                result["transactionData"] = json!(to_base64(&automatic_restore()));
                result["restorePreamble"] = json!({
                    "transactionData": to_base64(&SorobanTransactionData::default()),
                    "minResourceFee": "17"
                });
            }
            Ok(reply)
        }
    }

    let record = record();
    let plan = plan(&record);
    let response = WithRestore(Simulation {
        order: record.clone(),
        plan: plan.clone(),
        format: RouteFormat::Typed,
        compute_reads: Arc::default(),
        valid_receipt: true,
    });
    let client = AquariusClient::with_transport(NET, NET.endpoints(), response)
        .with_settlement(record.settlement(), RouteFormat::Typed);
    let prepared = client.prepare_fill(&record, &plan, &OPTIONS).unwrap();
    let TransactionExt::V1(actual) = &prepared.transaction().ext else {
        panic!()
    };
    let expected = automatic_restore();
    assert_eq!(actual.ext, expected.ext);
    assert_eq!(actual.resources.footprint, expected.resources.footprint);
    assert_eq!(prepared.preview().order_id, *record.id());
    let OperationBody::InvokeHostFunction(host) = &prepared.transaction().operations[0].body else {
        panic!()
    };
    assert_eq!(
        host.auth.as_slice(),
        std::slice::from_ref(record.authorization().unwrap())
    );
}
