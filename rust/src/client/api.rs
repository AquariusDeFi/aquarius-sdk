//! Low-level REST access. These methods return wire data. Use the higher-level
//! quote, pool and order methods to validate it before building transactions.
use super::{AquariusClient, check_request};
use crate::{
    Amount, Contract, Error,
    address::{parse_address, parse_hash},
    transport::TransportError,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy)]
pub struct ApiClient<'a>(&'a AquariusClient);

impl AquariusClient {
    pub fn api(&self) -> ApiClient<'_> {
        ApiClient(self)
    }
}

impl ApiClient<'_> {
    fn api_url(&self) -> &str {
        self.0.endpoints.api.trim_end_matches('/')
    }
    fn registry(&self) -> &str {
        self.0.endpoints.registry.trim_end_matches('/')
    }

    pub fn find_path(&self, sell: Contract, buy: Contract, amount: Amount) -> Result<Value, Error> {
        let (endpoint, n) = match amount {
            Amount::ExactIn(n) => ("find-path", n),
            Amount::ExactOut(n) => ("find-path-strict-receive", n),
        };
        check_request(sell, buy, n, 0)?;
        let url = format!("{}/{endpoint}/", self.api_url());
        let request = json!({"token_in_address":sell.to_string(),"token_out_address":buy.to_string(),"amount":n.to_string()});
        Ok(self.0.transport.request(&url, Some(&request))?)
    }

    /// The optional server slippage is a decimal fraction. A 7000-bps search
    /// should be followed by full simulation and a bounded resource fallback.
    pub fn find_path_split(
        &self,
        sell: Contract,
        buy: Contract,
        input: u128,
        budget_bps: Option<u32>,
        slippage: Option<&str>,
    ) -> Result<Value, Error> {
        check_request(sell, buy, input, 0)?;
        let url = format!("{}/find-path-split/", self.api_url());
        let mut request = json!({"token_in_address":sell.to_string(),"token_out_address":buy.to_string(),"amount":input.to_string()});
        match budget_bps {
            None => (),
            Some(budget @ (5000 | 7000)) => request["resource_budget_bps"] = json!(budget),
            _ => return Err(Error::Invalid("expected a 5000 or 7000 bps search budget")),
        }
        if let Some(value) = slippage {
            request["slippage"] = json!(value)
        }
        Ok(self.0.transport.request(&url, Some(&request))?)
    }

    pub fn pools_by_addresses(&self, addresses: &[Contract]) -> Result<Vec<Value>, Error> {
        if addresses.is_empty() {
            return Ok(vec![]);
        }
        let query = addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let url = format!("{}/pools/?address__in={query}", self.api_url());
        let mut reply = self.0.transport.request(&url, None)?;
        let Some(Value::Array(rows)) = reply.get_mut("results").map(Value::take) else {
            return Err(Error::Invalid("invalid pool list"));
        };
        Ok(rows)
    }

    pub fn user_pools(&self, holder: &str) -> Result<Vec<Value>, Error> {
        parse_address(holder)?;
        let url = format!("{}/pools/user/{holder}/", self.api_url());
        let mut reply = match self.0.transport.request(&url, None) {
            Err(TransportError::Http { status: 404, .. }) => return Ok(vec![]),
            other => other?,
        };
        if let Some(result) = reply.get_mut("results") {
            reply = result.take()
        }
        let Value::Array(rows) = reply else {
            return Err(Error::Invalid("invalid user pools"));
        };
        Ok(rows)
    }

    pub fn create_limit_order_draft(&self, request: &Value) -> Result<Value, Error> {
        let url = format!("{}/drafts/", self.registry());
        Ok(self.0.transport.request(&url, Some(request))?)
    }
    pub fn get_limit_order(&self, order_id: &str) -> Result<Value, Error> {
        parse_hash(order_id).ok_or(Error::Invalid("invalid order ID"))?;
        let url = format!("{}/orders/{order_id}/", self.registry());
        Ok(self.0.transport.request(&url, None)?)
    }
    pub fn list_limit_orders(&self, params: &[(&str, &str)]) -> Result<Value, Error> {
        let mut url = format!("{}/orders/", self.registry());
        for (i, (key, value)) in params.iter().enumerate() {
            url.push(if i == 0 { '?' } else { '&' });
            url.push_str(&format!(
                "{}={}",
                utf8_percent_encode(key, NON_ALPHANUMERIC),
                utf8_percent_encode(value, NON_ALPHANUMERIC)
            ));
        }
        Ok(self.0.transport.request(&url, None)?)
    }

    /// Publish an already signed authorization for an existing detached order.
    /// The wallet manager validates the authorization and the returned record.
    pub fn authorize_limit_order(
        &self,
        order_id: &str,
        authorization_xdr: &str,
    ) -> Result<Value, Error> {
        parse_hash(order_id).ok_or(Error::Invalid("invalid order ID"))?;
        let url = format!("{}/orders/{order_id}/authorize/", self.registry());
        Ok(self
            .0
            .transport
            .request(&url, Some(&json!({"authorization_xdr":authorization_xdr})))?)
    }
}
