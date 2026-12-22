//! Provider fees are charged on swap output. The path API quotes the gross
//! amount, while the collector enforces the user's net payout.
mod collector;
pub use collector::{ClaimedFees, FeeCollector, deployed_collector};

use super::{AquariusClient, Error, Quote, token_amount};
use crate::{
    Amount, Contract, Network, PathError, Plan, PreparedSwap, SwapKind, TxOptions,
    address::parse_address,
    order::{I128_MAX, invocation},
    prepare::SwapPreview,
    route::{self, RouteError},
    scval::{i128_val, u128_val},
    swap, tx,
};
use serde_json::Value;
use stellar_xdr::{Operation, ScAddress, ScVal};

/// The denominator must match the one used when deploying the collector.
/// Collector contracts have no denominator getter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderFeeConfig {
    collector: Contract,
    fraction: u32,
    denominator: u32,
    recipient: Option<ScAddress>,
}

impl ProviderFeeConfig {
    pub fn new(
        contract_id: Contract,
        fee_fraction: u32,
        fee_denominator: u32,
    ) -> Result<Self, Error> {
        if fee_fraction >= fee_denominator {
            return Err(Error::Invalid("fee fraction must be below the denominator"));
        }
        Ok(Self {
            collector: contract_id,
            fraction: fee_fraction,
            denominator: fee_denominator,
            recipient: None,
        })
    }

    /// Set a separate swap output recipient (account or contract).
    pub fn with_recipient(mut self, address: &str) -> Result<Self, Error> {
        self.recipient = Some(parse_address(address)?);
        Ok(self)
    }

    pub fn contract_id(&self) -> Contract {
        self.collector
    }
    pub fn fee_fraction(&self) -> u32 {
        self.fraction
    }
    pub fn fee_denominator(&self) -> u32 {
        self.denominator
    }
    pub fn recipient(&self) -> Option<&ScAddress> {
        self.recipient.as_ref()
    }
    pub fn pays_source(&self, source: &[u8; 32]) -> bool {
        self.recipient()
            .is_none_or(|address| address == &tx::account(source))
    }

    /// Apply the collector's rounded-up fee. Splitting into quotient and
    /// remainder avoids overflowing the intermediate product for large tokens.
    pub fn net_amount(&self, gross: u128) -> Result<u128, Error> {
        if gross > I128_MAX {
            return Err(PathError::AmountOutOfRange.into());
        }
        let retained = u128::from(self.denominator - self.fraction);
        let denominator = u128::from(self.denominator);
        Ok(gross / denominator * retained + (gross % denominator) * retained / denominator)
    }

    /// Smallest router output that covers the fee and the requested payout.
    pub fn gross_amount(&self, net: u128) -> Result<u128, Error> {
        let retained = u128::from(self.denominator - self.fraction);
        let denominator = u128::from(self.denominator);
        let remainder = ((net % retained) * denominator).div_ceil(retained);
        (net / retained)
            .checked_mul(denominator)
            .and_then(|v| v.checked_add(remainder))
            .filter(|&v| v <= I128_MAX)
            .ok_or_else(|| PathError::AmountOutOfRange.into())
    }

    fn router_amount(&self, amount: Amount) -> Result<Amount, Error> {
        match amount {
            Amount::ExactIn(_) => Ok(amount),
            Amount::ExactOut(net) => Ok(Amount::ExactOut(self.gross_amount(net)?)),
        }
    }

    /// Build a split swap from a validated or caller-supplied route. The
    /// minimum is the amount the user must receive after fees. Pass a classic
    /// asset's code and issuer to allow opening the source's receive trustline.
    pub fn build_swap_split_operation(
        &self,
        network: Network,
        source: [u8; 32],
        plan: &Plan,
        minimum: u128,
        trustline: Option<(&str, &str)>,
    ) -> Result<Operation, Error> {
        self.operation(network, source, plan, SwapKind::Split, minimum, trustline)
    }

