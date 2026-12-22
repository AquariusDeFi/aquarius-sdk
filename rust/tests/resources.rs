//! Shared decimal, split-swap resource, fixed-authorization and retry vectors.
use aquarius_sdk::{
    AquariusClient, Contract, Error, Network, Plan, SwapKind,
    fees::ProviderFeeConfig,
    order::I128_MAX,
    path::{get_swap_minimum, get_swap_split_result, parse_split, sell_amount_to_raw},
    prepare::ContractFailure,
    resources::{
        RetryOutcome, SwapResourceLimits, assert_swap_authorization, assert_swap_resources,
        prepare_swap_with_resource_retry,
    },
    rpc::LedgerEntries,
    scval::{from_base64, to_base64, u128_val},
    swap::swap_operation,
    transport::{Transport, TransportError},
    xdr::{
        ConfigSettingEntry, DiagnosticEvent, LedgerEntryData, MuxedAccount, Operation,
        OperationBody, ScVal, SorobanAuthorizedFunction, TransactionEnvelope, TransactionExt,
        Uint256,
    },
};
use serde_json::{Value, json};
use std::sync::LazyLock;

const NET: Network = Network::Testnet;
static FIXTURE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../testdata/split-resources.json")).unwrap()
});
static PLANS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap()
});

fn plan(name: &str) -> Plan {
    let request = &PLANS["request"];
    parse_split(
        &PLANS["plans"][name]["response"],
        request["token_in_address"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        request["token_out_address"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        request["amount"].as_str().unwrap().parse().unwrap(),
    )
    .unwrap()
}

fn transaction() -> TransactionEnvelope {
    from_base64(FIXTURE["transactionXdr"].as_str().unwrap()).unwrap()
}

fn invocation() -> (Vec<DiagnosticEvent>, ScVal) {
    let events = FIXTURE["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| from_base64(event.as_str().unwrap()).unwrap())
        .collect();
    (
        events,
        from_base64(FIXTURE["retval"].as_str().unwrap()).unwrap(),
    )
}

fn config(protocol: u32) -> Value {
    FIXTURE["configs"][if protocol >= 23 { "29" } else { "22" }].clone()
}

fn limits(protocol: u32) -> SwapResourceLimits {
    let entries = serde_json::from_value(config(protocol)).unwrap();
    SwapResourceLimits::from_entries(NET, protocol, &entries).unwrap()
}

#[test]
fn shared_amounts_and_minimums_preserve_decimal_precision() {
    let cases: Value =
        serde_json::from_str(include_str!("../../testdata/split-behavior.json")).unwrap();
    for case in cases["amounts"].as_array().unwrap() {
        let amount = sell_amount_to_raw(
            case["amount"].as_str().unwrap(),
            case["decimals"].as_u64().unwrap() as u32,
        );
        assert_eq!(amount.is_err(), case.get("error").is_some(), "{case}");
        if let Ok(value) = amount {
            assert_eq!(value.to_string(), case["expected"], "{case}")
        }
    }
    for case in cases["minimums"].as_array().unwrap() {
        let minimum = get_swap_minimum(
            case["output"].as_str().unwrap().parse().unwrap(),
            case["slippage"].as_str().unwrap(),
            None,
        );
        assert_eq!(minimum.is_err(), case.get("error").is_some(), "{case}");
        if let Ok(value) = minimum {
            assert_eq!(value.to_string(), case["expected"], "{case}")
        }
    }
    let fee = ProviderFeeConfig::new(Contract([7; 32]), 30, 10_000).unwrap();
    assert_eq!(get_swap_minimum(1000, "1", Some(&fee)).unwrap(), 987);
    assert_eq!(
        get_swap_minimum(I128_MAX, "0.00000000000000000000000000000000000001", None).unwrap(),
        I128_MAX - 1
    );
    assert_eq!(get_swap_minimum(I128_MAX, "0", None).unwrap(), I128_MAX);
    for text in ["", "1.", "+1", "1.2.3", "-1", "1e-2", " 1", "1\n", ".01"] {
        assert!(sell_amount_to_raw(text, 7).is_err(), "{text:?}");
        assert!(get_swap_minimum(100, text, None).is_err(), "{text:?}");
    }
}

#[test]
fn shared_single_and_historical_batch_outputs() {
    for case in FIXTURE["results"].as_array().unwrap() {
        let value = from_base64(case["xdr"].as_str().unwrap()).unwrap();
        let result = get_swap_split_result(&value, case["withTrustline"].as_bool().unwrap());
        if case["error"] == true {
            assert!(result.is_err(), "{}", case["name"])
        } else {
            assert_eq!(
                result.unwrap().to_string(),
                case["expected"],
                "{}",
                case["name"]
            )
        }
    }
}

struct ConfigRpc {
    protocol: Value,
    network: Network,
    entries: Value,
}

impl ConfigRpc {
    fn new(protocol: u32) -> Self {
        Self {
            protocol: json!(protocol),
            network: NET,
            entries: config(protocol),
        }
    }
    fn load(self) -> Result<SwapResourceLimits, Error> {
        AquariusClient::with_transport(NET, NET.endpoints(), self).load_swap_resource_limits()
    }
}

impl Transport for ConfigRpc {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        assert_eq!(url, NET.endpoints().rpc);
        let req = body.unwrap();
        let result = match req["method"].as_str().unwrap() {
            "getNetwork" => {
                json!({"passphrase":self.network.passphrase(),"protocolVersion":self.protocol})
            }
            "getLedgerEntries" => {
                assert_eq!(
                    self.network, NET,
                    "mismatched network must stop before fetching settings"
                );
                let version = self
                    .protocol
                    .as_u64()
                    .unwrap_or_else(|| self.protocol.as_str().unwrap().parse().unwrap());
                assert!((20..=30).contains(&version));
                let keys: Vec<_> = config(version as u32)["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["key"].clone())
                    .collect();
                assert_eq!(req["params"]["keys"], json!(keys));
                self.entries.clone()
            }
            _ => panic!("unexpected RPC call"),
        };
        Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
    }
}

#[test]
fn shared_protocol_settings_match_requested_keys_even_if_reordered() {
    assert_eq!(NET.passphrase(), FIXTURE["networkPassphrase"]);
    for case in FIXTURE["configurationCases"].as_array().unwrap() {
        let protocol = case["protocol"].as_u64().unwrap() as u32;
        let mut rpc = ConfigRpc::new(protocol);
        rpc.entries["entries"].as_array_mut().unwrap().reverse();
        let result = rpc.load();
        if case["error"] == true {
            assert!(result.is_err(), "{case}");
            continue;
        }
        let limits = result.unwrap();
        assert_eq!(limits.protocol_version, protocol);
        assert_eq!(limits.network, NET);
        assert_eq!(limits.latest_ledger, 1);
        assert_eq!(limits.instructions, 1000);
        assert_eq!(limits.disk_read_bytes, 2000);
        assert_eq!(limits.write_bytes, 1000);
        assert_eq!(limits.transaction_size_bytes, 100_000);
        assert_eq!(limits.events_and_return_bytes, 1024);
        assert_eq!(
            limits.footprint_entries,
            case["footprint"].as_u64().map(|n| n as u32)
        );
        let mut as_text = ConfigRpc::new(protocol);
        as_text.protocol = json!(protocol.to_string());
        assert_eq!(as_text.load().unwrap(), limits);
    }
    assert!(ConfigRpc::new(19).load().is_err());
}

#[test]
fn shared_network_and_malformed_settings_are_rejected() {
    for case in FIXTURE["configurationErrors"].as_array().unwrap() {
        let mut rpc = ConfigRpc::new(29);
        let entries = rpc.entries["entries"].as_array_mut().unwrap();
        match case.as_str().unwrap() {
            "missing" => entries.clear(),
            "duplicate" => entries.push(entries[0].clone()),
            "wrong_entry" => entries[0]["xdr"] = entries[1]["xdr"].clone(),
            "invalid_ledger" => rpc.entries["latestLedger"] = json!(0),
            "wrong_network" => rpc.network = Network::Mainnet,
            _ => panic!("unknown fixture {case}"),
        }
        assert!(rpc.load().is_err(), "{case}");
    }
    for index in [0, 2] {
        let mut response: LedgerEntries = serde_json::from_value(config(29)).unwrap();
        let encoded = &mut response.entries[index].xdr;
        let mut data: LedgerEntryData = from_base64(encoded).unwrap();
        match &mut data {
            LedgerEntryData::ConfigSetting(ConfigSettingEntry::ContractComputeV0(cpu)) => {
                cpu.tx_max_instructions = 0
            }
            LedgerEntryData::ConfigSetting(ConfigSettingEntry::ContractBandwidthV0(bandwidth)) => {
                bandwidth.tx_max_size_bytes = 0
            }
            _ => panic!("wrong setting"),
        }
        *encoded = to_base64(&data);
        assert!(
            SwapResourceLimits::from_entries(NET, 29, &response).is_err(),
            "zero limit for index {index}"
        );
    }
}

#[test]
fn fee_bump_size_includes_room_for_both_signature_lists() {
    use aquarius_sdk::{
        scval::to_xdr,
        xdr::{FeeBumpTransactionEnvelope, FeeBumpTransactionInnerTx},
    };
    let TransactionEnvelope::Tx(inner) = transaction() else {
        panic!()
    };
    let remaining = 40 - inner.signatures.len();
    let mut bump = FeeBumpTransactionEnvelope::default();
    bump.tx.inner_tx = FeeBumpTransactionInnerTx::Tx(inner);
    let envelope = TransactionEnvelope::TxFeeBump(bump);
    let size = (to_xdr(&envelope).len() + remaining * 72) as u32;
    let (events, value) = invocation();
    let mut current = limits(29);
    current.transaction_size_bytes = size;
    assert_swap_resources(&envelope, NET, &events, &value, &current).unwrap();
    current.transaction_size_bytes -= 1;
    assert!(matches!(
        assert_swap_resources(&envelope, NET, &events, &value, &current),
        Err(Error::ResourceLimit { resource: "transaction size", used, .. }) if used == u64::from(size)
    ));
}

#[test]
fn shared_meter_limits_accept_equality_and_report_exact_excess() {
    let tx = transaction();
    let (events, value) = invocation();
    let default = limits(29);
    assert!(assert_swap_resources(&tx, Network::Mainnet, &events, &value, &default).is_err());
    for case in FIXTURE["cases"].as_array().unwrap() {
        let mut current = default;
        let field = case["field"].as_str().unwrap();
        let limit = case["limit"].as_u64().unwrap() as u32;
        let measured = FIXTURE["meters"][field].as_u64().unwrap();
        match field {
            "instructions" => current.instructions = limit.into(),
            "diskReadBytes" => current.disk_read_bytes = limit,
            "writeBytes" => current.write_bytes = limit,
            "diskReadEntries" => current.disk_read_entries = limit,
            "writeEntries" => current.write_entries = limit,
            "transactionSizeBytes" => current.transaction_size_bytes = limit,
            "eventsAndReturnBytes" => current.events_and_return_bytes = limit,
            "footprintEntries" => current.footprint_entries = Some(limit),
            _ => panic!("unknown meter {field}"),
        }
        let result = assert_swap_resources(&tx, NET, &events, &value, &current);
        if case["ok"] == true {
            result.unwrap();
        } else {
            let Err(Error::ResourceLimit {
                used,
                limit: maximum,
                ..
            }) = result
            else {
                panic!("expected resource failure {case}")
            };
            assert_eq!(used, measured, "{field}");
            assert_eq!(maximum, u64::from(limit), "{field}");
        }
    }
}

#[test]
fn shared_archive_cases_distinguish_malformed_indices_and_real_limits() {
    let (events, value) = invocation();
    for case in FIXTURE["footprintCases"].as_array().unwrap() {
        let tx = from_base64(case["transactionXdr"].as_str().unwrap()).unwrap();
        let mut current = limits(case["protocol"].as_u64().unwrap() as u32);
        current.disk_read_entries = case["limit"].as_u64().unwrap() as u32;
        let result = assert_swap_resources(&tx, NET, &events, &value, &current);
        let name = case["name"].as_str().unwrap();
        if case["ok"] == true {
            result.unwrap();
        } else if matches!(
            name,
            "duplicate archived index"
                | "out of range archived index"
                | "pre23 rejects archived extension"
        ) {
            assert!(matches!(result, Err(Error::Invalid(_))), "{name}");
        } else {
            assert!(
                matches!(
                    result,
                    Err(Error::ResourceLimit {
                        resource: "disk read entries",
                        ..
                    })
                ),
                "{name}"
            );
        }
    }
}

#[test]
fn authorization_check_binds_source_operation_and_all_invocation_arguments() {
    let source =
        stellar_strkey::ed25519::PublicKey::from_string(FIXTURE["source"].as_str().unwrap())
            .unwrap()
            .0;
    let quote = plan("diamond");
    let minimum = PLANS["plans"]["diamond"]["response"]["amount_out_min"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let op = swap_operation(NET.router(), source, &quote, SwapKind::Split, minimum).unwrap();
    assert_eq!(to_base64(&op), FIXTURE["operationXdr"]);
    let tx = transaction();
    assert_swap_authorization(&tx, &source, &op).unwrap();
    assert!(assert_swap_authorization(&tx, &[7; 32], &op).is_err());
    let mutate = |f: fn(&mut Operation)| {
        let TransactionEnvelope::Tx(mut v1) = transaction() else {
            panic!()
        };
        let mut ops = v1.tx.operations.to_vec();
        f(&mut ops[0]);
        v1.tx.operations = ops.try_into().unwrap();
        assert_swap_authorization(&TransactionEnvelope::Tx(v1), &source, &op)
    };
    assert!(
        mutate(|op| op.source_account = Some(MuxedAccount::Ed25519(Uint256([7; 32])))).is_err()
    );
    assert!(
        mutate(|op| {
            let OperationBody::InvokeHostFunction(host) = &mut op.body else {
                panic!()
            };
            host.auth = Default::default();
        })
        .is_err()
    );
    assert!(
        mutate(|op| {
            let OperationBody::InvokeHostFunction(host) = &mut op.body else {
                panic!()
            };
            let mut auth = host.auth.to_vec();
            let SorobanAuthorizedFunction::ContractFn(root) = &mut auth[0].root_invocation.function
            else {
                panic!()
            };
            let mut args = root.args.to_vec();
            args[5] = u128_val(42);
            root.args = args.try_into().unwrap();
            host.auth = auth.try_into().unwrap();
        })
        .is_err()
    );
    let TransactionEnvelope::Tx(mut v1) = tx else {
        panic!()
    };
    v1.tx.operations = vec![op.clone(), op.clone()].try_into().unwrap();
    assert!(assert_swap_authorization(&TransactionEnvelope::Tx(v1.clone()), &source, &op).is_err());
    v1.tx.ext = TransactionExt::V0;
    assert!(
        assert_swap_resources(
            &TransactionEnvelope::Tx(v1),
            NET,
            &[],
            &ScVal::Void,
            &limits(29)
        )
        .is_err()
    );
}

fn resource_error() -> Error {
    Error::ResourceLimit {
        resource: "instructions",
        used: 1001,
        limit: 1000,
    }
}

#[test]
fn shared_retry_policy_is_bounded_and_only_applies_before_submission() {
    let cases: Value =
        serde_json::from_str(include_str!("../../testdata/resource-retry.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let routes: Vec<_> = case["plans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| plan(value.as_str().unwrap()))
            .collect();
        let minimum = case["minimum"].as_str().unwrap_or("1").parse().unwrap();
        let failures = case["failures"].as_array().unwrap();
        let mut prepared = 0;
        let mut queries = vec![];
        let mut events = vec![];
        let result = prepare_swap_with_resource_retry(
            &routes[0],
            minimum,
            |candidate| {
                assert_eq!(candidate, &routes[prepared]);
                let failure = failures.get(prepared).and_then(Value::as_str);
                prepared += 1;
                match failure {
                    Some("submitted") => Err(Error::Failed {
                        hash: "ab".repeat(32),
                        failure: ContractFailure::ResourceLimit,
                    }),
                    Some("resource") => Err(resource_error()),
                    Some("other") => Err(Error::Transport(TransportError::Connection)),
                    None => Ok("unsigned"),
                    _ => panic!("unknown fixture failure"),
                }
            },
            |budget| {
                queries.push(budget);
                Ok(routes[1].clone())
            },
            |event| {
                events.push((event.budget_bps, event.outcome, event.error.is_some()));
            },
        );
        assert_eq!(prepared as u64, case["prepared"], "{name}");
        assert_eq!(
            queries,
            vec![5000; case["queries"].as_u64().unwrap() as usize],
            "{name}"
        );
        match case["error"].as_str() {
            Some("resource") => {
                assert!(matches!(result, Err(Error::ResourceLimit { .. })), "{name}")
            }
            Some("submitted") => assert!(
                matches!(
                    result,
                    Err(Error::Failed {
                        failure: ContractFailure::ResourceLimit,
                        ..
                    })
                ),
                "{name}"
            ),
            Some("other") => assert!(
                matches!(result, Err(Error::Transport(TransportError::Connection))),
                "{name}"
            ),
            Some("slippage") => assert!(matches!(result, Err(Error::BelowMinimum)), "{name}"),
            Some(_) => panic!("unknown retry outcome"),
            None => {
                let output = result.unwrap();
                assert_eq!(output.prepared, "unsigned");
                assert_eq!(output.budget_bps, case["budget"], "{name}");
                assert_eq!(&output.plan, routes.last().unwrap(), "{name}");
            }
        }
        let expected = match failures.first().and_then(Value::as_str) {
            None => vec![(7000, RetryOutcome::Prepared, false)],
            Some("resource") => {
                let last = if routes[0] == routes[1] {
                    RetryOutcome::UnchangedRoute
                } else if routes[1].amount_out < minimum {
                    RetryOutcome::BelowMinimum
                } else if failures.len() > 1 {
                    RetryOutcome::ResourceLimit
                } else {
                    RetryOutcome::Prepared
                };
                vec![
                    (7000, RetryOutcome::ResourceLimit, true),
                    (5000, last, last == RetryOutcome::ResourceLimit),
                ]
            }
            _ => vec![],
        };
        assert_eq!(events, expected, "{name}");
    }
}

#[test]
fn reprice_of_same_route_changed_input_or_failed_requote_cannot_trigger_an_extra_simulation() {
    let original = plan("parallel");
    let mut repriced = original.clone();
    repriced.stages[0][0].amount_out += 1;
    repriced.amount_out += 1;
    let mut changed = plan("single");
    changed.amount_in += 1;
    changed.stages[0][0].amount_in += 1;
    for fallback in [
        Ok(repriced),
        Ok(changed),
        Err(Error::Transport(TransportError::Connection)),
    ] {
        let mut attempts = 0;
        let mut events = vec![];
        let result = prepare_swap_with_resource_retry(
            &original,
            1,
            |_| {
                attempts += 1;
                Err::<(), _>(resource_error())
            },
            |_| fallback,
            |e| events.push(e.outcome),
        );
        assert_eq!(attempts, 1);
        assert_eq!(events[0], RetryOutcome::ResourceLimit);
        match result {
            Err(Error::Transport(_)) => assert_eq!(events[1], RetryOutcome::QuoteFailed),
            Err(Error::ResourceLimit { .. }) => assert_eq!(events[1], RetryOutcome::UnchangedRoute),
            Err(Error::Route(_)) => assert_eq!(events.len(), 1),
            _ => panic!("expected a retry error"),
        }
    }
    assert!(
        prepare_swap_with_resource_retry::<()>(
            &original,
            0,
            |_| panic!(),
            |_| panic!(),
            |_| panic!()
        )
        .is_err()
    );
}

#[test]
fn telemetry_cannot_invalidate_a_successful_preparation() {
    let original = plan("single");
    let result = prepare_swap_with_resource_retry(
        &original,
        1,
        |_| Ok("unsigned"),
        |_| panic!(),
        |_| panic!("observer failure"),
    );
    assert_eq!(result.unwrap().prepared, "unsigned");
}

#[test]
fn adaptive_swap_keeps_net_guard_and_transfer_authorization_across_resource_retry() {
    use aquarius_sdk::{
        Amount, Asset, Headroom, SwapRequest, TxOptions,
        swap::{ReceiveTrustline, swap_operation_with_trustline},
        xdr::SorobanTransactionData,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SOURCE: [u8; 32] = [42; 32];
    struct Api {
        fee: Option<ProviderFeeConfig>,
        next: AtomicUsize,
    }

    impl Transport for Api {
        fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
            let req = body.unwrap();
            let step = self.next.fetch_add(1, Ordering::Relaxed);
            assert!(step < 8, "only two preparation attempts are allowed");
            let (budget, route, instructions) = if step < 4 {
                (7000, "parallel", 1001)
            } else {
                (5000, "single", 1000)
            };
            let result = match step % 4 {
                0 => {
                    assert_eq!(url, format!("{}/find-path-split/", NET.endpoints().api));
                    assert_eq!(req["amount"], PLANS["request"]["amount"]);
                    assert_eq!(
                        req["token_in_address"],
                        PLANS["request"]["token_in_address"]
                    );
                    assert_eq!(
                        req["token_out_address"],
                        PLANS["request"]["token_out_address"]
                    );
                    assert_eq!(req["resource_budget_bps"], budget);
                    return Ok(PLANS["plans"][route]["response"].clone());
                }
                1 => {
                    assert_eq!(req["method"], "simulateTransaction");
                    assert_eq!(req["params"]["authMode"], "enforce");
                    let tx = from_base64(req["params"]["transaction"].as_str().unwrap()).unwrap();
                    let minimum =
                        get_swap_minimum(plan("parallel").amount_out, "5", self.fee.as_ref())
                            .unwrap();
                    let candidate = plan(route);
                    let (op, output) = if let Some(provider) = &self.fee {
                        (
                            provider
                                .build_swap_split_operation(
                                    NET,
                                    SOURCE,
                                    &candidate,
                                    minimum,
                                    Some(("AQUA", NET.reward_issuer())),
                                )
                                .unwrap(),
                            provider.net_amount(candidate.amount_out).unwrap(),
                        )
                    } else {
                        let trust = ReceiveTrustline {
                            passphrase: NET.passphrase(),
                            code: "AQUA",
                            issuer: NET.reward_issuer(),
                        };
                        (
                            swap_operation_with_trustline(
                                NET.router(),
                                SOURCE,
                                &candidate,
                                SwapKind::Split,
                                minimum,
                                trust,
                            )
                            .unwrap(),
                            candidate.amount_out,
                        )
                    };
                    assert_swap_authorization(&tx, &SOURCE, &op).unwrap();
                    let mut data = SorobanTransactionData::default();
                    data.resources.instructions = instructions;
                    json!({"latestLedger":55,"minResourceFee":"100","events":[],"transactionData":to_base64(&data),
                        "results":[{"auth":[],"xdr":to_base64(&u128_val(output))}]})
                }
                2 => {
                    assert_eq!(req["method"], "getNetwork");
                    json!({"passphrase":NET.passphrase(),"protocolVersion":29})
                }
                _ => {
                    assert_eq!(req["method"], "getLedgerEntries");
                    config(29)
                }
            };
            assert_eq!(url, NET.endpoints().rpc);
            Ok(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
        }
    }

    let options = TxOptions {
        source: SOURCE,
        sequence: 123,
        base_fee: 100,
        max_time: 2_000_000_000,
    };
    for fee in [
        None,
        Some(ProviderFeeConfig::new(Contract([8; 32]), 30, 10_000).unwrap()),
    ] {
        let transport = Api {
            fee: fee.clone(),
            next: AtomicUsize::new(0),
        };
        let client = AquariusClient::with_transport(NET, NET.endpoints(), transport).with_headroom(
            Headroom {
                instructions: 0.0,
                resource_fee: 0.0,
            },
        );
        let mut request = SwapRequest::new(
            Asset::Native,
            Asset::classic("AQUA", NET.reward_issuer()),
            Amount::ExactIn(plan("parallel").amount_in),
        );
        request.provider_fee = fee;
        request.slippage_bps = 500;
        let result = client.prepare_adaptive_swap(&request, &options).unwrap();
        assert_eq!(result.budget_bps, 5000);
        assert_eq!(result.plan, plan("single"));
        limits(29).check_prepared(&result.prepared).unwrap();
    }
}
