//! Exercise swap preparation and submission with a synthetic route and offline RPC.

use aquarius_sdk::{
    Amount, AquariusClient, Contract, Error, Headroom, Hop, Network, Plan, SwapKind, TxOptions,
    address::hex,
    network::network_id,
    prepare::{Reason, SwapPreview},
    rpc::{RpcError, SendStatus, TransactionStatus},
    scval::{from_base64, to_base64, u128_val},
    swap::swap_operation,
    transport::{Transport, TransportError},
    tx::transaction_hash,
    xdr::{
        DecoratedSignature, OperationBody, ScVal, Signature, SignatureHint, SorobanTransactionData,
        TransactionEnvelope, TransactionV1Envelope,
    },
};
use serde_json::{Value, json};

const NET: Network = Network::Testnet;
const SELL: Contract = Contract([1; 32]);
const BUY: Contract = Contract([2; 32]);
const POOL: Contract = Contract([3; 32]);
const INPUT: Amount = Amount::ExactIn(1000);
const OUTPUT: Amount = Amount::ExactOut(2000);
const OPTIONS: TxOptions = TxOptions {
    source: [7; 32],
    sequence: 42,
    base_fee: 100,
    max_time: 2_000_000_000,
};

fn plan() -> Plan {
    Plan::direct(
        Hop {
            pool: POOL,
            pool_tokens: [SELL, BUY].into(),
            pool_index: Some([4; 32]),
            token_in: SELL,
            token_out: BUY,
        },
        1000,
        2000,
    )
}

fn decode(xdr: &str) -> TransactionV1Envelope {
    let TransactionEnvelope::Tx(envelope) = from_base64(xdr).unwrap() else {
        panic!("expected a v1 envelope")
    };
    envelope
}

// Only the signature vector changes. No signing key is needed for an offline RPC.
fn with_signature(xdr: &str) -> TransactionV1Envelope {
    let mut envelope = decode(xdr);
    assert!(envelope.signatures.is_empty());
    envelope.signatures = vec![DecoratedSignature {
        hint: SignatureHint([7; 4]),
        signature: Signature(vec![0x42; 64].try_into().unwrap()),
    }]
    .try_into()
    .unwrap();
    envelope
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    PrepareOnly,
    ChangeAuth,
    Submit,
    WrongHash,
    LostResponse,
}

struct Mock {
    amount: Amount,
    receipt: ScVal,
    mode: Mode,
}

impl Transport for Mock {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let body = body.expect("POST");
        let endpoints = NET.endpoints();
        let plan = plan();
        let (endpoint, quoted, kind, guard) = match self.amount {
            INPUT => ("find-path", "2000", SwapKind::Chained, 1980),
            OUTPUT => (
                "find-path-strict-receive",
                "1000",
                SwapKind::StrictReceive,
                1010,
            ),
            _ => panic!("unexpected amount"),
        };
        if url == format!("{}/{endpoint}/", endpoints.api) {
            return Ok(json!({
                "success": true, "amount": quoted,
                "pools": [POOL.to_string()],
                "tokens_addresses": [SELL.to_string(), BUY.to_string()],
                "swap_chain_xdr": to_base64(&plan.swaps_chain().unwrap()),
            }));
        }
        assert_eq!(url, endpoints.rpc);
        assert_eq!(body["jsonrpc"], "2.0");
        let params = &body["params"];
        let envelope = || decode(params["transaction"].as_str().unwrap());
        let hash = |actual: Value| {
            if self.mode == Mode::WrongHash {
                json!(hex(&[0; 32]))
            } else {
                actual
            }
        };
        let result = match body["method"].as_str().unwrap() {
            "simulateTransaction" => {
                assert_eq!(params["authMode"], "enforce");
                assert_eq!(params["useUpgradedAuth"], true);
                let unsigned = envelope();
                assert!(unsigned.signatures.is_empty());
                let op = swap_operation(NET.router(), OPTIONS.source, &plan, kind, guard).unwrap();
                assert_eq!(unsigned.tx.operations.as_slice(), &[op]);
                let OperationBody::InvokeHostFunction(host) = &unsigned.tx.operations[0].body
                else {
                    panic!("expected a router call")
                };
                let mut auth = host.auth[0].clone();
                if self.mode == Mode::ChangeAuth {
                    auth.root_invocation.sub_invocations = Default::default();
                }
                json!({
                    "latestLedger": 333,
                    "transactionData": to_base64(&SorobanTransactionData::default()),
                    "minResourceFee": "400",
                    "results": [{"auth": [to_base64(&auth)], "xdr": to_base64(&self.receipt)}],
                })
            }
            "sendTransaction"
                if matches!(
                    self.mode,
                    Mode::Submit | Mode::WrongHash | Mode::LostResponse
                ) =>
            {
                let signed = envelope();
                assert_eq!(signed.signatures.len(), 1);
                if self.mode == Mode::LostResponse {
                    return Err(TransportError::Connection);
                }
                let digest = transaction_hash(&signed.tx, &network_id(NET.passphrase()));
                json!({"status": "PENDING", "hash": hash(json!(hex(&digest)))})
            }
            "getTransaction" if matches!(self.mode, Mode::Submit | Mode::WrongHash) => {
                json!({"status": "SUCCESS", "txHash": hash(params["hash"].clone())})
            }
            method => panic!("unexpected RPC call {method}"),
        };
        Ok(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
    }
}