    fn operation(
        &self,
        network: Network,
        source: [u8; 32],
        plan: &Plan,
        kind: SwapKind,
        guard: u128,
        trustline: Option<(&str, &str)>,
    ) -> Result<Operation, Error> {
        route::check_plan(plan, &plan.token_in, &plan.token_out, plan.amount_in)?;
        for hop in plan.hops() {
            swap::check_pool_order(hop)?;
        }
        if guard > I128_MAX || (kind == SwapKind::StrictReceive && guard == 0) {
            return Err(PathError::AmountOutOfRange.into());
        }
        let user = ScVal::Address(tx::account(&source));
        let mut args = vec![user.clone()];
        if let Some(to) = self.recipient() {
            args.push(ScVal::Address(to.clone()));
        }
        let method = match (kind, self.recipient.is_some()) {
            (SwapKind::Chained, false) => "swap_chained",
            (SwapKind::Chained, true) => "swap_chained_to",
            (SwapKind::StrictReceive, false) => "swap_chained_strict_receive",
            (SwapKind::StrictReceive, true) => "swap_chained_strict_receive_to",
            (SwapKind::Split, false) => "swap_split",
            (SwapKind::Split, true) => "swap_split_to",
            (SwapKind::Pool, _) => {
                return Err(Error::Invalid("collector requires a chain or a split plan"));
            }
        };
        if kind == SwapKind::Split {
            args.extend([
                plan.split_stages().map_err(RouteError::from)?,
                plan.token_in.to_sc_val(),
                plan.token_out.to_sc_val(),
            ]);
        } else {
            args.extend([
                plan.swaps_chain().map_err(RouteError::from)?,
                plan.token_in.to_sc_val(),
            ]);
        }
        let (amount, debit) = if kind == SwapKind::StrictReceive {
            // The route is priced for gross output. The contract takes the
            // requested net amount and refunds any unused maximum input.
            (self.net_amount(plan.amount_out)?, guard)
        } else {
            (plan.amount_in, plan.amount_in)
        };
        args.extend([u128_val(amount), u128_val(guard), ScVal::U32(self.fraction)]);
        let mut children = Vec::new();
        if let Some((code, issuer)) = trustline {
            if !self.pays_source(&source) {
                return Err(Error::Invalid(
                    "another recipient must authorize its own trustline",
                ));
            }
            if network.classic(code, issuer)? != plan.token_out
                || parse_address(issuer)? == tx::account(&source)
            {
                return Err(Error::Invalid("invalid classic receive asset for source"));
            }
            children.push(invocation(
                &plan.token_out.to_sc_address(),
                "trust",
                vec![user.clone()],
                vec![],
            ));
        }
        children.push(invocation(
            &plan.token_in.to_sc_address(),
            "transfer",
            vec![user, self.collector.to_sc_val(), i128_val(debit as i128)],
            vec![],
        ));
        tx::source_invocation(self.collector, method, args, children)
    }
}

/// A network-bound API quote with a fixed fee config and a net slippage guard.
#[derive(Clone, Debug)]
pub struct ProviderQuote {
    quote: Quote,
    config: ProviderFeeConfig,
    net: u128,
    guard: u128,
}

impl ProviderQuote {
    fn new(quote: Quote, config: &ProviderFeeConfig, slippage_bps: u32) -> Result<Self, Error> {
        let net = config.net_amount(quote.plan.amount_out)?;
        let guard = match quote.kind {
            SwapKind::StrictReceive => quote.guard,
            // The split minimum helper applies slippage to net output. The
            // chain API applies the fee to its rounded-down gross guard.
            SwapKind::Split => route::allocation(net, 10_000 - slippage_bps),
            SwapKind::Chained => config.net_amount(quote.guard)?,
            SwapKind::Pool => {
                return Err(Error::Invalid("collector requires a chain or split plan"));
            }
        };
        Ok(Self {
            quote,
            config: config.clone(),
            net,
            guard,
        })
    }

