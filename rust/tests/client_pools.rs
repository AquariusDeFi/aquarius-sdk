//! Offline checks of router reads, indexed pool labels and source account lookups.

use aquarius_sdk::{
    AquariusClient, Contract, Error, Hop, Network, Plan, PoolMetadata, SwapKind, TxOptions,
    rpc::RpcError,
    scval::{bytes, from_base64, i128_val, to_base64, u128_val, vec as scvec},
    transport::{Transport, TransportError},
    xdr::{
        AccountEntry, AccountId, HostFunction, LedgerEntryData, LedgerKey, LedgerKeyAccount,
        OperationBody, PublicKey, ScAddress, ScMap, ScMapEntry, ScVal, SequenceNumber,
        TransactionEnvelope, Uint256,
    },
};
use serde_json::{Value, json};

const NET: Network = Network::Testnet;
// Exercise the direction opposite to the router's canonical token ordering.
const SELL: Contract = Contract([2; 32]);
const BUY: Contract = Contract([1; 32]);
const POOL: Contract = Contract([3; 32]);
const INDEX: [u8; 32] = [4; 32];
const SOURCE: [u8; 32] = [7; 32];

struct Mock<F>(F);

impl<F> Transport for Mock<F>
where
    F: Fn(&str, Option<&Value>) -> Value + Send + Sync,
{
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        Ok((self.0)(url, body))
    }
}

fn client(
    request: impl Fn(&str, Option<&Value>) -> Value + Send + Sync + 'static,
) -> AquariusClient {
    AquariusClient::with_transport(NET, NET.endpoints(), Mock(request))
}

fn rpc(
    method: &'static str,
    reply: impl Fn(&Value) -> Value + Send + Sync + 'static,
) -> AquariusClient {
    client(move |url, body| {
        assert_eq!(url, NET.endpoints().rpc);
        let body = body.expect("RPC requires a POST");
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["method"], method);
        json!({"jsonrpc": "2.0", "id": body["id"], "result": reply(&body["params"])})
    })
}

fn router(name: &'static str, args: Vec<ScVal>, output: ScVal) -> AquariusClient {
    rpc("simulateTransaction", move |params| {
        let encoded = params["transaction"].as_str().unwrap();
        let TransactionEnvelope::Tx(envelope) = from_base64(encoded).unwrap() else {
            panic!("expected a transaction envelope");
        };
        assert!(envelope.signatures.is_empty());
        assert_eq!(envelope.tx.operations.len(), 1);
        let OperationBody::InvokeHostFunction(host) = &envelope.tx.operations[0].body else {
            panic!("expected a host invocation");
        };
        assert!(host.auth.is_empty());
        let HostFunction::InvokeContract(call) = &host.host_function else {
            panic!("expected a router call");
        };
        assert_eq!(call.contract_address, NET.router().to_sc_address());
        assert_eq!(call.function_name.0.as_slice(), name.as_bytes());
        assert_eq!(call.args.as_slice(), args);
        json!({"latestLedger": 120, "results": [{"xdr": to_base64(&output)}]})
    })
}

fn pair() -> ScVal {
    scvec(vec![BUY.to_sc_val(), SELL.to_sc_val()])
}

fn pool_map(entries: Vec<ScMapEntry>) -> ScVal {
    ScVal::Map(Some(ScMap(entries.try_into().unwrap())))
}

fn estimate(output: ScVal) -> AquariusClient {
    router(
        "estimate_swap",
        vec![
            pair(),
            SELL.to_sc_val(),
            BUY.to_sc_val(),
            bytes(&INDEX),
            u128_val(10_000),
        ],
        output,
    )
}

fn hop() -> Hop {
    Hop {
        pool: POOL,
        pool_index: Some(INDEX),
        pool_tokens: [BUY, SELL].into(),
        token_in: SELL,
        token_out: BUY,
    }
}

#[test]
fn pool_discovery_sorts_tokens_and_direct_quotes_preserve_trade_direction() {
    let response = pool_map(vec![ScMapEntry {
        key: bytes(&INDEX),
        val: POOL.to_sc_val(),
    }]);
    let pools = router("get_pools", vec![pair()], response)
        .pools_for_pair(SELL, BUY)
        .unwrap();
    assert_eq!(pools, [hop()]);
    let quote = estimate(u128_val(9_997))
        .quote_pool(&pools[0], 10_000, 50)
        .unwrap();
    assert_eq!(quote.network(), NET);
    assert_eq!(quote.kind(), SwapKind::Pool);
    assert_eq!(quote.plan(), &Plan::direct(hop(), 10_000, 9_997));
    assert_eq!(quote.guard(), 9_947);
}

#[test]
fn pool_discovery_distinguishes_empty_maps_from_invalid_entries() {
    let discover = |value| router("get_pools", vec![pair()], value).pools_for_pair(SELL, BUY);
    assert!(discover(pool_map(vec![])).unwrap().is_empty());
    let entry = ScMapEntry {
        key: bytes(&INDEX),
        val: POOL.to_sc_val(),
    };
    for response in [
        ScVal::Void,
        pool_map(vec![ScMapEntry {
            key: bytes(&[0; 31]),
            ..entry.clone()
        }]),
        pool_map(vec![ScMapEntry {
            val: ScVal::Address(ScAddress::Account(account(SOURCE))),
            ..entry.clone()
        }]),
        pool_map(vec![entry.clone(), entry]),
    ] {
        assert!(matches!(discover(response), Err(Error::Invalid(_))));
    }
}

