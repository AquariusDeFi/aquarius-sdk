//! Public API request and fallback behavior with an offline transport.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use aquarius_sdk::{
    Amount, AquariusClient, Contract, Error, Network, PathError, SwapKind,
    transport::{Transport, TransportError},
};
use serde_json::{Value, json};

type Step = (&'static str, Result<Value, TransportError>);

#[derive(Clone)]
struct Mock {
    body: Value,
    steps: Arc<Mutex<VecDeque<Step>>>,
}

impl Mock {
    fn for_amount(
        amount: u128,
        steps: impl IntoIterator<Item = Step>,
    ) -> (Self, Contract, Contract) {
        let body = json!({
            "token_in_address": fixtures()["request"]["token_in_address"],
            "token_out_address": fixtures()["request"]["token_out_address"],
            "amount": amount.to_string(),
        });
        let sell = body["token_in_address"].as_str().unwrap().parse().unwrap();
        let buy = body["token_out_address"].as_str().unwrap().parse().unwrap();
        let steps = Arc::new(Mutex::new(steps.into_iter().collect()));
        (Self { body, steps }, sell, buy)
    }

    fn client(&self) -> AquariusClient {
        AquariusClient::with_transport(Network::Testnet, Network::Testnet.endpoints(), self.clone())
    }

    fn done(&self) {
        assert!(self.steps.lock().unwrap().is_empty(), "missing API call");
    }
}

impl Transport for Mock {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        let (endpoint, reply) = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected API call");
        assert_eq!(
            url,
            format!("{}/{endpoint}/", Network::Testnet.endpoints().api)
        );
        assert_eq!(body, Some(&self.body));
        reply
    }
}

fn fixtures() -> &'static Value {
    static DATA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("../../testdata/split-plans.json")).unwrap()
    })
}

fn chain() -> Value {
    serde_json::from_str(include_str!(
        "../../testdata/find_path_testnet_xlm_aqua.json"
    ))
    .unwrap()
}

fn http(status: u16) -> TransportError {
    TransportError::Http {
        status,
        retry_after: (status == 429).then(|| "10".to_owned()),
    }
}

#[test]
fn direct_quote_preserves_large_amounts_and_normalizes_the_api_url() {
    let input = i128::MAX as u128;
    let (mock, sell, buy) = Mock::for_amount(input, [("find-path", Ok(chain()))]);
    let mut endpoints = Network::Testnet.endpoints();
    endpoints.api.push('/');
    let client = AquariusClient::with_transport(Network::Testnet, endpoints, mock.clone());
    let quote = client.quote(sell, buy, Amount::ExactIn(input), 0).unwrap();
    assert_eq!(quote.kind(), SwapKind::Chained);
    assert_eq!(quote.plan().amount_in, input);
    assert_eq!(quote.guard(), 28_761_343_822);
    mock.done();
}

#[test]
fn smart_and_explicit_split_keep_the_split_entry_point() {
    let input = 200_000_000_003;
    for name in ["single", "diamond"] {
        let response = &fixtures()["plans"][name]["response"];
        let step = ("find-path-split", Ok(response.clone()));
        let (mock, sell, buy) = Mock::for_amount(input, [step.clone(), step]);
        let client = mock.client();
        let smart = client.quote_smart(sell, buy, input, 50).unwrap();
        let split = client.quote_split(sell, buy, input, 50).unwrap();
        assert_eq!(smart.plan(), split.plan());
        for quote in [smart, split] {
            assert_eq!(quote.network(), Network::Testnet);
            assert_eq!(quote.kind(), SwapKind::Split);
            assert_eq!(quote.plan().is_chain(), name == "single");
            assert_eq!(quote.guard(), quote.plan().amount_out * 9_950 / 10_000);
        }
        mock.done();
    }
}

#[test]
fn strict_receive_posts_the_requested_output_and_rounds_up_the_input() {
    let output = 9_007_199_254_740_993;
    let mut response = chain();
    response["amount"] = json!(10_001);
    response["amount_with_fee"] = json!(10_001);
    let (mock, sell, buy) = Mock::for_amount(output, [("find-path-strict-receive", Ok(response))]);
    let client = mock.client();
    let quote = client
        .quote(sell, buy, Amount::ExactOut(output), 5)
        .unwrap();
    assert_eq!(quote.kind(), SwapKind::StrictReceive);
    assert_eq!(quote.plan().amount_in, 10_001);
    assert_eq!(quote.plan().amount_out, output);
    assert_eq!(quote.guard(), 10_007);
    mock.done();
}