    /// Gross route before the collector's deduction.
    pub fn plan(&self) -> &Plan {
        self.quote.plan()
    }
    pub fn amount_in(&self) -> u128 {
        self.plan().amount_in
    }
    /// Net output sent to the recipient.
    pub fn amount_out(&self) -> u128 {
        self.net
    }
    /// Maximum input for strict receive, minimum net payout otherwise.
    pub fn guard(&self) -> u128 {
        self.guard
    }
    pub fn network(&self) -> Network {
        self.quote.network()
    }
    pub fn kind(&self) -> SwapKind {
        self.quote.kind()
    }
    pub fn config(&self) -> &ProviderFeeConfig {
        &self.config
    }

    /// Decode the simulated or confirmed collector result, checking the same guard.
    pub fn decode_return(&self, value: &ScVal) -> Result<SwapPreview, Error> {
        let actual = token_amount(value).ok_or(Error::Invalid("invalid collector swap result"))?;
        match self.kind() {
            SwapKind::StrictReceive if actual <= self.guard => Ok(SwapPreview {
                amount_in: actual,
                amount_out: self.net,
            }),
            SwapKind::Chained | SwapKind::Split if actual >= self.guard => Ok(SwapPreview {
                amount_in: self.amount_in(),
                amount_out: actual,
            }),
            _ => Err(Error::Invalid("collector result violates the swap guard")),
        }
    }

    /// Build the invocation and its exact transfer authorization without a network call.
    pub fn operation(
        &self,
        source: [u8; 32],
        trustline: Option<(&str, &str)>,
    ) -> Result<Operation, Error> {
        self.config.operation(
            self.network(),
            source,
            self.plan(),
            self.kind(),
            self.guard,
            trustline,
        )
    }
}

impl AquariusClient {
    pub fn quote_with_fee(
        &self,
        sell: Contract,
        buy: Contract,
        amount: Amount,
        slippage_bps: u32,
        config: &ProviderFeeConfig,
    ) -> Result<ProviderQuote, Error> {
        let quote = self.quote(sell, buy, config.router_amount(amount)?, slippage_bps)?;
        ProviderQuote::new(quote, config, slippage_bps)
    }

    /// Reuse a reviewed chain response. For strict receive the response must
    /// have been requested for the gross output returned by gross_amount.
    pub fn quote_with_fee_from_path(
        &self,
        sell: Contract,
        buy: Contract,
        amount: Amount,
        slippage_bps: u32,
        config: &ProviderFeeConfig,
        response: &Value,
    ) -> Result<ProviderQuote, Error> {
        let amount = config.router_amount(amount)?;
        let quote = self.quote_from_path(sell, buy, amount, slippage_bps, response)?;
        ProviderQuote::new(quote, config, slippage_bps)
    }

    pub fn quote_split_with_fee(
        &self,
        sell: Contract,
        buy: Contract,
        amount_in: u128,
        slippage_bps: u32,
        config: &ProviderFeeConfig,
    ) -> Result<ProviderQuote, Error> {
        ProviderQuote::new(
            self.quote_split(sell, buy, amount_in, slippage_bps)?,
            config,
            slippage_bps,
        )
    }

    pub fn prepare_provider_swap(
        &self,
        quote: &ProviderQuote,
        options: &TxOptions,
    ) -> Result<PreparedSwap, Error> {
        self.simulate_provider_swap(quote, options, None)
    }

    pub fn prepare_provider_swap_with_trustline(
        &self,
        quote: &ProviderQuote,
        options: &TxOptions,
        code: &str,
        issuer: &str,
    ) -> Result<PreparedSwap, Error> {
        self.simulate_provider_swap(quote, options, Some((code, issuer)))
    }

    fn simulate_provider_swap(
        &self,
        quote: &ProviderQuote,
        options: &TxOptions,
        trustline: Option<(&str, &str)>,
    ) -> Result<PreparedSwap, Error> {
        if self.network != quote.network() {
            return Err(Error::Invalid("quote belongs to another network"));
        }
        self.prepare_operation(
            quote.operation(options.source, trustline)?,
            options,
            |value| quote.decode_return(value).ok(),
        )
    }
}