#[test]
fn a_direct_quote_requires_one_positive_estimate_within_token_bounds() {
    let result = json!({"xdr": to_base64(&u128_val(42))});
    for results in [vec![], vec![result.clone(), result]] {
        let client = rpc(
            "simulateTransaction",
            move |_| json!({"latestLedger": 120, "results": results}),
        );
        assert!(matches!(
            client.quote_pool(&hop(), 10_000, 0),
            Err(Error::Prepare(_))
        ));
    }
    for output in [i128_val(1), u128_val(0), u128_val(i128::MAX as u128 + 1)] {
        assert!(matches!(
            estimate(output).quote_pool(&hop(), 10_000, 0),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn indexed_pool_labels_use_the_requested_addresses_and_preserve_decimal_fees() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../testdata/pools_by_address_testnet.json")).unwrap();
    let address = |i: usize| {
        fixture["results"][i]["address"]
            .as_str()
            .unwrap()
            .parse::<Contract>()
            .unwrap()
    };
    let (constant, concentrated) = (address(0), address(1));
    let fetch = |response: Value| {
        client(move |url, body| {
            assert_eq!(
                url,
                format!(
                    "{}/pools/?address__in={concentrated},{constant}",
                    NET.endpoints().api
                )
            );
            assert!(body.is_none());
            response.clone()
        })
        .pools_by_addresses(&[concentrated, constant])
    };
    assert_eq!(
        fetch(fixture.clone()).unwrap(),
        [
            PoolMetadata {
                address: constant,
                pool_type: "constant_product".into(),
                fee: "0.0030".into()
            },
            PoolMetadata {
                address: concentrated,
                pool_type: "concentrated".into(),
                fee: "0.0030".into()
            },
        ]
    );
    let row = &fixture["results"][0];
    assert_eq!(fetch(json!({"results": [row]})).unwrap().len(), 1);
    assert!(fetch(json!({"results": [row, row]})).is_err());
    let mut unrelated = row.clone();
    unrelated["address"] = json!(POOL.to_string());
    assert!(fetch(json!({"results": [unrelated]})).is_err());
}

fn account(key: [u8; 32]) -> AccountId {
    AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(key)))
}

fn ledger_key(key: [u8; 32]) -> String {
    to_base64(&LedgerKey::Account(LedgerKeyAccount {
        account_id: account(key),
    }))
}

fn ledger_entry(key: [u8; 32], owner: [u8; 32], sequence: i64) -> Value {
    let account = LedgerEntryData::Account(AccountEntry {
        account_id: account(owner),
        seq_num: SequenceNumber(sequence),
        ..Default::default()
    });
    json!({"key": ledger_key(key), "xdr": to_base64(&account), "lastModifiedLedgerSeq": 119})
}

#[test]
fn transaction_options_require_the_requested_account_and_a_valid_next_sequence() {
    let load = |entries: Vec<Value>| {
        rpc("getLedgerEntries", move |params| {
            assert_eq!(params["keys"], json!([ledger_key(SOURCE)]));
            json!({"latestLedger": 120, "entries": entries})
        })
        .transaction_options(
            stellar_strkey::ed25519::PublicKey(SOURCE)
                .to_string()
                .as_str(),
            2_000_000_000,
        )
    };
    let options = load(vec![ledger_entry(SOURCE, SOURCE, 41)]).unwrap();
    assert_eq!(
        options,
        TxOptions {
            source: SOURCE,
            sequence: 42,
            base_fee: 100_000,
            max_time: 2_000_000_000
        }
    );
    for entries in [
        vec![],
        vec![ledger_entry([8; 32], SOURCE, 41)],
        vec![ledger_entry(SOURCE, [8; 32], 41)],
    ] {
        assert!(matches!(
            load(entries),
            Err(Error::Rpc(RpcError::Malformed(_)))
        ));
    }
    assert!(matches!(
        load(vec![ledger_entry(SOURCE, SOURCE, i64::MAX)]),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn invalid_local_inputs_and_empty_metadata_requests_avoid_io() {
    let client = client(|_, _| panic!("unexpected network request"));
    assert!(client.pools_by_addresses(&[]).unwrap().is_empty());
    assert!(client.pools_for_pair(SELL, SELL).is_err());
    assert!(client.quote_pool(&hop(), 0, 0).is_err());
    assert!(client.quote_pool(&hop(), 10_000, 10_000).is_err());
    assert!(client.transaction_options(&POOL.to_string(), 100).is_err());
    let source = stellar_strkey::ed25519::PublicKey(SOURCE).to_string();
    assert!(client.transaction_options(source.as_str(), 0).is_err());
}

#[test]
fn malformed_pool_pages_return_an_error() {
    for reply in [
        json!([]),
        json!("invalid"),
        Value::Null,
        json!({"results": false}),
    ] {
        let a = client(move |_, _| reply.clone());
        assert!(matches!(
            a.api().pools_by_addresses(&[POOL]),
            Err(Error::Invalid("invalid pool list"))
        ));
    }
}
