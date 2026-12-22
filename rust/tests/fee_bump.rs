//! Exercise signing, admission and confirmation with synthetic XDR and an offline RPC.
use aquarius_sdk::{
    AquariusClient, Error, FeeBump, Headroom, Network, Prepared, Signer, TxOptions,
    address::hex,
    build_fee_bump, fee_bump_hash,
    network::network_id,
    rpc::{RestorePreamble, RpcError, Simulation},
    scval::{from_base64, to_base64},
    transport::{Transport, TransportError},
    tx::{account, contract_operation},
    xdr::*,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering::SeqCst},
    },
    time::Duration,
};

const OPTIONS: TxOptions = TxOptions {
    source: [1; 32],
    sequence: 10,
    base_fee: 100,
    max_time: 2_000_000_000,
};
const TIMEOUT: Duration = Duration::from_secs(5);
const LARGE: u64 = 6_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    None,
    Inner,
    Outer,
    Signatures,
    NoSignature,
    EmptyPayload,
    Account,
    Reject,
}

#[derive(Clone)]
struct Wallet {
    id: Arc<AtomicU8>,
    calls: Arc<Mutex<Vec<Network>>>,
    change: Change,
}
impl Wallet {
    fn new(id: u8, change: Change) -> Self {
        Self {
            id: Arc::new(AtomicU8::new(id)),
            calls: Default::default(),
            change,
        }
    }
}

impl Signer for Wallet {
    fn account(&self) -> [u8; 32] {
        [self.id.load(SeqCst); 32]
    }
    fn sign_transaction(&self, xdr: &str, network: Network) -> Result<String, Error> {
        self.calls.lock().unwrap().push(network);
        let mut envelope: TransactionEnvelope = from_base64(xdr).unwrap();
        let signatures = match &mut envelope {
            TransactionEnvelope::Tx(inner) => {
                if self.change == Change::Inner {
                    inner.tx.seq_num.0 += 1;
                }
                &mut inner.signatures
            }
            TransactionEnvelope::TxFeeBump(outer) => {
                assert_eq!(
                    outer.tx.fee_source,
                    MuxedAccount::Ed25519(Uint256(self.account()))
                );
                let FeeBumpTransactionInnerTx::Tx(inner) = &mut outer.tx.inner_tx;
                assert_eq!(inner.signatures.len(), 1);
                match self.change {
                    Change::Account => self.id.store(9, SeqCst),
                    Change::Outer => outer.tx.fee += 1,
                    Change::Signatures => inner.signatures = Default::default(),
                    Change::Reject => return Err(Error::Rejected),
                    _ => {}
                }
                &mut outer.signatures
            }
            _ => panic!(),
        };
        assert!(signatures.is_empty());
        if self.change != Change::NoSignature {
            let payload = if self.change == Change::EmptyPayload {
                vec![]
            } else {
                vec![42; 64]
            };
            *signatures = vec![DecoratedSignature {
                hint: SignatureHint([self.id.load(SeqCst); 4]),
                signature: Signature(payload.try_into().unwrap()),
            }]
            .try_into()
            .unwrap();
        }
        Ok(to_base64(&envelope))
    }
}

type Sent = Arc<Mutex<Vec<FeeBumpTransactionEnvelope>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    Pending,
    Dropped,
    BadSeq,
    UnrelatedBadSeq,
    WrongEnvelope,
}

struct Mock {
    network: Network,
    sent: Sent,
    reply: Reply,
}

