//! Blocking client for the Aquarius HTTP APIs and Stellar RPC.

pub mod api;
pub mod execution;
pub mod fees;
pub mod ice;
mod pools;
mod registry;

use crate::{
    Amount, Contract, Endpoints, Network, PathError, Plan, SwapKind, TxOptions,
    order::{I128_MAX, RecordError},
    path,
    prepare::{
        self, Assembly, ComputeCache, Headroom, PrepareError, Prepared, PreparedSwap, SwapPreview,
    },
    route::{RouteError, RouteFormat},
    rpc::{Rpc, RpcError, Submission, TransactionStatus},
    scval,
    swap::{self, ReceiveTrustline},
    transport::{Http, Transport, TransportError},
};

use std::{fmt, sync::atomic::AtomicU64};
use stellar_xdr::{Operation, ScVal, TransactionEnvelope};

pub use pools::PoolMetadata;
pub use registry::LimitOrderPage;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Address(#[from] crate::address::AddressError),
    #[error("wallet declined the transaction")]
    Rejected,
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("transaction outcome is unknown for {0}")]
    UnknownSubmission(String),
    #[error("submission rejected for {0}")]
    SubmissionRejected(String),
    #[error("transaction {hash} failed ({failure:?})")]
    Failed {
        hash: String,
        failure: crate::prepare::ContractFailure,
    },
    #[error("unexpected result for confirmed transaction {0}")]
    InvalidConfirmation(String),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error(transparent)]
    Record(#[from] RecordError),
    #[error(transparent)]
    Prepare(#[from] PrepareError),
    #[error("{0}")]
    Invalid(&'static str),
}

/// A reviewed route and its local integer slippage bound, tied to one network.
#[derive(Clone, Debug)]
pub struct Quote {
    network: Network,
    plan: Plan,
    kind: SwapKind,
    guard: u128,
}

impl Quote {
    pub fn network(&self) -> Network {
        self.network
    }
    pub fn amount_in(&self) -> u128 {
        self.plan.amount_in
    }
    pub fn amount_out(&self) -> u128 {
        self.plan.amount_out
    }
    pub fn is_exact_input(&self) -> bool {
        self.kind != SwapKind::StrictReceive
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    pub fn kind(&self) -> SwapKind {
        self.kind
    }
    /// Maximum input for strict receive, minimum output otherwise.
    pub fn guard(&self) -> u128 {
        self.guard
    }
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

/// Reuse a client for connection pooling and cached network fee settings.
pub struct AquariusClient {
    network: Network,
    endpoints: Endpoints,
    transport: Box<dyn Transport>,
    next_id: AtomicU64,
    last_ledger: std::sync::atomic::AtomicU32,
    compute: ComputeCache,
    headroom: Headroom,
    settlement: Option<(Contract, RouteFormat)>,
}

impl fmt::Debug for AquariusClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AquariusClient")
            .field("network", &self.network)
            .field("settlement", &self.settlement)
            .field("headroom", &self.headroom)
            .finish_non_exhaustive()
    }
}

fn check_request(
    sell: Contract,
    buy: Contract,
    amount: u128,
    slippage_bps: u32,
) -> Result<(), Error> {
    if sell == buy {
        return Err(Error::Invalid("tokens must differ"));
    }
    if !(1..=I128_MAX).contains(&amount) {
        return Err(PathError::AmountOutOfRange.into());
    }
    if slippage_bps >= 10_000 {
        return Err(PathError::InvalidSlippage.into());
    }
    Ok(())
}

fn token_amount(value: &ScVal) -> Option<u128> {
    let ScVal::U128(parts) = value else {
        return None;
    };
    let n = (u128::from(parts.hi) << 64) | u128::from(parts.lo);
    (1..=I128_MAX).contains(&n).then_some(n)
}

impl AquariusClient {
    pub fn new(network: Network) -> Self {
        Self::with_transport(network, network.endpoints(), Http::default())
    }

    pub fn with_transport(
        network: Network,
        endpoints: Endpoints,
        transport: impl Transport + 'static,
    ) -> Self {
        Self {
            network,
            endpoints,
            transport: Box::new(transport),
            next_id: AtomicU64::new(1),
            last_ledger: Default::default(),
            compute: ComputeCache::default(),
            headroom: Headroom::default(),
            settlement: None,
        }
    }

    pub fn network(&self) -> Network {
        self.network
    }

    /// Set fractions added to simulation estimates. Zero disables the corresponding margin.
    pub fn with_headroom(mut self, headroom: Headroom) -> Self {
        self.headroom = headroom;
        self
    }

    pub(crate) fn rpc(&self) -> Rpc<'_> {
        Rpc {
            transport: self.transport.as_ref(),
            url: &self.endpoints.rpc,
            next_id: &self.next_id,
        }
    }

    fn assembly<'a>(&'a self, rpc: &'a Rpc<'a>) -> Assembly<'a> {
        Assembly {
            rpc,
            compute: &self.compute,
            network: self.network,
            headroom: self.headroom,
        }
    }

    /// Ask the API for one chain. Exact output uses the strict receive endpoint.
    pub fn quote(
        &self,
        sell: Contract,
        buy: Contract,
        amount: Amount,
        slippage_bps: u32,
    ) -> Result<Quote, Error> {
        let (Amount::ExactIn(units) | Amount::ExactOut(units)) = amount;
        check_request(sell, buy, units, slippage_bps)?;
        let response = self.api().find_path(sell, buy, amount)?;
        self.quote_from_path(sell, buy, amount, slippage_bps, &response)
    }

    /// Build a network-bound quote from a previously fetched find-path response.
    /// No API request is made. The pair and exact side come from the caller.
    pub fn quote_from_path(
        &self,
        sell: Contract,
        buy: Contract,
        amount: Amount,
        slippage_bps: u32,
        response: &serde_json::Value,
    ) -> Result<Quote, Error> {
        let (kind, units) = match amount {
            Amount::ExactIn(n) => (SwapKind::Chained, n),
            Amount::ExactOut(n) => (SwapKind::StrictReceive, n),
        };
        check_request(sell, buy, units, slippage_bps)?;
        let plan = path::parse_chain(response, sell, buy, amount)?;
        let guard = path::guard(amount, &plan, slippage_bps)?;
        Ok(Quote {
            network: self.network,
            plan,
            kind,
            guard,
        })
    }

    /// Ask the API for a split plan. A single part still uses the split entry point.
    pub fn quote_split(
        &self,
        sell: Contract,
        buy: Contract,
        amount_in: u128,
        slippage_bps: u32,
    ) -> Result<Quote, Error> {
        check_request(sell, buy, amount_in, slippage_bps)?;
        let response = self
            .api()
            .find_path_split(sell, buy, amount_in, None, None)?;
        self.quote_split_from_path(sell, buy, amount_in, slippage_bps, &response)
    }

    /// Reuse a staged response without re-quoting or changing its entry point.
    pub fn quote_split_from_path(
        &self,
        sell: Contract,
        buy: Contract,
        amount_in: u128,
        slippage_bps: u32,
        response: &serde_json::Value,
    ) -> Result<Quote, Error> {
        check_request(sell, buy, amount_in, slippage_bps)?;
        let plan = path::parse_split(response, sell, buy, amount_in)?;
        let guard = path::guard(Amount::ExactIn(amount_in), &plan, slippage_bps)?;
        Ok(Quote {
            network: self.network,
            plan,
            kind: SwapKind::Split,
            guard,
        })
    }

    /// Prefer a split quote. Fall back only if this server lacks the split endpoint.
    pub fn quote_smart(
        &self,
        sell: Contract,
        buy: Contract,
        amount_in: u128,
        slippage_bps: u32,
    ) -> Result<Quote, Error> {
        match self.quote_split(sell, buy, amount_in, slippage_bps) {
            Err(Error::Transport(TransportError::Http {
                status: 404 | 405, ..
            })) => self.quote(sell, buy, Amount::ExactIn(amount_in), slippage_bps),
            result => result,
        }
    }

    /// Load the next sequence from RPC. The caller chooses an absolute Unix expiry in seconds.
    /// Serialize submissions or manage sequences explicitly for concurrent transactions.
    pub fn transaction_options(&self, account: &str, max_time: u64) -> Result<TxOptions, Error> {
        if max_time == 0 {
            return Err(Error::Invalid("transaction needs an expiry"));
        }
        let source = stellar_strkey::ed25519::PublicKey::from_string(account)
            .map_err(|_| Error::Invalid("invalid source account"))?
            .0;
        let sequence = prepare::account_sequence(&self.rpc(), &source)?
            .checked_add(1)
            .filter(|n| *n > 0)
            .ok_or(Error::Invalid("invalid account sequence"))?;
        Ok(TxOptions {
            source,
            sequence,
            base_fee: 100_000,
            max_time,
        })
    }

    /// Simulate a swap with pre-built authorization and return the unsigned transaction.
    pub fn prepare_swap(&self, quote: &Quote, options: &TxOptions) -> Result<PreparedSwap, Error> {
        let op = swap::swap_operation(
            self.network.router(),
            options.source,
            &quote.plan,
            quote.kind,
            quote.guard,
        )?;
        self.simulate_swap(quote, options, op)
    }

    /// Allow creation of the receive trustline for an explicitly selected classic asset.
    pub fn prepare_swap_with_trustline(
        &self,
        quote: &Quote,
        options: &TxOptions,
        code: &str,
        issuer: &str,
    ) -> Result<PreparedSwap, Error> {
        let asset = ReceiveTrustline {
            passphrase: self.network.passphrase(),
            code,
            issuer,
        };
        let op = swap::swap_operation_with_trustline(
            self.network.router(),
            options.source,
            &quote.plan,
            quote.kind,
            quote.guard,
            asset,
        )?;
        self.simulate_swap(quote, options, op)
    }

    fn simulate_swap(
        &self,
        quote: &Quote,
        options: &TxOptions,
        op: Operation,
    ) -> Result<PreparedSwap, Error> {
        if self.network != quote.network {
            return Err(Error::Invalid("quote belongs to another network"));
        }
        self.prepare_operation(op, options, |value| quote.decode_return(value).ok())
    }

    /// Send an externally signed envelope once. Only signatures may have changed.
    /// Stellar validates the signatures. A pending submission still needs a status check.
    /// If the transport loses the reply, check the hash in [Error::UnknownSubmission]
    /// before deciding whether to resend the envelope.
    pub fn submit<T>(&self, prepared: &Prepared<T>, signed_xdr: &str) -> Result<Submission, Error> {
        if self.network != prepared.network() {
            return Err(Error::Invalid("transaction belongs to another network"));
        }
        let Some(TransactionEnvelope::Tx(envelope)) = scval::from_base64(signed_xdr) else {
            return Err(Error::Invalid("expected a signed transaction envelope"));
        };
        if envelope.signatures.is_empty() || &envelope.tx != prepared.transaction() {
            return Err(Error::Invalid("transaction changed or signatures missing"));
        }
        let hash = prepared.hash();
        self.rpc()
            .send(signed_xdr, hash)
            .map_err(|error| match error {
                RpcError::Transport(_) => Error::UnknownSubmission(crate::address::hex(&hash)),
                other => Error::Rpc(other),
            })
    }

    pub fn transaction_status(&self, hash: &[u8; 32]) -> Result<TransactionStatus, Error> {
        Ok(self.rpc().status(hash)?)
    }
}

