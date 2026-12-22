//! Optional live checks. Only quote lookups and read-only simulations.
use aquarius_sdk::{Amount, AquariusClient, Contract, Network, SwapKind};

fn pair() -> (AquariusClient, Contract, Contract) {
    let net = Network::Testnet;
    let aqua = net
        .classic(
            "AQUA",
            "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER",
        )
        .unwrap();
    (AquariusClient::new(net), net.native(), aqua)
}

#[test]
#[ignore = "requires testnet API and an XLM/AQUA route"]
fn chain_and_strict_receive() {
    let (client, sell, buy) = pair();
    let input = 10_000_000;
    let send = client
        .quote(sell, buy, Amount::ExactIn(input), 100)
        .unwrap();
    assert_eq!(send.plan().amount_in, input);
    let output = send.plan().amount_out;
    let receive = client
        .quote(sell, buy, Amount::ExactOut(output), 100)
        .unwrap();
    assert_eq!(receive.plan().amount_out, output);
    assert_eq!(receive.kind(), SwapKind::StrictReceive);
    assert!(receive.guard() >= receive.plan().amount_in);
}

#[test]
#[ignore = "requires testnet API and RPC for unsigned simulation"]
fn simulate_unsigned_swap() {
    use aquarius_sdk::{scval, xdr::TransactionEnvelope};
    use std::time::{SystemTime, UNIX_EPOCH};

    let (client, sell, buy) = pair();
    let quote = client.quote_smart(sell, buy, 10_000_000, 100).unwrap();
    // Simulate with a funded non-issuer. Paying the issuer retires the asset
    // and does not increase its balance like an ordinary recipient's.
    let account = aquarius_sdk::network::address_strkey(&aquarius_sdk::tx::account(&[0; 32]));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let options = client.transaction_options(&account, now + 300).unwrap();
    let prepared = client
        .prepare_swap_with_trustline(&quote, &options, "AQUA", client.network().reward_issuer())
        .unwrap();
    assert!(prepared.preview().amount_out >= quote.guard());
    assert!(prepared.maximum_fee() >= options.base_fee);
    let Some(TransactionEnvelope::Tx(envelope)) = scval::from_base64(&prepared.unsigned_xdr())
    else {
        panic!("expected an unsigned envelope");
    };
    assert!(envelope.signatures.is_empty());
}
