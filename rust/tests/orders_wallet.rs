//! Exercise the review/sign boundary with a synthetic registry, Horizon and RPC.
use aquarius_sdk::{
    AquariusClient, Asset, Contract, Error, FeeBump, Headroom, Network, RouteFormat, Signer,
    TxOptions,
    address::{hex, parse_hash},
    fee_bump_hash,
    network::network_id,
    order::{OrderStatus, PlacementMode},
    orders::{
        AllowanceLimits, LIMIT_ORDER_MAX_DURATION_SECONDS, OrderIntent, PlacementResult,
        PrepareLimitOrderParams, WalletReceipt, assert_limit_order_signatures,
    },
    scval::{self, as_vec, from_base64, to_base64},
    transport::{Transport, TransportError},
    tx::transaction_hash,
    xdr::{
        AccountEntry, ContractDataEntry, DecoratedSignature, FeeBumpTransactionInnerTx,
        HostFunction, LedgerEntryData, LedgerKey, OperationBody, ScVal, SequenceNumber, Signature,
        SignatureHint, SorobanTransactionData, SorobanTransactionMeta, TransactionEnvelope,
        TransactionMeta, TransactionMetaV3, TransactionV1Envelope,
    },
};
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

const NET: Network = Network::Testnet;
const SETTLEMENT: Contract = Contract([1; 32]);
const GUARD: Contract = Contract([9; 32]);

#[derive(Default)]
struct State {
    requests: AtomicUsize,
    drafts: AtomicUsize,
    published: AtomicUsize,
    reads: AtomicUsize,
    batches: AtomicUsize,
    cancellation: AtomicBool,
    sent: Mutex<Vec<String>>,
    lookups: AtomicUsize,
    lose_confirmation: AtomicBool,
    lose_submission: AtomicBool,
    retry_later: AtomicBool,
    reject: AtomicBool,
    bad_confirmation: AtomicBool,
    changed_fee: AtomicBool,
    changed_grant: AtomicBool,
    issuer_needs_auth: AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Detached,
    Wallet,
    Explicit,
}

struct Registry {
    mode: Mode,
    state: Arc<State>,
    record: Value,
}

fn fixture(mode: Mode) -> Value {
    let raw = if mode == Mode::Detached {
        include_str!("../../testdata/limit_order_auto_trust.json")
    } else {
        include_str!("../../testdata/limit_order_onchain_draft.json")
    };
    serde_json::from_str(raw).unwrap()
}

fn setup(
    mode: Mode,
) -> (
    AquariusClient,
    Arc<State>,
    TxOptions,
    PrepareLimitOrderParams,
) {
    let (client, state, options, intent) = setup_order(mode);
    let params = PrepareLimitOrderParams {
        sell: intent.sell,
        buy: intent.buy,
        sell_amount: intent.sell_amount,
        min_buy_amount: intent.min_buy_amount,
        expires_in_seconds: 500,
    };
    (client, state, options, params)
}

fn setup_explicit() -> (AquariusClient, Arc<State>, TxOptions, OrderIntent) {
    setup_order(Mode::Explicit)
}

fn setup_order(mode: Mode) -> (AquariusClient, Arc<State>, TxOptions, OrderIntent) {
    let record = fixture(mode);
    let source = stellar_strkey::ed25519::PublicKey::from_string(record["maker"].as_str().unwrap())
        .unwrap()
        .0;
    let intent = OrderIntent {
        maker: source,
        sell: record["sell_token"]
            .as_str()
            .unwrap()
            .parse::<Contract>()
            .unwrap()
            .into(),
        buy: if mode == Mode::Detached {
            Asset::classic(
                record["buy_code"].as_str().unwrap(),
                record["buy_issuer"].as_str().unwrap(),
            )
        } else {
            Contract([3; 32]).into()
        },
        sell_amount: 1000,
        min_buy_amount: 900,
        expected_executor_reward_xlm: 5_000_000,
        valid_after_ledger: 100,
        expires_at_ledger: 200,
    };
    let options = TxOptions {
        source,
        sequence: 4,
        base_fee: 100,
        max_time: 2_000_000_000,
    };
    let state = Arc::new(State::default());
    let transport = Registry {
        mode,
        state: state.clone(),
        record,
    };
    let client = AquariusClient::with_transport(NET, NET.endpoints(), transport)
        .with_settlement(SETTLEMENT, RouteFormat::Typed)
        .with_headroom(Headroom {
            instructions: 0.0,
            resource_fee: 0.0,
        });
    (client, state, options, intent)
}