impl AquariusClient {
    /// Simulate a read without reusing any recorded authorization for writes.
    pub fn simulate_operation(&self, op: Operation, options: &TxOptions) -> Result<ScVal, Error> {
        let envelope = scval::to_base64(&crate::tx::envelope(&options.build(op)));
        let simulation = self.rpc().simulate_read(&envelope)?;
        Ok(prepare::result_value(&simulation)?)
    }

    fn read_router(&self, op: Operation) -> Result<ScVal, Error> {
        self.simulate_operation(
            op,
            &TxOptions {
                source: self.network.read_source(),
                sequence: 1,
                base_fee: 100_000,
                max_time: 0,
            },
        )
    }

    pub fn read_contract(
        &self,
        contract: Contract,
        name: &str,
        args: Vec<ScVal>,
    ) -> Result<ScVal, Error> {
        self.read_router(crate::tx::contract_operation(
            contract,
            name,
            args,
            Some(vec![]),
        )?)
    }

    /// Assemble a fixed contract operation after checking its simulated value.
    pub fn prepare_operation<T>(
        &self,
        op: Operation,
        options: &TxOptions,
        validate: impl FnOnce(&ScVal) -> Option<T>,
    ) -> Result<Prepared<T>, Error> {
        Ok(self
            .assembly(&self.rpc())
            .prepare(options, op, None, validate)?)
    }

    /// Raw router call. The default authorizes the root invocation only.
    pub fn prepare_contract_call(
        &self,
        name: &str,
        args: Vec<ScVal>,
        auth: Option<Vec<stellar_xdr::SorobanAuthorizationEntry>>,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        let op = crate::tx::contract_operation(self.network.router(), name, args, auth)?;
        self.prepare_operation(op, options, |value| Some(value.clone()))
    }
}
