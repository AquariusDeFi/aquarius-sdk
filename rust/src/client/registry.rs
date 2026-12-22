//! Validated reads from the limit order registry and settlement transaction preparation.
use super::{AquariusClient, Error};
use crate::{
    Contract, FillRoute, RouteFormat, TxOptions,
    address::parse_hash,
    network::{address_strkey, network_id},
    order::{LimitOrderRecord, OrderStatus, RecordContext, parse_record},
    prepare::{PrepareError, PreparedFill, Reason, Stage},
    route, tx,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use std::collections::HashSet;
use stellar_xdr::{AccountId, PublicKey, ScAddress, Uint256};

#[derive(Debug, Clone)]
pub struct LimitOrderPage {
    pub orders: Vec<LimitOrderRecord>,
    pub next_cursor: Option<String>,
}

impl AquariusClient {
    /// Pin the trusted settlement address independently of the order registry.
    pub fn with_settlement(mut self, settlement: Contract, format: RouteFormat) -> Self {
        self.settlement = Some((settlement, format));
        self
    }

    pub(super) fn settlement(&self) -> Result<(Contract, RouteFormat), Error> {
        self.settlement
            .ok_or(Error::Invalid("configure a trusted settlement contract"))
    }

    pub fn get_limit_order(&self, order_id: &str) -> Result<LimitOrderRecord, Error> {
        let id = parse_hash(order_id).ok_or(Error::Invalid("invalid order ID"))?;
        let context = RecordContext::new(self.network.passphrase(), self.settlement()?.0);
        let record = parse_record(&self.api().get_limit_order(order_id)?, &context)?;
        if record.id() != &id {
            return Err(Error::Invalid("registry returned another order"));
        }
        Ok(record)
    }

    /// Fetch one cursor page with optional maker and status filters.
    pub fn list_limit_orders(
        &self,
        maker: Option<&str>,
        status: Option<OrderStatus>,
        cursor: Option<&str>,
        limit: u8,
    ) -> Result<LimitOrderPage, Error> {
        let context = RecordContext::new(self.network.passphrase(), self.settlement()?.0);
        if !(1..=100).contains(&limit) {
            return Err(Error::Invalid("page size must be 1 to 100"));
        }
        let mut url = format!(
            "{}/orders/?limit={limit}",
            self.endpoints.registry.trim_end_matches('/')
        );
        if let Some(maker) = maker {
            url.push_str(&format!(
                "&maker={}",
                utf8_percent_encode(maker, NON_ALPHANUMERIC)
            ));
        }
        if let Some(status) = status {
            url.push_str(&format!("&status={}", status.as_str().to_ascii_lowercase()));
        }
        if let Some(cursor) = cursor {
            url.push_str(&format!(
                "&cursor={}",
                utf8_percent_encode(cursor, NON_ALPHANUMERIC)
            ));
        }
        let page = self.transport.request(&url, None)?;
        let rows = page["orders"]
            .as_array()
            .filter(|v| v.len() <= usize::from(limit))
            .ok_or(Error::Invalid("invalid order page"))?;
        let mut orders = Vec::with_capacity(rows.len());
        for row in rows {
            let record = parse_record(row, &context)?;
            if status.is_some_and(|s| record.status() != s)
                || maker.is_some_and(|m| record.order().maker_strkey() != m)
            {
                return Err(Error::Invalid("order does not match registry filter"));
            }
            orders.push(record);
        }
        let next_cursor = match &page["next_cursor"] {
            Value::Null => None,
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) if n.is_u64() => Some(n.to_string()),
            _ => return Err(Error::Invalid("invalid registry cursor")),
        };
        if next_cursor.is_some() && next_cursor.as_deref() == cursor {
            return Err(Error::Invalid("repeated registry cursor"));
        }
        Ok(LimitOrderPage {
            orders,
            next_cursor,
        })
    }

    /// Follow open orders to the end of the registry, rejecting duplicates and loops.
    pub fn open_limit_orders(&self, maker: Option<&str>) -> Result<Vec<LimitOrderRecord>, Error> {
        let mut orders = Vec::new();
        let mut ids = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor = None;
        for _ in 0..10_000 {
            let page =
                self.list_limit_orders(maker, Some(OrderStatus::Open), cursor.as_deref(), 100)?;
            for record in page.orders {
                if !ids.insert(*record.id()) {
                    return Err(Error::Invalid("duplicate order ID"));
                }
                orders.push(record);
            }
            let Some(next) = page.next_cursor else {
                return Ok(orders);
            };
            if !cursors.insert(next.clone()) {
                return Err(Error::Invalid("repeated registry cursor"));
            }
            cursor = Some(next);
        }
        Err(Error::Invalid("too many order pages"))
    }

    /// Prepare a fill from a plan or router chain XDR, with the source as reward recipient.
    /// No path lookup is performed. The settlement enforces the order price and validity window.
    pub fn prepare_fill<'a>(
        &self,
        record: &LimitOrderRecord,
        input: impl Into<FillRoute<'a>>,
        options: &TxOptions,
    ) -> Result<PreparedFill, Error> {
        let (settlement, format) = self.settlement()?;
        let native = self.network.native();
        if !record.matches_context(&network_id(self.network.passphrase()), settlement, native) {
            return Err(PrepareError::new(Stage::Validation, Reason::InvalidContext).into());
        }
        if record.status() != OrderStatus::Open {
            return Err(PrepareError::new(Stage::Validation, Reason::OrderNotOpen).into());
        }
        let order = record.order();
        let invalid = || PrepareError::new(Stage::Route, Reason::InvalidRoute);
        let input = input.into();
        if let FillRoute::Plan(plan) | FillRoute::Split(plan) = input
            && plan.amount_out < order.required_router_min(&native).ok_or_else(invalid)?
        {
            return Err(invalid().into());
        }
        let reward = ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(
            options.source,
        ))));
        let args = route::fill_parameters(record, &reward, input, format)?;
        let auth = record.authorization().cloned().into_iter().collect();
        let op = tx::invocation(settlement, "fill", args, auth);
        Ok(self
            .assembly(&self.rpc())
            .prepare(options, op, Some(record), |value| {
                record
                    .validate_fill_receipt(&address_strkey(&reward), value)
                    .ok()
            })?)
    }
}
