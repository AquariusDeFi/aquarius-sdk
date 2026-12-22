//! Exercise the full client with an offline wallet and scripted Stellar replies.
use aquarius_sdk::{
    Amount, AquariusClient, Asset, Contract, Error, Headroom, Hop, LimitOrderRecord, Network, Plan,
    PreparedSwap, RouteFormat, Signer, SwapRequest, XLM,
    address::hex,
    batch::BatchCall,
    network::{address_strkey, network_id},
    order::RecordContext,
    parse_limit_order_record,
    prepare::ContractFailure,
    scval::{self, from_base64, to_base64, u128_val},
    transaction_return_value,
    transport::{Transport, TransportError},
    tx::{account, transaction_hash},
    xdr::*,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const NET: Network = Network::Testnet;
const SOURCE: [u8; 32] = [77; 32];
const TIMEOUT: Duration = Duration::from_secs(8);
fn key() -> String {
    address_strkey(&account(&SOURCE))
}
fn token() -> Asset {
    Asset::classic("AQUA", NET.reward_issuer())
}

#[test]
fn shared_protocol_envelopes_addresses_and_return_values() {
    let data: Value =
        serde_json::from_str(include_str!("../../testdata/protocol_30.json")).unwrap();
    let network = network_id(data["network_passphrase"].as_str().unwrap());
    for row in data["envelopes"].as_array().unwrap() {
        let TransactionEnvelope::Tx(v) = from_base64(row["xdr"].as_str().unwrap()).unwrap() else {
            panic!()
        };
        assert_eq!(hex(&transaction_hash(&v.tx, &network)), row["hash"]);
    }
    for row in data["transaction_meta"].as_array().unwrap() {
        let value = transaction_return_value(row["xdr"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(to_base64(&value), row["return_value_xdr"]);
    }
    for row in data["addresses"].as_array().unwrap() {
        let value: ScAddress = from_base64(row["sc_address_xdr"].as_str().unwrap()).unwrap();
        assert_eq!(address_strkey(&value), row["address"]);
    }
    aquarius_sdk::rpc::Simulation::parse(data["rpc_simulation"].clone()).unwrap();
}

#[derive(Default)]
struct Wallet {
    calls: Mutex<Vec<Transaction>>,
    change_body: bool,
}
fn decode(s: &str) -> TransactionV1Envelope {
    let TransactionEnvelope::Tx(v) = from_base64(s).unwrap() else {
        panic!()
    };
    v
}
impl Signer for Wallet {
    fn account(&self) -> [u8; 32] {
        SOURCE
    }
    fn sign_transaction(&self, unsigned: &str, network: Network) -> Result<String, Error> {
        assert_eq!(network, NET);
        let mut v = decode(unsigned);
        assert!(v.signatures.is_empty());
        self.calls.lock().unwrap().push(v.tx.clone());
        if self.change_body {
            v.tx.fee += 1;
        }
        v.signatures = vec![DecoratedSignature {
            hint: SignatureHint([0; 4]),
            signature: Signature(vec![1; 64].try_into().unwrap()),
        }]
        .try_into()
        .unwrap();
        Ok(to_base64(&TransactionEnvelope::Tx(v)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Success,
    Restore,
    BadSequence,
    Congestion,
    Dropped,
    NoDiagnostics,
    Slippage,
    Batch,
    Friendbot,
    Adaptive,
    MissingEvents,
    Fill,
    ChangedRecipient,
}
#[derive(Default)]
struct State {
    quotes: usize,
    simulations: usize,
    sent: Vec<Transaction>,
    loads: i64,
    observed: usize,
}
struct Mock {
    flow: Flow,
    state: Arc<Mutex<State>>,
}
fn client(flow: Flow) -> (AquariusClient, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State::default()));
    let client = AquariusClient::with_transport(
        NET,
        NET.endpoints(),
        Mock {
            flow,
            state: state.clone(),
        },
    )
    .with_headroom(Headroom {
        instructions: 0.0,
        resource_fee: 0.5,
    });
    (client, state)
}
fn simulation_response(value: ScVal) -> Value {
    json!({"latestLedger":150,"transactionData":to_base64(&SorobanTransactionData::default()),"minResourceFee":"1000","events":[],
        "results":[{"auth":[],"xdr":to_base64(&value)}]})
}

impl Transport for Mock {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let mut state = self.state.lock().unwrap();
        let endpoints = NET.endpoints();
        if url.starts_with("https://friendbot.stellar.org/") {
            assert_eq!(self.flow as u8, Flow::Friendbot as u8);
            assert!(url.ends_with(&key()));
            state.observed += 1;
            return Ok(json!({}));
        }
        if url.starts_with(&endpoints.horizon) {
            assert_eq!(url, format!("{}/accounts/{}", endpoints.horizon, key()));
            return Ok(json!({"account_id":key(),"balances":[]}));
        }
        let body = body.unwrap();
        if url == format!("{}/find-path-split/", endpoints.api) {
            let data: Value =
                serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap();
            assert_eq!(
                body["token_in_address"],
                data["request"]["token_in_address"]
            );
            assert_eq!(
                body["token_out_address"],
                data["request"]["token_out_address"]
            );
            assert_eq!(body["amount"], data["request"]["amount"]);
            let name = if matches!(self.flow, Flow::Adaptive | Flow::MissingEvents) {
                let initial = state.quotes == 0;
                assert_eq!(
                    body["resource_budget_bps"],
                    if initial { 7000 } else { 5000 }
                );
                if initial { "parallel" } else { "single" }
            } else {
                "single"
            };
            state.quotes += 1;
            return Ok(data["plans"][name]["response"].clone());
        }
        assert_eq!(url, endpoints.rpc);
        let params = &body["params"];
        let result = match body["method"].as_str().unwrap() {
            "getHealth" => json!({"latestLedger":153}),
            "getLatestLedger" => json!({"sequence":152}),
            "getNetwork" => json!({"protocolVersion":"29","passphrase":NET.passphrase()}),
            "getLedgerEntries" if matches!(self.flow, Flow::Adaptive | Flow::MissingEvents) => {
                let data: Value =
                    serde_json::from_str(include_str!("../../testdata/split-resources.json"))
                        .unwrap();
                data["configs"]["29"].clone()
            }
            "getLedgerEntries" => {
                let ScAddress::Account(account_id) = account(&SOURCE) else {
                    panic!()
                };
                let entry = LedgerEntryData::Account(AccountEntry {
                    account_id,
                    seq_num: SequenceNumber(10 + state.loads),
                    ..Default::default()
                });
                state.loads += 1;
                json!({"entries":[{"key":params["keys"][0],"xdr":to_base64(&entry),"lastModifiedLedgerSeq":100}],"latestLedger":151})
            }
            "simulateTransaction" => {
                state.simulations += 1;
                let tx = decode(params["transaction"].as_str().unwrap()).tx;
                let OperationBody::InvokeHostFunction(host) = &tx.operations[0].body else {
                    panic!()
                };
                if self.flow != Flow::Batch {
                    assert_eq!(params["authMode"], "enforce");
                    if matches!(self.flow, Flow::Fill | Flow::ChangedRecipient) {
                        let record = fill_order();
                        assert_eq!(
                            host.auth.as_slice(),
                            std::slice::from_ref(record.authorization().unwrap())
                        );
                    } else {
                        // One trust approval and one bounded transfer.
                        assert_eq!(host.auth[0].root_invocation.sub_invocations.len(), 2);
                    }
                }
                match (self.flow, state.simulations) {
                    (Flow::Fill | Flow::ChangedRecipient, _) => {
                        simulation_response(fill_receipt(SOURCE, 905))
                    }
                    (Flow::MissingEvents, _) => {
                        let mut reply = simulation_response(u128_val(100_000_000_000_000));
                        reply.as_object_mut().unwrap().remove("events");
                        reply
                    }
                    (Flow::Restore, 1) => {
                        json!({"latestLedger":150,"restorePreamble":{"transactionData":to_base64(&SorobanTransactionData::default()),"minResourceFee":"100"}})
                    }
                    (Flow::Slippage, 1) => {
                        json!({"latestLedger":150,"error":"HostError: Error(Contract, #2006)"})
                    }
                    (Flow::Batch | Flow::Adaptive, 1) => {
                        json!({"latestLedger":150,"error":"HostError: Error(Budget, ExceededLimit)"})
                    }
                    (Flow::Batch, n) => {
                        json!({"latestLedger":150,"results":[{"xdr":to_base64(&aquarius_sdk::scval::vec(vec![ScVal::U32(n as u32)]))}]})
                    }
                    _ => simulation_response(u128_val(100_000_000_000_000)),
                }
            }
            "sendTransaction" => {
                let env = decode(params["transaction"].as_str().unwrap());
                assert_eq!(env.signatures.len(), 1);
                let hash = hex(&transaction_hash(&env.tx, &network_id(NET.passphrase())));
                state.sent.push(env.tx);
                match (self.flow, state.sent.len()) {
                    (Flow::Dropped, _) => return Err(TransportError::Connection),
                    (Flow::Congestion, 1) => json!({"status":"TRY_AGAIN_LATER","hash":hash}),
                    (Flow::BadSequence, 1) => {
                        let rejected = TransactionResult {
                            result: TransactionResultResult::TxBadSeq,
                            ..Default::default()
                        };
                        json!({"status":"ERROR","hash":hash,"errorResultXdr":to_base64(&rejected)})
                    }
                    _ => json!({"status":"PENDING","hash":hash}),
                }
            }
            "getTransaction" => {
                let sent = state.sent.last().unwrap();
                assert_eq!(
                    params["hash"],
                    hex(&transaction_hash(sent, &network_id(NET.passphrase())))
                );
                if self.flow == Flow::NoDiagnostics {
                    json!({"status":"FAILED","ledger":152,"txHash":params["hash"]})
                } else {
                    let meta = TransactionMeta::V4(TransactionMetaV4 {
                        soroban_meta: Some(SorobanTransactionMetaV2 {
                            return_value: Some(match self.flow {
                                Flow::Fill => fill_receipt(SOURCE, 903),
                                Flow::ChangedRecipient => fill_receipt([99; 32], 903),
                                _ => u128_val(99_999_999_999_999),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    json!({"status":"SUCCESS","ledger":152,"txHash":params["hash"],"resultMetaXdr":to_base64(&meta)})
                }
            }
            name => panic!("unexpected call {name}"),
        };
        Ok(json!({"id":body["id"],"jsonrpc":"2.0","result":result}))
    }
}

fn prepared_swap(client: &AquariusClient, wallet: &Wallet) -> PreparedSwap {
    let quote = client
        .quote_split(NET.native(), NET.reward_token(), 200_000_000_003, 100)
        .unwrap();
    let options = client.options_for_signer(wallet, TIMEOUT).unwrap();
    client
        .prepare_swap_with_trustline(&quote, &options, "AQUA", NET.reward_issuer())
        .unwrap()
}

#[test]
fn execute_confirms_the_signed_transaction() {
    let (client, state) = client(Flow::Success);
    let wallet = Wallet::default();
    let prepared = prepared_swap(&client, &wallet);
    let confirmed = client.execute(&prepared, &wallet, TIMEOUT).unwrap();
    assert_eq!(confirmed.hash, prepared.hash());
    assert_eq!(confirmed.ledger, 152);
    assert_eq!(confirmed.return_value, Some(u128_val(99_999_999_999_999)));
    assert_eq!(wallet.calls.lock().unwrap().len(), 1);
    assert_eq!(state.lock().unwrap().sent, [prepared.transaction().clone()]);
}

#[test]
fn lost_admission_response_retains_the_original_hash_without_resigning() {
    let (client, state) = client(Flow::Dropped);
    let wallet = Wallet::default();
    let prepared = prepared_swap(&client, &wallet);
    let error = client.execute(&prepared, &wallet, TIMEOUT).unwrap_err();
    assert!(matches!(error, Error::UnknownSubmission(ref hash) if *hash == hex(&prepared.hash())));
    assert_eq!(wallet.calls.lock().unwrap().len(), 1);
    assert_eq!(state.lock().unwrap().sent, [prepared.transaction().clone()]);
}

fn fill_order() -> LimitOrderRecord {
    let data: Value =
        serde_json::from_str(include_str!("../../testdata/limit_order_auto_trust.json")).unwrap();
    let settlement = data["settlement_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    parse_limit_order_record(&data, &RecordContext::new(NET.passphrase(), settlement)).unwrap()
}

fn fill_receipt(recipient: [u8; 32], output: u128) -> ScVal {
    let record = fill_order();
    scval::structure(vec![
        ("maker_buy_delta_before_reward", u128_val(output)),
        ("order_id", scval::bytes(record.id())),
        ("reward_to", ScVal::Address(account(&recipient))),
        ("reward_xlm", u128_val(record.order().executor_reward_xlm)),
        ("router_output", u128_val(output)),
    ])
}

#[test]
fn fill_uses_the_confirmed_payout_and_rejects_a_changed_reward_recipient() {
    let record = fill_order();
    let token_in = record.order().sell_contract().unwrap();
    let token_out = record.order().buy_contract().unwrap();
    let mut tokens = [token_in, token_out];
    tokens.sort();
    let hop = Hop {
        pool: Contract([6; 32]),
        pool_tokens: tokens.into(),
        pool_index: Some([7; 32]),
        token_in,
        token_out,
    };
    let plan = Plan::direct(hop, record.order().sell_amount, 905);
    for flow in [Flow::Fill, Flow::ChangedRecipient] {
        let (client, state) = client(flow);
        let client = client.with_settlement(record.settlement(), RouteFormat::Typed);
        let wallet = Wallet::default();
        let result = client.fill(&record, &plan, &wallet, TIMEOUT);
        let state = state.lock().unwrap();
        assert_eq!((state.simulations, state.sent.len()), (1, 1));
        assert_eq!(wallet.calls.lock().unwrap().len(), 1);
        let hash = transaction_hash(&state.sent[0], &network_id(NET.passphrase()));
        if flow == Flow::Fill {
            let fill = result.unwrap();
            assert_eq!(fill.hash, hash);
            assert_eq!(fill.ledger, 152);
            assert_eq!(fill.receipt.order_id, *record.id());
            assert_eq!(fill.receipt.reward_to, key());
            // The final fill paid less than the valid simulation preview.
            assert_eq!(fill.receipt.router_output, 903);
        } else {
            assert!(matches!(result, Err(Error::InvalidConfirmation(id)) if id == hex(&hash)));
        }
    }
}

fn request() -> SwapRequest {
    let mut request = SwapRequest::new(XLM, token(), Amount::ExactIn(200_000_000_003));
    request.retries = 2;
    request
}

#[test]
fn confirmed_payout_replaces_simulation_and_next_ledger_uses_confirmation() {
    let (client, state) = client(Flow::Success);
    let result = client
        .swap(&request(), &Wallet::default(), TIMEOUT)
        .unwrap();
    assert_eq!(result.amount_out, 99_999_999_999_999);
    assert_eq!(result.amount_in, 200_000_000_003);
    assert_eq!(result.ledger, 152);
    assert_eq!(client.wait_for_next_ledger(None, TIMEOUT).unwrap(), 153);
    assert_eq!(client.latest_ledger().unwrap(), 152);
    assert_eq!(state.lock().unwrap().sent.len(), 1);
}

#[test]
fn one_restore_reloads_sequence_and_preserves_the_swap() {
    let (client, state) = client(Flow::Restore);
    let wallet = Wallet::default();
    client.swap(&request(), &wallet, TIMEOUT).unwrap();
    let state = state.lock().unwrap();
    assert_eq!(
        (
            state.quotes,
            state.simulations,
            state.loads,
            state.sent.len()
        ),
        (1, 2, 2, 2)
    );
    assert!(matches!(
        state.sent[0].operations[0].body,
        OperationBody::RestoreFootprint(_)
    ));
    assert_eq!(state.sent[0].fee, 100_150);
    assert_eq!(state.sent[1].seq_num.0, 12);
}

#[test]
fn a_requote_only_follows_identified_slippage() {
    let (a, state) = client(Flow::Slippage);
    a.swap(&request(), &Wallet::default(), TIMEOUT).unwrap();
    assert_eq!(state.lock().unwrap().quotes, 2);
    for flow in [Flow::NoDiagnostics, Flow::Dropped] {
        let (a, state) = client(flow);
        let e = a.swap(&request(), &Wallet::default(), TIMEOUT).unwrap_err();
        assert!(e.transaction_hash().is_some());
        if flow == Flow::NoDiagnostics {
            assert_eq!(e.contract_failure(), Some(ContractFailure::Unclassified))
        }
        let state = state.lock().unwrap();
        assert_eq!((state.quotes, state.sent.len()), (1, 1));
    }
}

#[test]
fn admission_retries_preserve_body_and_signature_scope() {
    for flow in [Flow::Congestion, Flow::BadSequence] {
        let (a, state) = client(flow);
        let wallet = Wallet::default();
        let prepared = prepared_swap(&a, &wallet);
        let confirmed = a.execute(&prepared, &wallet, TIMEOUT).unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.sent.len(), 2);
        assert_eq!(
            confirmed.hash,
            transaction_hash(&state.sent[1], &network_id(NET.passphrase()))
        );
        let mut expected = state.sent[0].clone();
        if flow == Flow::BadSequence {
            expected.seq_num.0 += 1
        }
        assert_eq!(state.sent[1], expected);
        assert_eq!(
            wallet.calls.lock().unwrap().len(),
            if flow == Flow::Congestion { 1 } else { 2 }
        );
    }
}

#[test]
fn wallet_body_changes_fail_before_admission() {
    let (a, state) = client(Flow::Success);
    let wallet = Wallet {
        change_body: true,
        ..Default::default()
    };
    let prepared = prepared_swap(&a, &wallet);
    assert!(matches!(
        a.execute(&prepared, &wallet, TIMEOUT),
        Err(Error::Invalid(_))
    ));
    assert_eq!(wallet.calls.lock().unwrap().len(), 1);
    assert!(state.lock().unwrap().sent.is_empty());
}

#[test]
fn testnet_only_funding_and_classic_trustline_are_explicit() {
    let (a, state) = client(Flow::Friendbot);
    let wallet = Wallet::default();
    a.fund_with_friendbot(&key(), TIMEOUT).unwrap();
    assert_eq!(state.lock().unwrap().observed, 1);
    let main = AquariusClient::with_transport(
        Network::Mainnet,
        NET.endpoints(),
        Mock {
            flow: Flow::Success,
            state: state.clone(),
        },
    );
    assert!(main.fund_with_friendbot(&key(), TIMEOUT).is_err());
    assert!(
        a.ensure_trustline(&XLM, &wallet, TIMEOUT)
            .unwrap()
            .is_none()
    );
    a.ensure_trustline(&token(), &wallet, TIMEOUT)
        .unwrap()
        .unwrap();
    assert!(matches!(
        state.lock().unwrap().sent[0].operations[0].body,
        OperationBody::ChangeTrust(_)
    ));
}

#[test]
fn budget_exceeded_splits_read_batch_in_order() {
    let (a, state) = client(Flow::Batch);
    let call = BatchCall {
        contract: NET.router(),
        method: "version".into(),
        args: vec![],
    };
    assert_eq!(
        a.read_batch(&[call.clone(), call]).unwrap(),
        [ScVal::U32(2), ScVal::U32(3)]
    );
    assert_eq!(state.lock().unwrap().simulations, 3);
}

#[test]
fn adaptive_swap_uses_7000_then_5000_without_submitting() {
    let (a, state) = client(Flow::Adaptive);
    let mut req = request();
    req.slippage_bps = 1000;
    let options = aquarius_sdk::TxOptions {
        source: SOURCE,
        sequence: 11,
        base_fee: 100,
        max_time: 2_000_000_000,
    };
    let result = a.prepare_adaptive_swap(&req, &options).unwrap();
    assert_eq!(result.budget_bps, 5000);
    let state = state.lock().unwrap();
    assert_eq!(
        (state.quotes, state.simulations, state.sent.len()),
        (2, 2, 0)
    );
}

#[test]
fn adaptive_swap_requires_event_data_to_measure_the_resource_budget() {
    let (a, state) = client(Flow::MissingEvents);
    let options = aquarius_sdk::TxOptions {
        source: SOURCE,
        sequence: 11,
        base_fee: 100,
        max_time: 2_000_000_000,
    };
    let result = a.prepare_adaptive_swap(&request(), &options);
    assert!(
        matches!(result, Err(Error::Invalid("missing simulation events"))),
        "{result:?}"
    );
    let state = state.lock().unwrap();
    assert_eq!(
        (state.quotes, state.simulations, state.sent.len()),
        (1, 1, 0)
    );
}

#[test]
fn retry_after_accepts_delay_or_date_but_does_not_invent_a_delay() {
    let now = std::time::UNIX_EPOCH + Duration::from_secs(10);
    let delay = |raw: &str| {
        TransportError::Http {
            status: 429,
            retry_after: Some(raw.into()),
        }
        .retry_delay(now)
    };
    assert_eq!(delay(" 1.5 "), Some(Duration::from_millis(1500)));
    assert_eq!(
        delay("Thu, 01 Jan 1970 00:00:15 GMT"),
        Some(Duration::from_secs(5))
    );
    assert_eq!(delay("Thu, 01 Jan 1970 00:00:00 GMT"), Some(Duration::ZERO));
    for raw in ["-3", "NaN", "inf", "unknown"] {
        assert_eq!(delay(raw), None);
    }
    assert_eq!(TransportError::Connection.retry_delay(now), None);
}
