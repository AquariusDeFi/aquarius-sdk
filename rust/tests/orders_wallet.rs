//! Exercise the review/sign boundary with a synthetic registry, Horizon and RPC.
use aquarius_sdk::{
    AquariusClient, Contract, Error, Headroom, Network, RouteFormat, Signer, TxOptions,
    address::{hex, parse_hash},
    network::network_id,
    orders::{AllowanceLimits, OrderIntent, assert_limit_order_signatures},
    scval::{self, as_vec, from_base64, to_base64},
    transport::{Transport, TransportError},
    tx::transaction_hash,
    xdr::{
        AccountEntry, DecoratedSignature, HostFunction, LedgerEntryData, LedgerKey, OperationBody,
        ScVal, SequenceNumber, Signature, SignatureHint, SorobanTransactionData,
        SorobanTransactionMeta, TransactionEnvelope, TransactionMeta, TransactionMetaV3,
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

const NET: Network = Network::Testnet;
const SETTLEMENT: Contract = Contract([1; 32]);

#[derive(Default)]
struct State {
    requests: AtomicUsize,
    drafts: AtomicUsize,
    cancellation: AtomicBool,
    bad_confirmation: AtomicBool,
}

struct Registry {
    state: Arc<State>,
    record: Value,
}

fn setup_explicit() -> (AquariusClient, Arc<State>, TxOptions, OrderIntent) {
    let record: Value = serde_json::from_str(include_str!(
        "../../testdata/limit_order_onchain_draft.json"
    ))
    .unwrap();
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
        buy: Contract([3; 32]).into(),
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

impl Registry {
    fn account(&self, url: &str) -> Value {
        let maker = &self.record["maker"];
        assert!(url.ends_with(maker.as_str().unwrap()));
        let signers = vec![json!({"key":maker,"type":"ed25519_public_key","weight":1})];
        json!({"account_id":maker,"balances":[],"signers":signers,"thresholds":{"low_threshold":1,"med_threshold":1,"high_threshold":1}})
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
            b"get_executor_reward" => scval::u128_val(5_000_000),
            b"allowance" => scval::i128_val(0),
            b"batch" => {
                let calls = as_vec(&call.args[1]).unwrap();
                let children = &host.auth[0].root_invocation.sub_invocations;
                assert_eq!(children.len(), 3);
                assert_eq!(calls.len(), 3);
                assert_eq!(call.args[2], ScVal::Bool(false));
                scval::vec(vec![])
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
            return Ok(self.record.clone());
        }
        assert_eq!(url, NET.endpoints().rpc);
        let result = match body["method"].as_str().unwrap() {
            "getLatestLedger" => json!({"sequence":100}),
            "simulateTransaction" => self.simulate(&body["params"]),
            "getLedgerEntries" => {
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
            "sendTransaction" => {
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
            "getTransaction" => {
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