fn submitted(xdr: &str) -> (TransactionV1Envelope, [u8; 32]) {
    let net = network_id(NET.passphrase());
    match from_base64(xdr).unwrap() {
        TransactionEnvelope::Tx(inner) => {
            let hash = transaction_hash(&inner.tx, &net);
            (inner, hash)
        }
        TransactionEnvelope::TxFeeBump(outer) => {
            assert_eq!(outer.signatures.len(), 1);
            let hash = fee_bump_hash(&outer.tx, &net);
            let FeeBumpTransactionInnerTx::Tx(inner) = outer.tx.inner_tx;
            (inner, hash)
        }
        _ => panic!(),
    }
}

impl Registry {
    fn account(&self, url: &str) -> Value {
        let maker = &self.record["maker"];
        if self.mode == Mode::Detached && url.ends_with(self.record["buy_issuer"].as_str().unwrap())
        {
            return json!({"flags":{"auth_required":self.state.issuer_needs_auth.load(Relaxed)}});
        }
        assert!(url.ends_with(maker.as_str().unwrap()));
        let mut signers = vec![json!({"key":maker,"type":"ed25519_public_key","weight":1})];
        if self.mode == Mode::Wallet {
            let key = stellar_strkey::ed25519::PublicKey(wallet_key().verifying_key().to_bytes());
            signers.push(
                json!({"key":key.to_string().as_str(),"type":"ed25519_public_key","weight":1}),
            );
        }
        json!({"account_id":maker,"balances":[],"signers":signers,"thresholds":{"low_threshold":1,"med_threshold":1,"high_threshold":1}})
    }

    fn allowance_storage(&self, params: &Value) -> Value {
        let mut grants = Vec::new();
        let reads = self.state.reads.fetch_add(1, Relaxed);
        for (i, key) in params["keys"].as_array().unwrap().iter().enumerate() {
            let LedgerKey::ContractData(request) = from_base64(key.as_str().unwrap()).unwrap()
            else {
                panic!()
            };
            assert_eq!(as_vec(&request.key).unwrap()[0], scval::symbol("Allowance"));
            let field = if i == 0 {
                "expiration_ledger"
            } else {
                "live_until_ledger"
            };
            let amount = if reads > 0 && self.state.changed_grant.load(Relaxed) {
                16
            } else {
                15
            };
            let data = LedgerEntryData::ContractData(ContractDataEntry {
                contract: request.contract,
                key: request.key,
                durability: request.durability,
                val: scval::structure(vec![
                    ("amount", scval::i128_val(amount)),
                    (field, ScVal::U32(300)),
                ]),
                ..Default::default()
            });
            grants.push(json!({"key":key,"xdr":to_base64(&data),"lastModifiedLedgerSeq":100,"liveUntilLedgerSeq":400}));
        }
        json!({"entries":grants,"latestLedger":101})
    }