fn client(amount: Amount, receipt: ScVal, mode: Mode) -> AquariusClient {
    AquariusClient::with_transport(
        NET,
        NET.endpoints(),
        Mock {
            amount,
            receipt,
            mode,
        },
    )
    .with_headroom(Headroom {
        resource_fee: 0.0,
        instructions: 0.0,
    })
}

#[test]
fn swap_preview_uses_the_simulated_amount_then_submission_requires_a_status_check() {
    for (amount, actual, amount_in, amount_out) in
        [(INPUT, 1999, 1000, 1999), (OUTPUT, 1001, 1001, 2000)]
    {
        let client = client(amount, u128_val(actual), Mode::Submit);
        let quote = client.quote(SELL, BUY, amount, 100).unwrap();
        let prepared = client.prepare_swap(&quote, &OPTIONS).unwrap();
        assert_eq!(
            prepared.preview(),
            &SwapPreview {
                amount_in,
                amount_out
            }
        );
        assert_eq!(prepared.maximum_fee(), u64::from(OPTIONS.base_fee) + 400);
        assert_eq!(prepared.simulation_ledger(), 333);
        let signed = with_signature(&prepared.unsigned_xdr());
        assert_eq!(&signed.tx, prepared.transaction());
        let submitted = client
            .submit(&prepared, &to_base64(&TransactionEnvelope::Tx(signed)))
            .unwrap();
        assert_eq!(submitted.hash, prepared.hash());
        assert_eq!(submitted.status, SendStatus::Pending);
        assert_eq!(
            client.transaction_status(&submitted.hash).unwrap(),
            TransactionStatus::Success
        );
    }
}

#[test]
fn rejects_changed_authorization_malformed_receipts_and_guard_violations() {
    for (amount, receipt, mode, reason) in [
        (
            INPUT,
            u128_val(2000),
            Mode::ChangeAuth,
            Reason::AuthorizationChanged,
        ),
        (
            INPUT,
            ScVal::U32(2000),
            Mode::PrepareOnly,
            Reason::InvalidReceipt,
        ),
        (
            INPUT,
            u128_val(1979),
            Mode::PrepareOnly,
            Reason::InvalidReceipt,
        ),
        (
            OUTPUT,
            u128_val(1011),
            Mode::PrepareOnly,
            Reason::InvalidReceipt,
        ),
    ] {
        let client = client(amount, receipt, mode);
        let quote = client.quote(SELL, BUY, amount, 100).unwrap();
        let Error::Prepare(err) = client.prepare_swap(&quote, &OPTIONS).unwrap_err() else {
            panic!("expected a preparation error")
        };
        assert_eq!(err.reason, reason);
        assert_eq!(err.simulation_ledger, Some(333));
    }
}

#[test]
fn rejects_network_changes_missing_signatures_and_edited_transactions_before_rpc() {
    let client = client(INPUT, u128_val(2000), Mode::PrepareOnly);
    let quote = client.quote(SELL, BUY, INPUT, 100).unwrap();
    let other = AquariusClient::with_transport(
        Network::Mainnet,
        Network::Mainnet.endpoints(),
        Mock {
            amount: INPUT,
            receipt: u128_val(2000),
            mode: Mode::PrepareOnly,
        },
    );
    assert!(matches!(
        other.prepare_swap(&quote, &OPTIONS),
        Err(Error::Invalid(_))
    ));
    let prepared = client.prepare_swap(&quote, &OPTIONS).unwrap();
    let unsigned = prepared.unsigned_xdr();
    assert!(matches!(
        client.submit(&prepared, &unsigned),
        Err(Error::Invalid(_))
    ));
    let mut signed = with_signature(&unsigned);
    let encode = |env| to_base64(&TransactionEnvelope::Tx(env));
    assert!(matches!(
        other.submit(&prepared, &encode(signed.clone())),
        Err(Error::Invalid(_))
    ));
    signed.tx.fee += 1;
    assert!(matches!(
        client.submit(&prepared, &encode(signed)),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn rejects_rpc_responses_for_another_transaction() {
    let client = client(INPUT, u128_val(2000), Mode::WrongHash);
    let quote = client.quote(SELL, BUY, INPUT, 100).unwrap();
    let prepared = client.prepare_swap(&quote, &OPTIONS).unwrap();
    let signed = TransactionEnvelope::Tx(with_signature(&prepared.unsigned_xdr()));
    assert!(matches!(
        client.submit(&prepared, &to_base64(&signed)),
        Err(Error::Rpc(RpcError::Malformed(_)))
    ));
    assert!(matches!(
        client.transaction_status(&prepared.hash()),
        Err(Error::Rpc(RpcError::Malformed(_)))
    ));
}

#[test]
fn lost_submission_response_retains_the_prepared_hash() {
    let client = client(INPUT, u128_val(2000), Mode::LostResponse);
    let quote = client.quote(SELL, BUY, INPUT, 100).unwrap();
    let prepared = client.prepare_swap(&quote, &OPTIONS).unwrap();
    let unsigned = prepared.unsigned_xdr();
    assert!(matches!(
        client.submit(&prepared, &unsigned),
        Err(Error::Invalid(_))
    ));
    let signed = TransactionEnvelope::Tx(with_signature(&unsigned));
    assert!(matches!(
        client.submit(&prepared, &to_base64(&signed)),
        Err(Error::UnknownSubmission(hash)) if hash == hex(&prepared.hash())
    ));
}
