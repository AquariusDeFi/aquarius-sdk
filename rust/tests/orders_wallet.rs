//! Exercise the review/sign boundary with a synthetic registry, Horizon and RPC.
use aquarius_sdk::{
    AquariusClient, Asset, Contract, Error, Headroom, Network, RouteFormat, Signer, TxOptions,
    address::{hex, parse_hash},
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
        AccountEntry, ContractDataEntry, DecoratedSignature, HostFunction, LedgerEntryData,
        LedgerKey, OperationBody, ScVal, SequenceNumber, Signature, SignatureHint,
        SorobanTransactionData, SorobanTransactionMeta, TransactionEnvelope, TransactionMeta,
        TransactionMetaV3,
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

const NET: Network = Network::Testnet;
const SETTLEMENT: Contract = Contract([1; 32]);
const GUARD: Contract = Contract([9; 32]);

#[derive(Default)]
struct State {
    drafts: AtomicUsize,
    published: AtomicUsize,
    reads: AtomicUsize,
    batches: AtomicUsize,
    cancellation: AtomicBool,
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
    let record = fixture(mode);
    let params = PrepareLimitOrderParams {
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
        expires_in_seconds: 500,
    };
    let source = stellar_strkey::ed25519::PublicKey::from_string(record["maker"].as_str().unwrap())
        .unwrap()
        .0;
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
    (client, state, options, params)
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
            signers.push(json!({"key":NET.reward_issuer(),"type":"ed25519_public_key","weight":1}));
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
            "sendTransaction" if self.mode == Mode::Explicit => {
                let TransactionEnvelope::Tx(envelope) =
                    from_base64(body["params"]["transaction"].as_str().unwrap()).unwrap()
                else {
                    panic!()
                };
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
                let hash = transaction_hash(&envelope.tx, &network_id(NET.passphrase()));
                json!({"status":"PENDING","hash":hex(&hash)})
            }
            "getTransaction" if self.mode == Mode::Explicit => {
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
fn explicit_placement_checks_transaction_body_and_signature_weight() {
    let (client, _, options, params) = setup(Mode::Explicit);
    let intent = OrderIntent {
        maker: options.source,
        sell: params.sell,
        sell_amount: params.sell_amount,
        buy: params.buy,
        min_buy_amount: params.min_buy_amount,
        expected_executor_reward_xlm: 5_000_000,
        valid_after_ledger: 100,
        expires_at_ledger: 200,
    };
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
    let (client, state, options, params) = setup(Mode::Explicit);
    let intent = OrderIntent {
        maker: options.source,
        sell: params.sell,
        sell_amount: params.sell_amount,
        buy: params.buy,
        min_buy_amount: params.min_buy_amount,
        expected_executor_reward_xlm: 5_000_000,
        valid_after_ledger: 100,
        expires_at_ledger: 200,
    };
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