impl Transport for Mock {
    fn request(&self, _url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let request = body.unwrap();
        let mut sent = self.sent.lock().unwrap();
        let network = network_id(self.network.passphrase());
        let params = &request["params"];
        let result = match request["method"].as_str().unwrap() {
            "sendTransaction" => {
                let TransactionEnvelope::TxFeeBump(outer) =
                    from_base64(params["transaction"].as_str().unwrap()).unwrap()
                else {
                    panic!()
                };
                let hash = hex(&fee_bump_hash(&outer.tx, &network));
                sent.push(outer);
                if self.reply == Reply::Dropped {
                    return Err(TransportError::Connection);
                }
                if matches!(self.reply, Reply::BadSeq | Reply::UnrelatedBadSeq) && sent.len() == 1 {
                    let FeeBumpTransactionInnerTx::Tx(inner) = &sent[0].tx.inner_tx;
                    let transaction_hash = if self.reply == Reply::BadSeq {
                        aquarius_sdk::tx::transaction_hash(&inner.tx, &network)
                    } else {
                        [0; 32]
                    };
                    let result = TransactionResult {
                        result: TransactionResultResult::TxFeeBumpInnerFailed(
                            InnerTransactionResultPair {
                                transaction_hash: Hash(transaction_hash),
                                result: InnerTransactionResult {
                                    result: InnerTransactionResultResult::TxBadSeq,
                                    ..Default::default()
                                },
                            },
                        ),
                        ..Default::default()
                    };
                    json!({"status":"ERROR","hash":hash,"errorResultXdr":to_base64(&result)})
                } else {
                    json!({"status":"PENDING","hash":hash})
                }
            }
            "getTransaction" => {
                let hash = hex(&fee_bump_hash(&sent.last().unwrap().tx, &network));
                assert_eq!(params["hash"], hash);
                let mut outer = sent.last().unwrap().clone();
                if self.reply == Reply::WrongEnvelope {
                    outer.tx.fee += 1;
                }
                let wire = to_base64(&TransactionEnvelope::TxFeeBump(outer));
                json!({"status":"SUCCESS","txHash":hash,"ledger":42,"envelopeXdr":wire})
            }
            "getLedgerEntries" => {
                let ScAddress::Account(account_id) = account(&OPTIONS.source) else {
                    panic!()
                };
                let entry = LedgerEntryData::Account(AccountEntry {
                    account_id,
                    seq_num: SequenceNumber(99),
                    ..Default::default()
                });
                json!({"entries":[{"key":params["keys"][0],"xdr":to_base64(&entry),"lastModifiedLedgerSeq":40}],"latestLedger":42})
            }
            _ => panic!("unexpected RPC call"),
        };
        Ok(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
    }
}

fn client(network: Network, reply: Reply) -> (AquariusClient, Sent) {
    let sent = Sent::default();
    let mock = Mock {
        network,
        reply,
        sent: sent.clone(),
    };
    (
        AquariusClient::with_transport(network, network.endpoints(), mock).with_headroom(
            Headroom {
                instructions: 0.0,
                resource_fee: 0.5,
            },
        ),
        sent,
    )
}

fn prepare(client: &AquariusClient, minimum: u64, declared: i64) -> Result<Prepared<ScVal>, Error> {
    let op = contract_operation(client.network().router(), "call", vec![], None)?;
    let data = SorobanTransactionData {
        resource_fee: declared,
        ..Default::default()
    };
    let simulation = Simulation::parse(json!({
        "latestLedger": 38, "transactionData": to_base64(&data), "minResourceFee": minimum.to_string(),
        "results":[{"xdr":to_base64(&ScVal::Void)}]
    }))?;
    client.assemble_transaction(op, &OPTIONS, simulation)
}

#[test]
fn separate_payer_covers_large_resource_fee_and_tracks_outer_hash() {
    for net in [Network::Mainnet, Network::Testnet] {
        let (client, sent) = client(net, Reply::Pending);
        let payer = Wallet::new(2, Change::None);
        let source = Wallet::new(1, Change::None);
        let client = client.with_fee_bump(
            FeeBump::new(LARGE + 250)
                .unwrap()
                .with_fee_source(payer.clone()),
        );
        let prepared = prepare(&client, 10, LARGE as i64).unwrap();
        assert_eq!(prepared.maximum_fee(), LARGE + 250);
        assert_eq!(prepared.transaction().fee, 0);
        assert_eq!(prepared.fee_source(), Some(payer.account()));
        let receipt = client.execute(&prepared, &source, TIMEOUT).unwrap();
        assert_eq!(*source.calls.lock().unwrap(), [net]);
        assert_eq!(*payer.calls.lock().unwrap(), [net]);
        let sent = sent.lock().unwrap();
        let [outer] = sent.as_slice() else { panic!() };
        assert_eq!(
            receipt.hash,
            fee_bump_hash(&outer.tx, &network_id(net.passphrase()))
        );
        assert_ne!(receipt.hash, prepared.hash());
        assert_eq!(outer.tx.fee as u64, prepared.maximum_fee());
        assert_eq!(outer.signatures.len(), 1);
        let FeeBumpTransactionInnerTx::Tx(inner) = &outer.tx.inner_tx;
        assert_eq!(&inner.tx, prepared.transaction());
        let TransactionExt::V1(data) = &inner.tx.ext else {
            panic!()
        };
        assert_eq!(data.resource_fee as u64, LARGE + 50);
    }
}

#[test]
fn ordinary_client_and_insufficient_caps_fail_before_signing() {
    assert!(FeeBump::new(0).is_err());
    assert!(FeeBump::new((1 << 50) + 1).is_err());
    let (ordinary, sent) = client(Network::Testnet, Reply::Pending);
    assert!(prepare(&ordinary, LARGE, 0).is_err());
    let plain = prepare(&ordinary, 100, 0).unwrap();
    let configured = ordinary.with_fee_bump(FeeBump::new(299).unwrap());
    assert!(prepare(&configured, 100, 0).is_err());
    assert!(prepare(&configured, 1, -1).is_err());
    let wallet = Wallet::new(1, Change::None);
    assert!(configured.execute(&plain, &wallet, TIMEOUT).is_err());
    let small = prepare(&configured, 10, 0).unwrap();
    assert_eq!(small.maximum_fee(), 215);
    let lower = configured.with_fee_bump(FeeBump::new(214).unwrap());
    assert!(lower.execute(&small, &wallet, TIMEOUT).is_err());
    assert!(wallet.calls.lock().unwrap().is_empty());
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn rejects_wallet_changes_and_cancellation_without_sending() {
    for change in [
        Change::Inner,
        Change::Outer,
        Change::Signatures,
        Change::NoSignature,
        Change::EmptyPayload,
        Change::Account,
        Change::Reject,
    ] {
        let (client, sent) = client(Network::Mainnet, Reply::Pending);
        let payer = Wallet::new(2, change);
        let source = Wallet::new(
            1,
            if change == Change::Inner {
                change
            } else {
                Change::None
            },
        );
        let client =
            client.with_fee_bump(FeeBump::new(400).unwrap().with_fee_source(payer.clone()));
        let prepared = prepare(&client, 100, 0).unwrap();
        let result = client.execute(&prepared, &source, TIMEOUT);
        assert!(result.is_err());
        assert_eq!(
            matches!(result, Err(Error::Rejected)),
            change == Change::Reject
        );
        assert_eq!(
            payer.calls.lock().unwrap().is_empty(),
            change == Change::Inner
        );
        assert!(sent.lock().unwrap().is_empty());
    }
}

#[test]
fn self_paid_restore_uses_64_bit_budget_and_preserves_hash_on_unknown_outcome() {
    let (client, sent) = client(Network::Testnet, Reply::Dropped);
    let client = client.with_fee_bump(FeeBump::new(LARGE * 2).unwrap());
    let wallet = Wallet::new(1, Change::None);
    let Err(RpcError::RestoreRequired(data)) = Simulation::parse(json!({
        "latestLedger": 30, "restorePreamble": {
            "minResourceFee": LARGE.to_string(), "transactionData": to_base64(&SorobanTransactionData::default())
        }
    })) else {
        panic!()
    };
    let prepared = client.prepare_restore(&data, &OPTIONS).unwrap();
    assert_eq!(prepared.maximum_fee(), LARGE * 3 / 2 + 200);
    let failure = client.execute(&prepared, &wallet, TIMEOUT).unwrap_err();
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let expected = fee_bump_hash(&sent[0].tx, &network_id(Network::Testnet.passphrase()));
    assert_eq!(failure.transaction_hash(), Some(hex(&expected).as_str()));
    assert_eq!(wallet.calls.lock().unwrap().len(), 2);
    let huge = RestorePreamble {
        min_resource_fee: u64::MAX,
        ..(*data).clone()
    };
    assert!(client.prepare_restore(&huge, &OPTIONS).is_err());
}

#[test]
fn confirmation_must_match_the_submitted_fee_bump() {
    let (client, sent) = client(Network::Testnet, Reply::WrongEnvelope);
    let client = client.with_fee_bump(FeeBump::new(900).unwrap());
    let wallet = Wallet::new(1, Change::None);
    let prepared = prepare(&client, 100, 0).unwrap();
    let result = client.execute(&prepared, &wallet, TIMEOUT);
    assert!(matches!(result, Err(Error::InvalidConfirmation(_))));
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[test]
fn explicit_bad_sequence_rebuilds_both_envelopes() {
    let (client, sent) = client(Network::Testnet, Reply::BadSeq);
    let client = client.with_fee_bump(FeeBump::new(900).unwrap());
    let wallet = Wallet::new(1, Change::None);
    let prepared = prepare(&client, 100, 0).unwrap();
    client.execute(&prepared, &wallet, TIMEOUT).unwrap();
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let FeeBumpTransactionInnerTx::Tx(first) = &sent[0].tx.inner_tx;
    let FeeBumpTransactionInnerTx::Tx(second) = &sent[1].tx.inner_tx;
    assert_eq!(first.tx.seq_num.0, OPTIONS.sequence);
    assert_eq!(second.tx.seq_num.0, 100);
    assert_eq!(first.tx.operations, second.tx.operations);
    assert_eq!(wallet.calls.lock().unwrap().len(), 4);
}

#[test]
fn external_submission_requires_the_reviewed_wrapper_and_both_signatures() {
    let net = Network::Testnet;
    let (client, sent) = client(net, Reply::Pending);
    let client = client.with_fee_bump(FeeBump::new(1000).unwrap());
    let wallet = Wallet::new(1, Change::None);
    let prepared = prepare(&client, 100, 0).unwrap();
    let signed = wallet
        .sign_transaction(&prepared.unsigned_xdr(), net)
        .unwrap();
    let unsigned_outer = prepared.fee_bump_xdr(&signed).unwrap();
    assert!(client.submit(&prepared, &signed).is_err());
    assert!(client.submit(&prepared, &unsigned_outer).is_err());
    let changed = build_fee_bump(&signed, wallet.account(), 101, 1000).unwrap();
    let wrong = wallet.sign_transaction(&to_base64(&changed), net).unwrap();
    assert!(client.submit(&prepared, &wrong).is_err());
    let proper = wallet.sign_transaction(&unsigned_outer, net).unwrap();
    assert!(sent.lock().unwrap().is_empty());
    let reply = client.submit(&prepared, &proper).unwrap();
    assert_ne!(reply.hash, prepared.hash());
    assert_eq!(sent.lock().unwrap().len(), 1);
}

#[test]
fn empty_inner_signature_payload_never_reaches_the_fee_source() {
    let net = Network::Mainnet;
    let (client, sent) = client(net, Reply::Pending);
    let source = Wallet::new(1, Change::EmptyPayload);
    let sponsor = Wallet::new(2, Change::None);
    let client = client.with_fee_bump(FeeBump::new(500).unwrap().with_fee_source(sponsor.clone()));
    let prepared = prepare(&client, 10, 0).unwrap();
    let empty = source
        .sign_transaction(&prepared.unsigned_xdr(), net)
        .unwrap();
    assert!(prepared.fee_bump_xdr(&empty).is_err());
    assert!(build_fee_bump(&empty, sponsor.account(), 100, 500).is_err());
    assert!(client.execute(&prepared, &source, TIMEOUT).is_err());
    assert!(sponsor.calls.lock().unwrap().is_empty());
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn bad_sequence_for_another_inner_hash_never_triggers_a_second_signature() {
    let (client, sent) = client(Network::Testnet, Reply::UnrelatedBadSeq);
    let client = client.with_fee_bump(FeeBump::new(900).unwrap());
    let wallet = Wallet::new(1, Change::None);
    let prepared = prepare(&client, 100, 0).unwrap();
    assert!(matches!(
        client.execute(&prepared, &wallet, TIMEOUT),
        Err(Error::SubmissionRejected(_))
    ));
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert_eq!(wallet.calls.lock().unwrap().len(), 2);
}
