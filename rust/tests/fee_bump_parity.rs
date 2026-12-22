//! Byte-for-byte parity with the Python and JavaScript offline builders.
use aquarius_sdk::{
    address::hex, build_fee_bump, fee_bump_hash, network::network_id, scval, tx::transaction_hash,
    xdr::TransactionEnvelope,
};
use serde::Deserialize;
use stellar_strkey::ed25519::PublicKey;

#[derive(Deserialize)]
struct Vector {
    name: String,
    passphrase: String,
    fee_source: String,
    base_fee: u32,
    total: u64,
    signed_inner: String,
    unsigned_outer: String,
    inner_hash: String,
    outer_hash: String,
}

#[test]
fn shared_fee_bump_envelopes_and_hashes() {
    let cases: Vec<Vector> =
        serde_json::from_str(include_str!("../../testdata/fee-bump.json")).unwrap();
    for case in cases {
        let net = network_id(&case.passphrase);
        let source = PublicKey::from_string(&case.fee_source).unwrap().0;
        let wrap = |inner: &str, cap| build_fee_bump(inner, source, case.base_fee, cap);
        let outer = wrap(&case.signed_inner, case.total).unwrap();
        assert_eq!(
            scval::to_base64(&outer),
            case.unsigned_outer,
            "{}",
            case.name
        );
        let TransactionEnvelope::TxFeeBump(outer) = outer else {
            panic!()
        };
        assert_eq!(hex(&fee_bump_hash(&outer.tx, &net)), case.outer_hash);
        let Some(TransactionEnvelope::Tx(mut inner)) = scval::from_base64(&case.signed_inner)
        else {
            panic!()
        };
        assert_eq!(hex(&transaction_hash(&inner.tx, &net)), case.inner_hash);
        assert!(wrap(&case.signed_inner, case.total - 1).is_err());
        assert!(wrap(&case.unsigned_outer, case.total).is_err());
        inner.signatures = Default::default();
        let unsigned = scval::to_base64(&TransactionEnvelope::Tx(inner));
        assert!(wrap(&unsigned, case.total).is_err());
    }
}
