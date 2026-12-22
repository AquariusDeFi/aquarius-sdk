//! High-level swap execution, resource-aware preparation and final settlement receipts.
use super::{AquariusClient, Error, Quote, check_request, token_amount};
use crate::{
    Amount, Asset, Contract, Hop, Plan, Signer, SwapKind, TxOptions,
    address::hex,
    fees::ProviderFeeConfig,
    network::address_strkey,
    order::{FillReceipt, LimitOrderRecord},
    path,
    prepare::{ContractFailure, PreparedSwap, SwapPreview},
    resources::{PreparedSwapWithBudget, prepare_swap_with_resource_retry},
    tx,
};

use std::{thread::sleep, time::Duration};
use stellar_xdr::ScVal;

#[derive(Debug, Clone)]
pub struct SwapRequest {
    pub sell: Asset,
    pub buy: Asset,
    pub amount: Amount,
    pub slippage_bps: u32,
    pub provider_fee: Option<ProviderFeeConfig>,
    /// Only confirmed slippage failures and simulated guard failures can trigger a re-quote.
    pub retries: u32,
}

impl SwapRequest {
    pub fn new(sell: Asset, buy: Asset, amount: Amount) -> Self {
        Self {
            sell,
            buy,
            amount,
            slippage_bps: 100,
            provider_fee: None,
            retries: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receipt {
    pub hash: [u8; 32],
    pub ledger: u32,
    pub amount_in: u128,
    pub amount_out: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillResult {
    pub hash: [u8; 32],
    pub ledger: u32,
    pub receipt: FillReceipt,
}

impl Quote {
    /// Decode the fixed-input or fixed-output amount from simulation or final metadata.
    pub fn decode_return(&self, value: &ScVal) -> Result<SwapPreview, Error> {
        let actual = token_amount(value).ok_or(Error::Invalid("invalid swap result"))?;
        match self.kind {
            SwapKind::StrictReceive if actual <= self.guard => Ok(SwapPreview {
                amount_in: actual,
                amount_out: self.plan.amount_out,
            }),
            SwapKind::StrictReceive => Err(Error::Invalid("maximum input exceeded")),
            _ if actual >= self.guard => Ok(SwapPreview {
                amount_in: self.plan.amount_in,
                amount_out: actual,
            }),
            _ => Err(Error::Invalid("minimum output not reached")),
        }
    }
}

fn receive_asset<'a>(asset: &'a Asset, source: &[u8; 32]) -> Option<(&'a str, &'a str)> {
    match asset {
        Asset::Classic { code, issuer } if *issuer != address_strkey(&tx::account(source)) => {
            Some((code, issuer))
        }
        _ => None,
    }
}

fn retry_slippage<T>(retries: u32, mut run: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    let mut attempt = 0;
    loop {
        match run() {
            Err(err)
                if attempt < retries
                    && matches!(err.contract_failure(), Some(ContractFailure::Slippage(_))) =>
            {
                sleep(Duration::from_millis(match attempt {
                    0 => 0,
                    1 => 1500,
                    _ => 3000,
                }));
                attempt += 1;
            }
            result => return result,
        }
    }
}

impl AquariusClient {
    /// Preserve a reviewed quote, including the guard, through signing and confirmation.
    /// This path simulates the swap without running [crate::SwapResourceLimits::check_prepared].
    pub fn execute_quote(
        &self,
        quote: &Quote,
        receive: &Asset,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Receipt, Error> {
        if self.network != quote.network
            || receive.contract_id(self.network)? != quote.plan.token_out
        {
            return Err(Error::Invalid("quote and receive asset do not match"));
        }
        let prepared =
            self.prepare_with_restore(signer, timeout, |options| {
                match receive_asset(receive, &options.source) {
                    Some((code, issuer)) => {
                        self.prepare_swap_with_trustline(quote, options, code, issuer)
                    }
                    None => self.prepare_swap(quote, options),
                }
            })?;
        let confirmed = self.execute(&prepared, signer, timeout)?;
        let result = confirmed
            .return_value
            .as_ref()
            .and_then(|v| quote.decode_return(v).ok())
            .ok_or_else(|| Error::InvalidConfirmation(hex(&confirmed.hash)))?;
        Ok(Receipt {
            hash: confirmed.hash,
            ledger: confirmed.ledger,
            amount_in: result.amount_in,
            amount_out: result.amount_out,
        })
    }

    /// Execute a reviewed provider quote. This path simulates the swap without
    /// running [crate::SwapResourceLimits::check_prepared].
    pub fn execute_provider_quote(
        &self,
        quote: &crate::fees::ProviderQuote,
        receive: &Asset,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Receipt, Error> {
        if self.network != quote.network()
            || receive.contract_id(self.network)? != quote.plan().token_out
        {
            return Err(Error::Invalid("quote and receive asset do not match"));
        }
        let prepared =
            self.prepare_with_restore(signer, timeout, |options| {
                match receive_asset(receive, &options.source) {
                    Some((code, issuer)) if quote.config().pays_source(&options.source) => {
                        self.prepare_provider_swap_with_trustline(quote, options, code, issuer)
                    }
                    _ => self.prepare_provider_swap(quote, options),
                }
            })?;
        let confirmed = self.execute(&prepared, signer, timeout)?;
        let result = confirmed
            .return_value
            .as_ref()
            .and_then(|v| quote.decode_return(v).ok())
            .ok_or_else(|| Error::InvalidConfirmation(hex(&confirmed.hash)))?;
        Ok(Receipt {
            hash: confirmed.hash,
            ledger: confirmed.ledger,
            amount_in: result.amount_in,
            amount_out: result.amount_out,
        })
    }

    /// Exact input prefers split routing when no collector is selected.
    pub fn swap(
        &self,
        request: &SwapRequest,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Receipt, Error> {
        let sell = request.sell.contract_id(self.network)?;
        let buy = request.buy.contract_id(self.network)?;
        retry_slippage(request.retries, || {
            if let Some(config) = &request.provider_fee {
                let quote =
                    self.quote_with_fee(sell, buy, request.amount, request.slippage_bps, config)?;
                return self.execute_provider_quote(&quote, &request.buy, signer, timeout);
            }
            let quote = match request.amount {
                Amount::ExactIn(amount) => {
                    self.quote_smart(sell, buy, amount, request.slippage_bps)?
                }
                amount => self.quote(sell, buy, amount, request.slippage_bps)?,
            };
            self.execute_quote(&quote, &request.buy, signer, timeout)
        })
    }

    /// Keep a swap in one user-selected pool. Each retry asks the router for a fresh estimate.
    pub fn swap_pool(
        &self,
        hop: &Hop,
        request: &SwapRequest,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Receipt, Error> {
        let Amount::ExactIn(amount) = request.amount else {
            return Err(Error::Invalid("single-pool swaps require exact input"));
        };
        if request.provider_fee.is_some()
            || request.sell.contract_id(self.network)? != hop.token_in
            || request.buy.contract_id(self.network)? != hop.token_out
        {
            return Err(Error::Invalid("invalid single-pool request"));
        }
        retry_slippage(request.retries, || {
            let quote = self.quote_pool(hop, amount, request.slippage_bps)?;
            self.execute_quote(&quote, &request.buy, signer, timeout)
        })
    }

    fn budget_plan(
        &self,
        sell: Contract,
        buy: Contract,
        input: u128,
        budget: u32,
    ) -> Result<Plan, Error> {
        let response = self
            .api()
            .find_path_split(sell, buy, input, Some(budget), None)?;
        Ok(path::parse_split(&response, sell, buy, input)?)
    }

    /// Simulate a higher search budget, then try a less expensive route at most once.
    /// The original output guard remains fixed across both simulations.
    /// This is the only high-level path that automatically loads network resource
    /// limits and calls [crate::SwapResourceLimits::check_prepared] before signing.
    /// Pass the resulting prepared swap to [Self::execute] when ready to sign.
    pub fn prepare_adaptive_swap(
        &self,
        request: &SwapRequest,
        options: &TxOptions,
    ) -> Result<PreparedSwapWithBudget<PreparedSwap>, Error> {
        let Amount::ExactIn(input) = request.amount else {
            return Err(Error::Invalid("adaptive routing requires exact input"));
        };
        let sell = request.sell.contract_id(self.network)?;
        let buy = request.buy.contract_id(self.network)?;
        check_request(sell, buy, input, request.slippage_bps)?;
        let plan = self.budget_plan(sell, buy, input, 7000)?;
        let config = request.provider_fee.as_ref();
        let net = if let Some(provider) = config {
            provider.net_amount(plan.amount_out)?
        } else {
            plan.amount_out
        };
        let guard = crate::route::allocation(net, 10_000 - request.slippage_bps);
        if guard == 0 {
            return Err(Error::Invalid("adaptive swap minimum must be positive"));
        }
        let gross_guard = if let Some(provider) = config {
            provider.gross_amount(guard)?
        } else {
            guard
        };
        let trust = receive_asset(&request.buy, &options.source);
        prepare_swap_with_resource_retry(
            &plan,
            gross_guard,
            |plan| {
                let prepared = if let Some(provider) = config {
                    let op = provider.build_swap_split_operation(
                        self.network,
                        options.source,
                        plan,
                        guard,
                        trust.filter(|_| provider.pays_source(&options.source)),
                    )?;
                    self.prepare_operation(op, options, |v| {
                        token_amount(v)
                            .filter(|n| *n >= guard)
                            .map(|amount_out| SwapPreview {
                                amount_in: input,
                                amount_out,
                            })
                    })?
                } else {
                    let quote = Quote {
                        network: self.network,
                        plan: plan.clone(),
                        kind: SwapKind::Split,
                        guard,
                    };
                    match trust {
                        Some((code, issuer)) => {
                            self.prepare_swap_with_trustline(&quote, options, code, issuer)?
                        }
                        None => self.prepare_swap(&quote, options)?,
                    }
                };
                self.load_swap_resource_limits()?
                    .check_prepared(&prepared)?;
                Ok(prepared)
            },
            |budget| self.budget_plan(sell, buy, input, budget),
            |_| {},
        )
    }

    /// Submit the order with the caller's chosen route and validate the final receipt.
    /// Fills use settlement simulation and skip the swap-specific
    /// [crate::SwapResourceLimits::check_prepared] check.
    pub fn fill<'a>(
        &self,
        record: &LimitOrderRecord,
        route: impl Into<crate::FillRoute<'a>>,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<FillResult, Error> {
        let options = self.options_for_signer(signer, timeout)?;
        let prepared = self.prepare_fill(record, route, &options)?;
        let confirmed = self.execute(&prepared, signer, timeout)?;
        let recipient = address_strkey(&tx::account(&options.source));
        let receipt = confirmed
            .return_value
            .as_ref()
            .and_then(|value| record.validate_fill_receipt(&recipient, value).ok())
            .ok_or_else(|| Error::InvalidConfirmation(hex(&confirmed.hash)))?;
        Ok(FillResult {
            hash: confirmed.hash,
            ledger: confirmed.ledger,
            receipt,
        })
    }
}