    fn simulate(&self, params: &Value) -> Value {
        let TransactionEnvelope::Tx(envelope) =
            from_base64(params["transaction"].as_str().unwrap()).unwrap()
        else {
            panic!()
        };
        let OperationBody::InvokeHostFunction(host) = &envelope.tx.operations[0].body else {
            panic!()
        };
        let HostFunction::InvokeContract(call) = &host.host_function else {
            panic!()
        };
        let write = params["authMode"] == "enforce";
        if write {
            assert_eq!(host.auth.len(), 1)
        }
        let result = match call.function_name.0.as_slice() {
            b"get_max_order_ttl" => ScVal::U32(1000),
            b"get_executor_reward" => {
                scval::u128_val(5_000_000 + u128::from(self.state.changed_fee.load(Relaxed)))
            }
            b"allowance" => scval::i128_val(0),
            b"batch" if !write => scval::vec(vec![scval::i128_val(15); 2]),
            b"batch" => {
                let calls = as_vec(&call.args[1]).unwrap();
                let children = &host.auth[0].root_invocation.sub_invocations;
                self.state.batches.fetch_add(1, Relaxed);
                assert_eq!(children.len(), 3);
                if self.mode == Mode::Explicit {
                    assert_eq!(calls.len(), 3);
                    assert_eq!(call.args[2], ScVal::Bool(false));
                    scval::vec(vec![])
                } else {
                    assert_eq!(calls.len(), 7);
                    for entry in &calls[..4] {
                        let guard = as_vec(entry).unwrap();
                        assert_eq!(guard[0], GUARD.to_sc_val());
                        assert_eq!(guard[1], scval::symbol("assert_result"));
                    }
                    for (i, expected) in [1015, 5_000_015].iter().enumerate() {
                        let approval = as_vec(&calls[4 + i]).unwrap();
                        assert_eq!(approval[1], scval::symbol("approve"));
                        let args = as_vec(&approval[2]).unwrap();
                        assert_eq!(args[2], scval::i128_val(*expected));
                        assert_eq!(args[3], ScVal::U32(300));
                    }
                    assert_eq!(
                        as_vec(&calls[6]).unwrap()[1],
                        scval::symbol("place_contract_order")
                    );
                    scval::vec(vec![ScVal::Void; calls.len()])
                }
            }
            b"cancel" => {
                assert!(write);
                assert_eq!(call.contract_address, SETTLEMENT.to_sc_address());
                assert_eq!(to_base64(&call.args[0]), self.record["order_xdr"]);
                scval::bytes(&parse_hash(self.record["order_id"].as_str().unwrap()).unwrap())
            }
            _ => panic!("unexpected contract method"),
        };
        json!({"latestLedger":101,"minResourceFee":"10","transactionData":to_base64(&SorobanTransactionData::default()),
            "results":[{"xdr":to_base64(&result),"auth":[]}]})
    }
}

