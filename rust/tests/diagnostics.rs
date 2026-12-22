//! Shared simulation failures and diagnostic events.
use aquarius_sdk::prepare::{ContractFailure, classify_contract_error};
use serde::Deserialize;

#[derive(Deserialize)]
struct Report {
    #[serde(default)]
    error: String,
    events_xdr: Vec<String>,
}

#[test]
fn shared_failure_diagnostics() {
    for (raw, expected) in [
        (
            include_str!("../../testdata/diagnostic_events_missing_trustline.json"),
            ContractFailure::NoTrustline,
        ),
        (
            include_str!("../../testdata/diagnostic_events_unauthorized_trust.json"),
            ContractFailure::NoTrustline,
        ),
        (
            include_str!("../../testdata/simulation_error_after_handled_probe.json"),
            ContractFailure::Slippage(2006),
        ),
        (
            include_str!("../../testdata/diagnostic_events_footprint_withdraw.json"),
            ContractFailure::StaleFootprint,
        ),
    ] {
        let reply: Report = serde_json::from_str(raw).unwrap();
        assert_eq!(
            classify_contract_error(&reply.error, &reply.events_xdr),
            expected
        );
    }
}
