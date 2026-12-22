//! RPC responses can include both an automatic restore list and a legacy preamble.
use aquarius_sdk::{
    rpc::{RpcError, Simulation},
    scval::to_base64,
    xdr::{
        Hash, LedgerKey, LedgerKeyContractCode, ScVal, SorobanResourcesExtV0,
        SorobanTransactionData, SorobanTransactionDataExt,
    },
};
use serde_json::{Value, json};

fn preamble() -> Value {
    json!({"transactionData": to_base64(&SorobanTransactionData::default()), "minResourceFee": "17"})
}

#[test]
fn automatic_restore_keeps_the_invocation_result_and_resources() {
    let mut data = SorobanTransactionData::default();
    data.resources.footprint.read_write = vec![LedgerKey::ContractCode(LedgerKeyContractCode {
        hash: Hash([7; 32]),
    })]
    .try_into()
    .unwrap();
    data.ext = SorobanTransactionDataExt::V1(SorobanResourcesExtV0 {
        archived_soroban_entries: vec![0].try_into().unwrap(),
    });
    let mut reply = json!({
        "latestLedger": 123, "transactionData": to_base64(&data), "minResourceFee": "81",
        "results": [{"xdr": to_base64(&ScVal::U32(42))}]
    });
    let expected = Simulation::parse(reply.clone()).unwrap();
    reply["restorePreamble"] = preamble();
    assert_eq!(Simulation::parse(reply).unwrap(), expected);
}

#[test]
fn standalone_restore_still_requires_a_separate_transaction() {
    let reply = json!({"latestLedger": 123,"restorePreamble": preamble()});
    let Err(RpcError::RestoreRequired(restore)) = Simulation::parse(reply) else {
        panic!("missing restore preamble");
    };
    assert_eq!(restore.latest_ledger, 123);
    assert_eq!(restore.min_resource_fee, 17);
    assert_eq!(
        restore.transaction_data,
        to_base64(&SorobanTransactionData::default())
    );
}

#[test]
fn result_without_automatic_restore_indices_does_not_skip_the_preamble() {
    let reply = json!({
        "latestLedger": 123, "transactionData": to_base64(&SorobanTransactionData::default()),
        "minResourceFee": "81", "results": [{"xdr": to_base64(&ScVal::Void)}],
        "restorePreamble": preamble()
    });
    assert!(matches!(
        Simulation::parse(reply),
        Err(RpcError::RestoreRequired(_))
    ));
}
