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
#[ignore = "requires testnet RPC and a liquid XLM/AQUA pool"]
fn router_pool_and_estimate() {
    let (client, sell, buy) = pair();
    let pools = client.pools_for_pair(sell, buy).unwrap();
    let pool = pools.first().expect("expected an XLM/AQUA pool");
    let quote = client.quote_pool(pool, 10_000_000, 100).unwrap();
    assert!(quote.plan().amount_out > 0);
    assert_eq!(quote.kind(), SwapKind::Pool);
    let labels = client.pools_by_addresses(&[pool.pool]).unwrap();
    assert!(labels.iter().all(|label| label.address == pool.pool));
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
    assert!(prepared.maximum_fee() >= u64::from(options.base_fee));
    let Some(TransactionEnvelope::Tx(envelope)) = scval::from_base64(&prepared.unsigned_xdr())
    else {
        panic!("expected an unsigned envelope");
    };
    assert!(envelope.signatures.is_empty());
}

#[test]
#[ignore = "requires testnet RPC, Horizon and current protocol configuration"]
fn network_settings_and_account() {
    let (client, _, _) = pair();
    let account = client.network().reward_issuer();
    assert!(client.latest_ledger().unwrap() > 0);
    assert_eq!(client.account_info(account).unwrap()["account_id"], account);
    let limits = client.load_swap_resource_limits().unwrap();
    assert!(limits.instructions > 0 && limits.transaction_size_bytes > 0);
}

#[test]
#[ignore = "requires testnet router and indexed XLM/AQUA pools"]
fn liquidity_reads() {
    let (client, sell, buy) = pair();
    let pools = client.liquidity_pools_for_pair(sell, buy).unwrap();
    let pool = pools.first().expect("expected an XLM/AQUA pool");
    assert_eq!(pool.reserves().unwrap().len(), 2);
    pool.total_shares().unwrap();
    pool.share_token().unwrap();
    client.pool_creation_fee().unwrap();
}

#[test]
#[ignore = "requires the testnet ICE proxies"]
fn ice_reads() {
    use aquarius_sdk::ice::{BalancePart, BalanceProxy, IceProxy};
    let (client, _, _) = pair();
    let owner = client.network().reward_issuer();
    let ice = client.ice();
    ice.balance(owner, BalanceProxy::Ice, BalancePart::Total)
        .unwrap();
    ice.delegations(owner, IceProxy::Upvote).unwrap();
}