#[test]
fn smart_falls_back_to_chained_on_unsupported_endpoints_only() {
    let input = 1_000_000;
    for status in [404, 405] {
        let (mock, sell, buy) = Mock::for_amount(
            input,
            [
                ("find-path-split", Err(http(status))),
                ("find-path", Ok(chain())),
            ],
        );
        let client = mock.client();
        let quote = client.quote_smart(sell, buy, input, 10).unwrap();
        assert_eq!(quote.kind(), SwapKind::Chained);
        assert_eq!(quote.plan().amount_in, input);
        assert_eq!(quote.guard(), quote.plan().amount_out * 9_990 / 10_000);
        mock.done();
    }
}

#[test]
fn smart_propagates_transport_and_validation_errors_without_retrying() {
    let input = 200_000_000_003;
    let mut malformed = fixtures()["plans"]["diamond"]["response"].clone();
    malformed["stages_xdr"] = json!("");
    let (mock, sell, buy) = Mock::for_amount(
        input,
        [
            ("find-path-split", Err(http(429))),
            ("find-path-split", Err(http(502))),
            ("find-path-split", Err(TransportError::Connection)),
            ("find-path-split", Err(TransportError::InvalidResponse)),
            ("find-path-split", Ok(malformed)),
            (
                "find-path-split",
                Ok(fixtures()["noRoute"]["response"].clone()),
            ),
            ("find-path-split", Err(http(404))),
        ],
    );
    let client = mock.client();
    let smart = || client.quote_smart(sell, buy, input, 50);
    for expected in [
        http(429),
        http(502),
        TransportError::Connection,
        TransportError::InvalidResponse,
    ] {
        assert!(matches!(smart(), Err(Error::Transport(actual)) if actual == expected));
    }
    assert!(matches!(smart(), Err(Error::Path(PathError::Invalid(_)))));
    assert!(matches!(smart(), Err(Error::Path(PathError::NoRoute))));
    assert!(
        matches!(client.quote_split(sell, buy, input, 50), Err(Error::Transport(actual)) if actual == http(404))
    );
    mock.done();
}

#[test]
fn invalid_requests_are_rejected_before_io() {
    let (mock, sell, buy) = Mock::for_amount(1, []);
    let client = mock.client();
    for amount in [0, (i128::MAX as u128) + 1] {
        assert!(client.quote(sell, buy, Amount::ExactIn(amount), 0).is_err());
        assert!(
            client
                .quote(sell, buy, Amount::ExactOut(amount), 0)
                .is_err()
        );
        assert!(client.quote_split(sell, buy, amount, 0).is_err());
        assert!(client.quote_smart(sell, buy, amount, 0).is_err());
    }
    assert!(client.quote(sell, sell, Amount::ExactIn(1), 0).is_err());
    assert!(client.quote_split(sell, sell, 1, 0).is_err());
    assert!(client.quote_smart(sell, sell, 1, 0).is_err());
    assert!(
        client
            .quote(sell, buy, Amount::ExactOut(1), 10_000)
            .is_err()
    );
    assert!(client.quote_split(sell, buy, 1, 10_000).is_err());
    assert!(client.quote_smart(sell, buy, 1, 10_000).is_err());
}

#[test]
fn previously_fetched_paths_keep_their_amount_mode_and_make_no_http_calls() {
    let (mock, sell, buy) = Mock::for_amount(1, []);
    let a = mock.client();
    let data = chain();
    let exact = a
        .quote_from_path(sell, buy, Amount::ExactIn(10_001), 100, &data)
        .unwrap();
    assert!(exact.is_exact_input());
    assert_eq!(
        (exact.amount_in(), exact.amount_out()),
        (10_001, 28_761_343_822)
    );
    assert_eq!(exact.guard(), exact.amount_out() * 99 / 100);
    let strict = a
        .quote_from_path(sell, buy, Amount::ExactOut(42), 100, &data)
        .unwrap();
    assert!(!strict.is_exact_input());
    assert_eq!(strict.amount_out(), 42);
    assert_eq!(strict.guard(), (strict.amount_in() * 101).div_ceil(100));
    assert!(
        a.quote_from_path(buy, sell, Amount::ExactIn(10_001), 100, &data)
            .is_err()
    );
    let split = &fixtures()["plans"]["single"]["response"];
    let amount = split["amount_in"].as_str().unwrap().parse().unwrap();
    let quote = a
        .quote_split_from_path(sell, buy, amount, 100, split)
        .unwrap();
    assert!(quote.plan().is_chain());
    assert_eq!(quote.kind(), SwapKind::Split);
    assert!(
        a.quote_split_from_path(sell, buy, amount + 1, 100, split)
            .is_err()
    );
    mock.done();
}
