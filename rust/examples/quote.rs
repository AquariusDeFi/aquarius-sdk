//! Read a testnet quote. No signing key or funded account is needed.
use aquarius_sdk::{AquariusClient, Network};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let network = Network::Testnet;
    let client = AquariusClient::new(network);
    let aqua = network.classic(
        "AQUA",
        "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER",
    )?;
    let quote = client.quote_smart(network.native(), aqua, 10_000_000, 100)?;
    println!(
        "{:?} · input {} · estimated output {} · minimum output {} (base units)",
        quote.kind(),
        quote.plan().amount_in,
        quote.plan().amount_out,
        quote.guard(),
    );
    Ok(())
}