impl Transport for Registry {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        self.state.requests.fetch_add(1, Relaxed);
        if url.contains("/accounts/") {
            return Ok(self.account(url));
        }
        if url.contains("/orders/?limit=") {
            assert!(url.contains("&status=FILLED,CANCELLED,EXPIRED&sort=-completed_at"));
            let mut closed = self.record.clone();
            closed["status"] = json!("FILLED");
            closed.as_object_mut().unwrap().remove("authorization_xdr");
            return Ok(json!({"orders":[closed],"next_cursor":"opaque"}));
        }
        let body = body.unwrap();
        if url.ends_with("/drafts/") {
            self.state.drafts.fetch_add(1, Relaxed);
            // The boundary test only needs to know that the exact maximum reached the registry.
            if body["expires_at_ledger"] == 3_110_499 {
                return Err(TransportError::Connection);
            }
            for (field, val) in body.as_object().unwrap() {
                assert_eq!(val, &self.record[field]);
            }
            assert!(body.get("executor_reward_xlm").is_none());
            let mut draft = self.record.clone();
            if self.mode == Mode::Detached {
                draft.as_object_mut().unwrap().remove("authorization_xdr");
                draft["status"] = json!("DRAFT");
            }
            return Ok(draft);
        }
        if url.ends_with("/authorize/") {
            assert_eq!(body["authorization_xdr"], self.record["authorization_xdr"]);
            if self.state.published.fetch_add(1, Relaxed) == 0 {
                return Err(TransportError::Connection);
            }
            return Ok(self.record.clone());
        }
        assert_eq!(url, NET.endpoints().rpc);
        let result = match body["method"].as_str().unwrap() {
            "getLatestLedger" => json!({"sequence":100}),
            "simulateTransaction" => self.simulate(&body["params"]),
            "getLedgerEntries" if self.mode == Mode::Explicit => {
                let key = &body["params"]["keys"][0];
                let LedgerKey::Account(request) = from_base64(key.as_str().unwrap()).unwrap()
                else {
                    panic!()
                };
                let entry = LedgerEntryData::Account(AccountEntry {
                    account_id: request.account_id,
                    seq_num: SequenceNumber(8),
                    ..Default::default()
                });
                json!({"latestLedger":101,"entries":[{"key":key,"xdr":to_base64(&entry),"lastModifiedLedgerSeq":100}]})
            }
            "getLedgerEntries" => self.allowance_storage(&body["params"]),
            "sendTransaction" => {
                let signed = body["params"]["transaction"].as_str().unwrap();
                self.state.sent.lock().unwrap().push(signed.to_owned());
                let (envelope, hash) = submitted(signed);
                assert_eq!(envelope.signatures.len(), 1);
                let OperationBody::InvokeHostFunction(host) = &envelope.tx.operations[0].body
                else {
                    panic!()
                };
                let HostFunction::InvokeContract(call) = &host.host_function else {
                    panic!()
                };
                self.state
                    .cancellation
                    .store(call.function_name.0.as_slice() == b"cancel", Relaxed);
                let status = if self.state.lose_submission.swap(false, Relaxed) {
                    return Err(TransportError::Connection);
                } else if self.state.retry_later.swap(false, Relaxed) {
                    "TRY_AGAIN_LATER"
                } else if self.state.reject.swap(false, Relaxed) {
                    "ERROR"
                } else {
                    "PENDING"
                };
                json!({"status":status,"hash":hex(&hash)})
            }
            "getTransaction" => {
                self.state.lookups.fetch_add(1, Relaxed);
                let sent = self.state.sent.lock().unwrap();
                let (_, expected) = submitted(sent.last().unwrap());
                assert_eq!(body["params"]["hash"], hex(&expected));
                if self.state.lose_confirmation.swap(false, Relaxed) {
                    return Err(TransportError::InvalidResponse);
                }
                let return_value = if self.state.bad_confirmation.load(Relaxed) {
                    scval::bytes(&[0; 32])
                } else if self.state.cancellation.load(Relaxed) {
                    scval::bytes(&parse_hash(self.record["order_id"].as_str().unwrap()).unwrap())
                } else {
                    scval::vec(vec![])
                };
                let meta = TransactionMeta::V3(TransactionMetaV3 {
                    soroban_meta: Some(SorobanTransactionMeta {
                        return_value,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                json!({"status":"SUCCESS","txHash":body["params"]["hash"],"ledger":105,"resultMetaXdr":to_base64(&meta)})
            }

            _ => panic!("unexpected request"),
        };
        Ok(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
    }
}

#[test]
fn detached_retries_the_same_proof_then_cancels_with_only_the_maker() {
    let (client, state, options, params) = setup(Mode::Detached);
    let mut order = client
        .limit_orders()
        .unwrap()
        .prepare(options.source, true, params)
        .unwrap();
    assert!(order.summary().trustline_required);
    assert_eq!(order.summary().placement_mode, PlacementMode::Detached);
    assert_eq!(order.summary().intent.expires_at_ledger, 200);
    let data = fixture(Mode::Detached);
    let first = order.place_detached(|unsigned, network| {
        assert_eq!(unsigned, data["unsigned_authorization_xdr"]);
        assert_eq!(network, NET);
        Ok(data["authorization_xdr"].as_str().unwrap().to_string())
    });
    assert!(matches!(
        first,
        Err(Error::Transport(TransportError::Connection))
    ));
    let record = order
        .place_detached(|_, _| panic!("duplicate signature request"))
        .unwrap();
    assert_eq!(order.place_detached(|_, _| panic!()).unwrap(), record);
    assert_eq!(state.drafts.load(Relaxed), 1);
    assert_eq!(state.published.load(Relaxed), 2);
    assert!(
        client
            .prepare_cancel(
                &record,
                &TxOptions {
                    source: [17; 32],
                    ..options
                }
            )
            .is_err()
    );
    let cancel = client.prepare_cancel(&record, &options).unwrap();
    assert_eq!(cancel.preview(), record.id());
    let history = client
        .limit_order_history(&record.order().maker_strkey(), None, 10)
        .unwrap();
    assert_eq!(history.orders[0].status(), OrderStatus::Filled);
    assert!(client.prepare_cancel(&history.orders[0], &options).is_err());
}

#[test]
fn changed_reward_or_wallet_rejection_cannot_trigger_admission() {
    let (client, state, options, params) = setup(Mode::Detached);
    let mut order = client
        .limit_orders()
        .unwrap()
        .prepare(options.source, true, params)
        .unwrap();
    assert!(matches!(
        order.place_detached(|_, _| Err(Error::Rejected)),
        Err(Error::Rejected)
    ));
    state.changed_fee.store(true, Relaxed);
    assert!(
        order
            .place_detached(|_, _| panic!("terms changed"))
            .is_err()
    );
    assert_eq!(state.published.load(Relaxed), 0);
    assert_eq!(state.batches.load(Relaxed), 0);
}

#[test]
fn issuer_and_duration_checks_run_before_drafting() {
    let (client, state, options, mut params) = setup(Mode::Detached);
    state.issuer_needs_auth.store(true, Relaxed);
    let manager = client.limit_orders().unwrap();
    assert!(
        manager
            .prepare(options.source, true, params.clone())
            .is_err()
    );
    for seconds in [0, 5006, LIMIT_ORDER_MAX_DURATION_SECONDS + 1] {
        params.expires_in_seconds = seconds;
        assert!(
            manager
                .prepare(options.source, true, params.clone())
                .is_err()
        );
    }
    assert_eq!(state.drafts.load(Relaxed), 0);
}

#[test]
fn guarded_placement_preserves_allowance_horizons_and_reuses_pending_transaction() {
    let (client, state, options, params) = setup(Mode::Wallet);
    let mut order = client
        .limit_orders()
        .unwrap()
        .with_guard(GUARD)
        .prepare(options.source, true, params)
        .unwrap();
    assert_eq!(
        order.summary().placement_mode,
        PlacementMode::ContractOnChain
    );
    let first = order
        .place_onchain_with(&options, |tx| {
            Ok(WalletReceipt::Pending { hash: tx.hash() })
        })
        .unwrap();
    let PlacementResult::Pending { hash } = first else {
        panic!()
    };
    assert!(
        order
            .place_onchain_with(&options, |_| Ok(WalletReceipt::Confirmed {
                hash: [1; 32],
                ledger: 102
            }))
            .is_err()
    );
    let confirmed = order
        .place_onchain_with(&options, |tx| {
            assert_eq!(tx.hash(), hash);
            Ok(WalletReceipt::Confirmed { hash, ledger: 102 })
        })
        .unwrap();
    assert_eq!(
        order.place_onchain_with(&options, |_| panic!()).unwrap(),
        confirmed
    );
    let PlacementResult::Placed(record) = confirmed else {
        panic!()
    };
    assert_eq!(record.placement_ledger(), Some(102));
    assert_eq!(
        record.placement_transaction_hash(),
        Some(hex(&hash).as_str())
    );
    assert_eq!(state.batches.load(Relaxed), 1);
    assert_eq!(state.reads.load(Relaxed), 2);
}

fn wallet_key() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

struct SigningWallet {
    maker: [u8; 32],
    signatures: AtomicUsize,
}

impl Signer for SigningWallet {
    fn account(&self) -> [u8; 32] {
        self.maker
    }
    fn sign_transaction(&self, unsigned: &str, network: Network) -> Result<String, Error> {
        self.signatures.fetch_add(1, Relaxed);
        let mut envelope: TransactionEnvelope = from_base64(unsigned).unwrap();
        let key = wallet_key();
        let net = network_id(network.passphrase());
        let (hash, signatures) = match &mut envelope {
            TransactionEnvelope::Tx(inner) => {
                (transaction_hash(&inner.tx, &net), &mut inner.signatures)
            }
            TransactionEnvelope::TxFeeBump(outer) => {
                (fee_bump_hash(&outer.tx, &net), &mut outer.signatures)
            }
            _ => panic!(),
        };
        *signatures = vec![DecoratedSignature {
            hint: SignatureHint(key.verifying_key().to_bytes()[28..].try_into().unwrap()),
            signature: Signature(key.sign(&hash).to_bytes().to_vec().try_into().unwrap()),
        }]
        .try_into()
        .unwrap();
        Ok(to_base64(&envelope))
    }
}

#[test]
fn place_onchain_recovers_by_hash_after_losing_admission_or_confirmation() {
    for lose_confirmation in [true, false] {
        let (client, state, options, params) = setup(Mode::Wallet);
        let mut order = client
            .limit_orders()
            .unwrap()
            .with_guard(GUARD)
            .prepare(options.source, false, params)
            .unwrap();
        let wallet = SigningWallet {
            maker: options.source,
            signatures: AtomicUsize::new(0),
        };
        let timeout = std::time::Duration::from_secs(3);
        state.lose_confirmation.store(lose_confirmation, Relaxed);
        state.lose_submission.store(!lose_confirmation, Relaxed);
        let Err(Error::UnknownSubmission(hash)) = order.place_onchain(&options, &wallet, timeout)
        else {
            panic!("expected an uncertain submission")
        };
        assert_eq!(state.lookups.load(Relaxed), usize::from(lose_confirmation));
        // A change since placement must not prevent checking an earlier receipt.
        state.changed_fee.store(true, Relaxed);
        let requests = state.requests.load(Relaxed);
        let mut new_options = options;
        new_options.sequence += 1;
        let PlacementResult::Placed(record) =
            order.place_onchain(&new_options, &wallet, timeout).unwrap()
        else {
            panic!()
        };
        assert_eq!(state.requests.load(Relaxed), requests + 1);
        assert_eq!(record.placement_transaction_hash(), Some(hash.as_str()));
        assert_eq!(record.placement_ledger(), Some(105));
        assert_eq!(
            state.lookups.load(Relaxed),
            1 + usize::from(lose_confirmation)
        );
        assert_eq!(wallet.signatures.load(Relaxed), 1);
        assert_eq!(state.sent.lock().unwrap().len(), 1);
        assert_eq!(state.batches.load(Relaxed), 1);
    }
}

#[test]
fn fee_bump_placement_retries_the_signed_envelope_and_records_the_outer_hash() {
    let (client, state, options, params) = setup(Mode::Wallet);
    let client = client.with_fee_bump(FeeBump::new(1_000).unwrap());
    let mut order = client
        .limit_orders()
        .unwrap()
        .with_guard(GUARD)
        .prepare(options.source, false, params)
        .unwrap();
    let wallet = SigningWallet {
        maker: options.source,
        signatures: AtomicUsize::new(0),
    };
    let timeout = std::time::Duration::from_secs(3);
    state.retry_later.store(true, Relaxed);
    state.lose_confirmation.store(true, Relaxed);
    for _ in 0..2 {
        let Err(Error::UnknownSubmission(hash)) = order.place_onchain(&options, &wallet, timeout)
        else {
            panic!()
        };
        let (_, expected) = submitted(&state.sent.lock().unwrap()[0]);
        assert_eq!(hash, hex(&expected));
    }
    let PlacementResult::Placed(record) = order.place_onchain(&options, &wallet, timeout).unwrap()
    else {
        panic!()
    };
    let sent = state.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
    let (inner, hash) = submitted(&sent[0]);
    assert_ne!(
        hash,
        transaction_hash(&inner.tx, &network_id(NET.passphrase()))
    );
    assert_eq!(
        record.placement_transaction_hash(),
        Some(hex(&hash).as_str())
    );
    assert_eq!(wallet.signatures.load(Relaxed), 2);
}

#[test]
fn place_onchain_reuses_bytes_after_backpressure_and_rebuilds_after_rejection() {
    let (client, state, options, params) = setup(Mode::Wallet);
    let mut order = client
        .limit_orders()
        .unwrap()
        .with_guard(GUARD)
        .prepare(options.source, false, params)
        .unwrap();
    let wallet = SigningWallet {
        maker: options.source,
        signatures: AtomicUsize::new(0),
    };
    let timeout = std::time::Duration::from_secs(3);
    state.retry_later.store(true, Relaxed);
    assert!(matches!(
        order.place_onchain(&options, &wallet, timeout),
        Err(Error::UnknownSubmission(_))
    ));
    state.reject.store(true, Relaxed);
    assert!(matches!(
        order.place_onchain(&options, &wallet, timeout),
        Err(Error::SubmissionRejected(_))
    ));
    assert_eq!(wallet.signatures.load(Relaxed), 1);
    assert_eq!(state.lookups.load(Relaxed), 0);
    let mut fresh = options;
    fresh.sequence += 1;
    assert!(matches!(
        order.place_onchain(&fresh, &wallet, timeout),
        Ok(PlacementResult::Placed(_))
    ));
    assert_eq!(wallet.signatures.load(Relaxed), 2);
    assert_eq!(state.batches.load(Relaxed), 2);
    let sent = state.sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], sent[1]);
    assert_ne!(sent[1], sent[2]);
}

#[test]
fn changed_storage_after_simulation_prevents_signing() {
    let (client, state, options, params) = setup(Mode::Wallet);
    let mut order = client
        .limit_orders()
        .unwrap()
        .with_guard(GUARD)
        .prepare(options.source, false, params)
        .unwrap();
    state.changed_grant.store(true, Relaxed);
    assert!(
        order
            .place_onchain_with(&options, |_| panic!("stale allowance"))
            .is_err()
    );
    assert_eq!(state.reads.load(Relaxed), 2);
}

#[test]
fn explicit_order_caps_the_window_before_rpc_or_registry_requests() {
    let (client, state, _, mut intent) = setup_explicit();
    for expires in [99, 3_110_500, u32::MAX] {
        intent.expires_at_ledger = expires;
        assert!(matches!(
            client.create_onchain_limit_order(&intent),
            Err(Error::Invalid(_))
        ));
    }
    assert_eq!(state.requests.load(Relaxed), 0);
    intent.expires_at_ledger = 3_110_499;
    assert!(matches!(
        client.create_onchain_limit_order(&intent),
        Err(Error::Transport(TransportError::Connection))
    ));
    assert_eq!(state.drafts.load(Relaxed), 1);
}

#[test]
fn explicit_placement_checks_transaction_body_and_signature_weight() {
    let (client, _, options, intent) = setup_explicit();
    let order = client.create_onchain_limit_order(&intent).unwrap();
    let tx = client
        .prepare_onchain_placement(&order, &AllowanceLimits::new(250), &options)
        .unwrap();
    assert_eq!(tx.preview(), order.id());
    let account = client.account_info(&order.order().maker_strkey()).unwrap();
    assert!(assert_limit_order_signatures(&tx, &tx.unsigned_xdr(), &account).is_err());
    let TransactionEnvelope::Tx(mut envelope) = from_base64(&tx.unsigned_xdr()).unwrap() else {
        panic!()
    };
    envelope.signatures = vec![DecoratedSignature {
        hint: SignatureHint([0; 4]),
        signature: Signature(vec![0; 64].try_into().unwrap()),
    }]
    .try_into()
    .unwrap();
    let invalid = to_base64(&TransactionEnvelope::Tx(envelope.clone()));
    assert!(assert_limit_order_signatures(&tx, &invalid, &account).is_err());
    envelope.tx.fee += 1;
    let changed = to_base64(&TransactionEnvelope::Tx(envelope));
    assert!(assert_limit_order_signatures(&tx, &changed, &account).is_err());
    let cancel = client.prepare_draft_cancel(&order, &options).unwrap();
    assert_eq!(cancel.preview(), order.id());
}

// Synthetic signatures for a network-free RPC stub. No keys are required.
struct DummySigner([u8; 32]);
impl Signer for DummySigner {
    fn account(&self) -> [u8; 32] {
        self.0
    }
    fn sign_transaction(&self, unsigned: &str, network: Network) -> Result<String, Error> {
        assert_eq!(network, NET);
        let TransactionEnvelope::Tx(mut envelope) = from_base64(unsigned).unwrap() else {
            panic!()
        };
        envelope.signatures = vec![DecoratedSignature {
            hint: SignatureHint([0; 4]),
            signature: Signature(vec![0; 64].try_into().unwrap()),
        }]
        .try_into()
        .unwrap();
        Ok(to_base64(&TransactionEnvelope::Tx(envelope)))
    }
}

#[test]
fn placement_and_cancellation_check_confirmed_order_in_transaction_metadata() {
    let (client, state, options, intent) = setup_explicit();
    let order = client.create_onchain_limit_order(&intent).unwrap();
    let signer = DummySigner(options.source);
    let timeout = std::time::Duration::from_secs(3);
    let placed = client
        .place_onchain_limit_order(&order, &AllowanceLimits::new(250), &signer, timeout)
        .unwrap();
    assert_eq!(placed.order_id, *order.id());
    assert_eq!(placed.ledger, 105);
    assert!(!state.cancellation.load(Relaxed));
    let cancelled = client
        .cancel_onchain_limit_order(&order, &signer, timeout)
        .unwrap();
    assert_eq!(cancelled.order_id, *order.id());
    assert_ne!(placed.hash, cancelled.hash);
    assert!(state.cancellation.load(Relaxed));
    state.bad_confirmation.store(true, Relaxed);
    assert!(matches!(
        client.cancel_onchain_limit_order(&order, &signer, timeout),
        Err(Error::InvalidConfirmation(_))
    ));
}

struct DetachedWallet {
    account: [u8; 32],
    signatures: AtomicUsize,
}
impl Signer for DetachedWallet {
    fn account(&self) -> [u8; 32] {
        self.account
    }
    fn sign_transaction(&self, _: &str, _: Network) -> Result<String, Error> {
        panic!("no transaction signing for detached authorizations")
    }
}
impl aquarius_sdk::orders::LimitOrderSigner for DetachedWallet {
    fn supports_detached(&self) -> bool {
        true
    }
    fn sign_auth_entry(&self, unsigned: &str, network: Network) -> Result<String, Error> {
        self.signatures.fetch_add(1, Relaxed);
        assert_eq!(network, NET);
        let data = fixture(Mode::Detached);
        assert_eq!(data["unsigned_authorization_xdr"], unsigned);
        Ok(data["authorization_xdr"].as_str().unwrap().to_string())
    }
}

#[test]
fn wallet_review_rechecks_maker_and_never_switches_signing_modes() {
    let (client, state, options, params) = setup(Mode::Detached);
    let mut wallet = DetachedWallet {
        account: options.source,
        signatures: AtomicUsize::new(0),
    };
    let mut reviewed = client
        .limit_orders()
        .unwrap()
        .prepare_for_wallet(&wallet, params)
        .unwrap();
    let timeout = std::time::Duration::from_secs(3);
    wallet.account = [8; 32];
    assert!(reviewed.place(&wallet, timeout).is_err());
    assert_eq!(wallet.signatures.load(Relaxed), 0);
    wallet.account = options.source;
    assert!(matches!(
        reviewed.place(&wallet, timeout),
        Err(Error::Transport(TransportError::Connection))
    ));
    assert!(matches!(
        reviewed.place(&wallet, timeout),
        Ok(PlacementResult::Placed(_))
    ));
    assert_eq!(wallet.signatures.load(Relaxed), 1);
    assert_eq!(state.drafts.load(Relaxed), 1);
}

#[test]
fn wallet_confirmations_validate_timestamp_and_ledger() {
    let mut value = json!({"status":"confirmed","transactionHash":"01".repeat(32),"ledger":105});
    for timestamp in [json!("1793782319"), json!(1793782319)] {
        value["createdAt"] = timestamp;
        assert_eq!(
            WalletReceipt::from_json(&value).unwrap(),
            WalletReceipt::Confirmed {
                hash: [1; 32],
                ledger: 105
            }
        );
    }
    for timestamp in [
        json!(""),
        json!("-1"),
        json!(1.1),
        json!(false),
        json!("8640000000001"),
    ] {
        value["createdAt"] = timestamp;
        assert!(WalletReceipt::from_json(&value).is_err());
    }
    value["createdAt"] = json!(1);
    value["ledger"] = json!(0);
    assert!(WalletReceipt::from_json(&value).is_err());
}
