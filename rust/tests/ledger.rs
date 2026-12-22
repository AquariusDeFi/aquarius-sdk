use aquarius_sdk::{
    AquariusClient, Error, Network,
    transport::{Transport, TransportError},
};
use serde_json::{Value, json};
use std::time::Duration;

struct Health {
    budget: Duration,
    late: bool,
}

impl Transport for Health {
    fn request(&self, _: &str, _: Option<&Value>) -> Result<Value, TransportError> {
        panic!("ledger polling must supply a timeout")
    }

    fn request_with_timeout(
        &self,
        _: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let request = body.unwrap();
        assert_eq!(request["method"], "getHealth");
        assert!(!timeout.is_zero() && timeout <= self.budget);
        if self.late {
            std::thread::sleep(timeout);
        }
        Ok(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"latestLedger":101}}))
    }
}

fn wait(budget: Duration, late: bool) -> Result<u32, Error> {
    let net = Network::Testnet;
    AquariusClient::with_transport(net, net.endpoints(), Health { budget, late })
        .wait_for_next_ledger(Some(100), budget)
}

#[test]
fn ledger_poll_bounds_the_request_and_accepts_a_timely_reply() {
    assert_eq!(wait(Duration::from_secs(1), false).unwrap(), 101);
}

#[test]
fn a_newer_ledger_arriving_after_the_deadline_still_times_out() {
    assert!(matches!(
        wait(Duration::from_millis(10), true),
        Err(Error::Timeout("the next ledger"))
    ));
}
