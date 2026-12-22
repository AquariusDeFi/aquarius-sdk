use super::ProviderFeeConfig;
use crate::{
    Amount, AquariusClient, Contract, Error, Network, TxOptions,
    address::parse_address,
    network::address_strkey,
    order::I128_MAX,
    prepare::{ContractFailure, Prepared},
    route::RouteError,
    scval::{as_i128, as_u128, u128_val},
    tx,
};
use stellar_xdr::ScVal;

impl Network {
    /// Factory used for new collector deployments unless explicitly overridden.
    pub fn collector_factory(self) -> Contract {
        match self {
            Self::Mainnet => "CA4Q2T6FRAFYJYSMDJV7F6B7RL5PS6QS2UOZHBMCT2KSMGQRAAKP2MKO",
            Self::Testnet => "CCXU6S2PFFFESV65RHUEVJX6TSSN6BYKOCJ3S3LM5M3IXXIWAL5AV4CO",
        }
        .parse()
        .expect("valid factory preset")
    }
}

/// A collector bound to the client's network and RPC endpoint.
#[derive(Clone, Copy, Debug)]
pub struct FeeCollector<'a> {
    client: &'a AquariusClient,
    address: Contract,
}

/// For a swap, the balance used for quoting can change before execution.
/// The contract pays its configured destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimedFees {
    pub amount_in: u128,
    pub amount_out: u128,
}

impl ClaimedFees {
    /// Pass the quoted input for a conversion and None for a plain claim.
    pub fn from_return_value(value: &ScVal, quoted_input: Option<u128>) -> Result<Self, Error> {
        let amount_out = as_u128(value)
            .filter(|v| *v <= I128_MAX)
            .ok_or(Error::Invalid("invalid collector payout"))?;
        Ok(Self {
            amount_in: quoted_input.unwrap_or(amount_out),
            amount_out,
        })
    }
}

/// Read the deployed contract address from the factory's return value.
/// Use the confirmed transaction's address when attaching a new collector.
pub fn deployed_collector(value: &ScVal) -> Result<Contract, Error> {
    if let ScVal::Address(address) = value
        && let Some(id) = Contract::from_sc_address(address)
    {
        return Ok(id);
    }
    Err(Error::Invalid("expected a contract address"))
}

impl AquariusClient {
    pub fn fee_collector(&self, address: Contract) -> FeeCollector<'_> {
        FeeCollector {
            client: self,
            address,
        }
    }

    /// The transaction source becomes the operator and the default destination.
    /// Use the same denominator when quoting through this collector.
    pub fn prepare_deploy_fee_collector(
        &self,
        max_fee_fraction: u32,
        fee_denominator: u32,
        fee_destination: Option<&str>,
        factory: Option<Contract>,
        options: &TxOptions,
    ) -> Result<Prepared<Contract>, Error> {
        if fee_denominator == 0 || max_fee_fraction > fee_denominator / 5 {
            return Err(Error::Invalid(
                "factory requires a positive denominator and a maximum fee up to 20%",
            ));
        }
        let operator = tx::account(&options.source);
        let destination = fee_destination
            .map(parse_address)
            .transpose()?
            .unwrap_or_else(|| operator.clone());
        let op = tx::source_invocation(
            factory.unwrap_or_else(|| self.network.collector_factory()),
            "deploy_swap_fee_contract",
            vec![
                ScVal::Address(operator),
                ScVal::Address(destination),
                ScVal::U32(max_fee_fraction),
                ScVal::U32(fee_denominator),
            ],
            vec![],
        )?;
        self.prepare_operation(op, options, |value| deployed_collector(value).ok())
    }
}

impl FeeCollector<'_> {
    pub fn address(&self) -> Contract {
        self.address
    }

    pub fn fee_destination(&self) -> Result<String, Error> {
        match self
            .client
            .read_contract(self.address, "get_fee_destination", vec![])?
        {
            ScVal::Address(address) => Ok(address_strkey(&address)),
            _ => Err(Error::Invalid("invalid fee destination")),
        }
    }

    pub fn router(&self) -> Result<Contract, Error> {
        deployed_collector(
            &self
                .client
                .read_contract(self.address, "get_router", vec![])?,
        )
    }

    pub fn max_fee_fraction(&self) -> Result<u32, Error> {
        match self
            .client
            .read_contract(self.address, "get_max_swap_fee_fraction", vec![])?
        {
            ScVal::U32(max) => Ok(max),
            _ => Err(Error::Invalid("invalid maximum collector fee")),
        }
    }

    /// An absent token balance entry means the collector has not held this token.
    pub fn balance(&self, token: Contract) -> Result<u128, Error> {
        let result = self
            .client
            .read_contract(token, "balance", vec![self.address.to_sc_val()]);
        match result {
            Err(Error::Prepare(error)) if error.failure == Some(ContractFailure::MissingValue) => {
                Ok(0)
            }
            other => as_i128(&other?)
                .and_then(|n| u128::try_from(n).ok())
                .ok_or(Error::Invalid("invalid collector balance")),
        }
    }

    pub fn fee_config(&self, fraction: u32, denominator: u32) -> Result<ProviderFeeConfig, Error> {
        ProviderFeeConfig::new(self.address, fraction, denominator)
    }

    pub fn prepare_claim(
        &self,
        token: Contract,
        options: &TxOptions,
    ) -> Result<Prepared<ClaimedFees>, Error> {
        let op = tx::source_invocation(
            self.address,
            "claim_fees",
            vec![
                ScVal::Address(tx::account(&options.source)),
                token.to_sc_val(),
            ],
            vec![],
        )?;
        self.client.prepare_operation(op, options, |value| {
            ClaimedFees::from_return_value(value, None).ok()
        })
    }

    /// Fetch the collector balance and a fresh exact-input quote for the entire balance.
    pub fn prepare_claim_and_swap(
        &self,
        token: Contract,
        to: Contract,
        slippage_bps: u32,
        options: &TxOptions,
    ) -> Result<Prepared<ClaimedFees>, Error> {
        crate::client::check_request(token, to, 1, slippage_bps)?;
        let amount = self.balance(token)?;
        if amount == 0 {
            return Err(Error::Invalid("nothing to claim"));
        }
        let quote = self
            .client
            .quote(token, to, Amount::ExactIn(amount), slippage_bps)?;
        let args = vec![
            ScVal::Address(tx::account(&options.source)),
            quote.plan().swaps_chain().map_err(RouteError::from)?,
            token.to_sc_val(),
            u128_val(quote.guard()),
        ];
        // Only the operator's call requires authorization. The collector
        // controls its own token transfers.
        let op = tx::source_invocation(self.address, "claim_fees_and_swap", args, vec![])?;
        self.client.prepare_operation(op, options, |value| {
            ClaimedFees::from_return_value(value, Some(amount))
                .ok()
                .filter(|v| v.amount_out >= quote.guard())
        })
    }
}
