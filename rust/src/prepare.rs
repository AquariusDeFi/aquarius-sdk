//! Simulate a fixed operation and assemble an unsigned transaction with fee and CPU headroom.

use std::{
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::Contract;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use stellar_xdr::{
    ConfigSettingEntry, ConfigSettingId, ContractEventBody, DiagnosticEvent, LedgerEntryData,
    LedgerKey, LedgerKeyAccount, LedgerKeyConfigSetting, ScError, ScVal, SorobanTransactionData,
    Transaction, TransactionExt,
};

use crate::{
    network::{Network, network_id},
    order::{FillReceipt, LimitOrderRecord},
    rpc::{PrepareRpc, RpcError, Simulation},
    scval,
    tx::{self, TxOptions},
};

pub use crate::allowance::{ALLOWANCE_ERROR, failing_token as failed_allowance_token};

/// The SDK's default share of the simulated resource fee added on top of it.
pub const DEFAULT_RESOURCE_FEE_HEADROOM: f64 = 0.5;

/// The SDK's default share of the simulated instructions added on top of them.
pub const DEFAULT_INSTRUCTION_HEADROOM: f64 = 0.25;
/// How long the network's compute settings are reused.
pub const NETWORK_COMPUTE_TTL: Duration = Duration::from_secs(60 * 60);
/// Soroban charges compute per this many instructions.
const INSTRUCTIONS_INCREMENT: i128 = 10_000;

/// The headroom fractions applied after simulation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Headroom {
    pub resource_fee: f64,
    pub instructions: f64,
}

impl Default for Headroom {
    fn default() -> Self {
        Self {
            resource_fee: DEFAULT_RESOURCE_FEE_HEADROOM,
            instructions: DEFAULT_INSTRUCTION_HEADROOM,
        }
    }
}

impl Headroom {
    /// Whether both fractions are non-negative finite numbers, as the SDK requires.
    pub fn is_valid(&self) -> bool {
        [self.resource_fee, self.instructions]
            .iter()
            .all(|value| value.is_finite() && *value >= 0.0)
    }
}

/// The network's `CONTRACT_COMPUTE_V0` values the instruction headroom needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkCompute {
    pub tx_max_instructions: i64,
    pub fee_rate_per_instructions_increment: i64,
}

/// The compute settings, read once an hour as the SDK reads them.
#[derive(Debug, Default)]
pub struct ComputeCache {
    cached: Mutex<Option<(Instant, NetworkCompute)>>,
}

impl ComputeCache {
    pub fn get(&self, rpc: &dyn PrepareRpc, now: Instant) -> Result<NetworkCompute, PrepareError> {
        let mut cached = self
            .cached
            .lock()
            .expect("the compute cache is not poisoned");
        if let Some((read_at, compute)) = *cached
            && now.saturating_duration_since(read_at) < NETWORK_COMPUTE_TTL
        {
            return Ok(compute);
        }
        let compute = fetch_network_compute(rpc)?;
        *cached = Some((now, compute));
        Ok(compute)
    }
}

fn compute_key() -> LedgerKey {
    LedgerKey::ConfigSetting(LedgerKeyConfigSetting {
        config_setting_id: ConfigSettingId::ContractComputeV0,
    })
}

fn fetch_network_compute(rpc: &dyn PrepareRpc) -> Result<NetworkCompute, PrepareError> {
    let entries = rpc
        .get_ledger_entries(&[scval::to_base64(&compute_key())])
        .map_err(PrepareError::rpc)?;
    let entry = entries
        .entries
        .iter()
        .find(|e| e.key == scval::to_base64(&compute_key()))
        .ok_or_else(|| {
            PrepareError::new(Stage::Assembly, Reason::AssemblyFailed)
                .detail("the RPC returned no CONTRACT_COMPUTE_V0 config setting")
        })?;
    match scval::from_base64::<LedgerEntryData>(&entry.xdr) {
        Some(LedgerEntryData::ConfigSetting(ConfigSettingEntry::ContractComputeV0(compute)))
            if compute.tx_max_instructions > 0
                && compute.fee_rate_per_instructions_increment >= 0 =>
        {
            Ok(NetworkCompute {
                tx_max_instructions: compute.tx_max_instructions,
                fee_rate_per_instructions_increment: compute.fee_rate_per_instructions_increment,
            })
        }
        _ => Err(PrepareError::new(Stage::Assembly, Reason::AssemblyFailed)
            .detail("the compute setting does not decode")),
    }
}

/// The sequence number of `account`, as the SDK's `load_account` reads it.
pub fn account_sequence(rpc: &dyn PrepareRpc, account: &[u8; 32]) -> Result<i64, RpcError> {
    let key = LedgerKey::Account(LedgerKeyAccount {
        account_id: stellar_xdr::AccountId(stellar_xdr::PublicKey::PublicKeyTypeEd25519(
            stellar_xdr::Uint256(*account),
        )),
    });
    let encoded = scval::to_base64(&key);
    let entries = rpc.get_ledger_entries(std::slice::from_ref(&encoded))?;
    let entry = entries
        .entries
        .iter()
        .find(|e| e.key == encoded)
        .ok_or(RpcError::Malformed("missing source account"))?;
    match scval::from_base64::<LedgerEntryData>(&entry.xdr) {
        Some(LedgerEntryData::Account(entry))
            if entry.account_id.0
                == stellar_xdr::PublicKey::PublicKeyTypeEd25519(stellar_xdr::Uint256(*account)) =>
        {
            Ok(entry.seq_num.0)
        }
        _ => Err(RpcError::Malformed("invalid source account")),
    }
}

/// Where preparation stopped, as the SDK's fill diagnostics name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    Validation,
    Route,
    Simulation,
    Receipt,
    Authorization,
    Assembly,
    Rpc,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Validation => "validation",
            Stage::Route => "route",
            Stage::Simulation => "simulation",
            Stage::Receipt => "receipt",
            Stage::Authorization => "authorization",
            Stage::Assembly => "assembly",
            Stage::Rpc => "rpc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    InvalidContext,
    OrderNotOpen,
    InvalidRoute,
    SimulationFailed,
    InvalidResultCount,
    InvalidReceipt,
    AuthorizationChanged,
    AssemblyFailed,
    RpcFailed,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::InvalidContext => "invalid_context",
            Reason::OrderNotOpen => "order_not_open",
            Reason::InvalidRoute => "invalid_route",
            Reason::SimulationFailed => "simulation_failed",
            Reason::InvalidResultCount => "invalid_result_count",
            Reason::InvalidReceipt => "invalid_receipt",
            Reason::AuthorizationChanged => "authorization_changed",
            Reason::AssemblyFailed => "assembly_failed",
            Reason::RpcFailed => "rpc_failed",
        }
    }
}

/// What a failed simulation means, classified as the SDK classifies contract errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractFailure {
    /// A pool or the router moved past the minimum (errors 2005, 2006, 2020).
    Slippage(u32),
    /// An emergency kill switch is on (errors 205-207, 2139).
    Paused(u32),
    /// The maker holds no trustline for the bought asset and has not authorized one.
    NoTrustline,
    /// The call exceeds the Soroban resource limits.
    ResourceLimit,
    /// The footprint changed between simulation and execution.
    StaleFootprint,
    MissingValue,
    /// Any other contract error, such as the settlement's 4011 for a filled order.
    Contract(u32),
    Unclassified,
}

impl ContractFailure {
    pub fn code(self) -> Option<u32> {
        match self {
            ContractFailure::Slippage(code)
            | ContractFailure::Paused(code)
            | ContractFailure::Contract(code) => Some(code),
            _ => None,
        }
    }

    /// Whether the failure code indicates slippage or insufficient output.
    pub fn liquidity_moved(self) -> bool {
        matches!(
            self,
            ContractFailure::Slippage(_) | ContractFailure::Contract(4018)
        )
    }
}

/// A preparation that did not produce a transaction. Its fields are allowlisted values:
/// no RPC text, XDR or proofs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareError {
    pub stage: Stage,
    pub reason: Reason,
    pub failure: Option<ContractFailure>,
    /// The contract error the simulation's message starts with, as the SDK reports it.
    pub contract_code: Option<u32>,
    pub simulation_ledger: Option<u32>,
    /// Terminal direct funding call, pending verification of the token's executable.
    pub allowance_token: Option<Contract>,
    pub detail: &'static str,
    pub rpc_error: Option<RpcError>,
}

impl PrepareError {
    pub(crate) fn new(stage: Stage, reason: Reason) -> Self {
        Self {
            stage,
            reason,
            failure: None,
            contract_code: None,
            simulation_ledger: None,
            allowance_token: None,
            detail: "",
            rpc_error: None,
        }
    }

    fn detail(mut self, detail: &'static str) -> Self {
        self.detail = detail;
        self
    }

    fn rpc(error: RpcError) -> Self {
        Self {
            rpc_error: Some(error),
            ..Self::new(Stage::Rpc, Reason::RpcFailed)
        }
    }

    /// Whether the simulation ran out of resources, which a smaller route may avoid.
    pub fn is_resource_limit(&self) -> bool {
        self.failure == Some(ContractFailure::ResourceLimit)
    }
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "transaction preparation failed at {}: {}",
            self.stage.as_str(),
            self.reason.as_str()
        )?;
        if let Some(code) = self.failure.and_then(ContractFailure::code) {
            write!(f, " (contract error {code})")?;
        }
        Ok(())
    }
}

impl std::error::Error for PrepareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.rpc_error.as_ref().map(|error| error as _)
    }
}

/// Unsigned transaction and checked preview. The final execution can differ within the guard.
#[derive(Clone)]
pub struct Prepared<T> {
    transaction: Transaction,
    pub(crate) fee_bump: Option<crate::fee_bump::Plan>,
    network: Network,
    preview: T,
    simulation_ledger: u32,
    simulation: Option<std::sync::Arc<Simulation>>,
}

impl<T> fmt::Debug for Prepared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared")
            .field("network", &self.network)
            .field("maximum_fee", &self.maximum_fee())
            .field("simulation_ledger", &self.simulation_ledger)
            .finish_non_exhaustive()
    }
}

impl<T> Prepared<T> {
    pub(crate) fn from_transaction(
        transaction: Transaction,
        network: Network,
        preview: T,
        simulation_ledger: u32,
        fee_bump: Option<crate::fee_bump::Plan>,
    ) -> Self {
        Self {
            transaction,
            fee_bump,
            network,
            preview,
            simulation_ledger,
            simulation: None,
        }
    }

    /// The original simulation for resource checks. Classic operations have none.
    pub fn simulation(&self) -> Option<&Simulation> {
        self.simulation.as_deref()
    }

    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }
    pub fn network(&self) -> Network {
        self.network
    }
    pub fn preview(&self) -> &T {
        &self.preview
    }
    /// Total bid in stroops, including any fee-bump envelope.
    pub fn maximum_fee(&self) -> u64 {
        self.fee_bump
            .map_or(u64::from(self.transaction.fee), |plan| plan.fee)
    }
    pub fn simulation_ledger(&self) -> u32 {
        self.simulation_ledger
    }
    pub fn unsigned_xdr(&self) -> String {
        scval::to_base64(&tx::envelope(&self.transaction))
    }
    /// Hash for the transaction signer. For fee bumps, track the outer hash after signing.
    pub fn hash(&self) -> [u8; 32] {
        tx::transaction_hash(&self.transaction, &network_id(self.network.passphrase()))
    }
}

pub type PreparedFill = Prepared<FillReceipt>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapPreview {
    pub amount_in: u128,
    pub amount_out: u128,
}
pub type PreparedSwap = Prepared<SwapPreview>;

/// Return a single enforce-mode simulation result without copying RPC-provided auth.
pub(crate) fn result_value(simulation: &Simulation) -> Result<ScVal, PrepareError> {
    let error = |stage, reason| {
        let mut err = PrepareError::new(stage, reason);
        err.simulation_ledger = Some(simulation.latest_ledger);
        err
    };
    if let Some(message) = &simulation.error {
        let mut err = error(Stage::Simulation, Reason::SimulationFailed);
        err.failure = Some(classify_contract_error(
            message,
            simulation.events.as_deref().unwrap_or_default(),
        ));
        err.contract_code = leading_contract_code(message);
        return Err(err);
    }
    let Some([result]) = simulation.results.as_deref() else {
        return Err(error(Stage::Receipt, Reason::InvalidResultCount));
    };
    scval::from_base64(&result.xdr).ok_or_else(|| error(Stage::Receipt, Reason::InvalidReceipt))
}

pub(crate) struct Assembly<'a> {
    pub rpc: &'a dyn PrepareRpc,
    pub compute: &'a ComputeCache,
    pub network: Network,
    pub headroom: Headroom,
    pub fee_bump: Option<&'a crate::FeeBump>,
}

impl Assembly<'_> {
    pub(crate) fn prepare<T>(
        &self,
        options: &TxOptions,
        operation: stellar_xdr::Operation,
        record: Option<&LimitOrderRecord>,
        validate: impl FnOnce(&ScVal) -> Option<T>,
    ) -> Result<Prepared<T>, PrepareError> {
        let transaction = self.checked_transaction(options, operation)?;
        let simulation = self
            .rpc
            .simulate_transaction(&scval::to_base64(&tx::envelope(&transaction)))
            .map_err(PrepareError::rpc)?;
        self.assemble(transaction, simulation, record, validate)
    }

    pub(crate) fn checked_transaction(
        &self,
        options: &TxOptions,
        operation: stellar_xdr::Operation,
    ) -> Result<Transaction, PrepareError> {
        if !self.headroom.is_valid()
            || options.sequence <= 0
            || options.max_time == 0
            || options.base_fee == 0
        {
            return Err(PrepareError::new(Stage::Validation, Reason::InvalidContext));
        }
        let stellar_xdr::OperationBody::InvokeHostFunction(_) = &operation.body else {
            return Err(PrepareError::new(Stage::Validation, Reason::InvalidRoute));
        };
        Ok(options.build(operation))
    }

    pub(crate) fn assemble<T>(
        &self,
        mut transaction: Transaction,
        simulation: Simulation,
        record: Option<&LimitOrderRecord>,
        validate: impl FnOnce(&ScVal) -> Option<T>,
    ) -> Result<Prepared<T>, PrepareError> {
        let [
            stellar_xdr::Operation {
                body: stellar_xdr::OperationBody::InvokeHostFunction(op),
                ..
            },
        ] = transaction.operations.as_slice()
        else {
            return Err(PrepareError::new(Stage::Validation, Reason::InvalidRoute));
        };
        let auth: Vec<_> = op.auth.iter().map(scval::to_base64).collect();
        let ledger = simulation.latest_ledger;
        let error = |stage, reason| {
            let mut err = PrepareError::new(stage, reason);
            err.simulation_ledger = Some(ledger);
            err
        };
        let value = result_value(&simulation).map_err(|mut err| {
            if err.failure == Some(ContractFailure::Contract(ALLOWANCE_ERROR))
                && let Some(order) = record
            {
                err.allowance_token = crate::allowance::failing_token(
                    simulation.events.as_deref().unwrap_or_default(),
                    order.order(),
                    order.settlement(),
                    order.xlm_token(),
                );
            }
            err
        })?;
        let expected = simulation
            .results
            .as_deref()
            .and_then(|r| r.first())
            .ok_or_else(|| error(Stage::Receipt, Reason::InvalidResultCount))?;
        if !expected.auth.is_empty() && expected.auth != auth {
            return Err(error(Stage::Authorization, Reason::AuthorizationChanged));
        }
        let preview =
            validate(&value).ok_or_else(|| error(Stage::Receipt, Reason::InvalidReceipt))?;
        let failed = |detail| error(Stage::Assembly, Reason::AssemblyFailed).detail(detail);
        let min = simulation
            .min_resource_fee
            .ok_or_else(|| failed("invalid minimum resource fee"))?;
        let data: SorobanTransactionData = simulation
            .transaction_data
            .as_deref()
            .and_then(scval::from_base64)
            .ok_or_else(|| failed("invalid transaction data"))?;
        // Only resources may come from the RPC. The operation and auth stay untouched.
        let compute = if self.headroom.instructions != 0.0 {
            Some(self.compute.get(self.rpc, Instant::now())?)
        } else {
            None
        };
        let fee_bump = apply_fees(
            &mut transaction,
            data,
            min,
            self.headroom,
            compute.as_ref(),
            self.fee_bump,
        )
        .map_err(failed)?;
        Ok(Prepared {
            transaction,
            fee_bump,
            network: self.network,
            preview,
            simulation_ledger: ledger,
            simulation: Some(simulation.into()),
        })
    }
}

/// Keep the resource bid in 64 bits until the envelope type and budget are known.
/// All SDK-built Soroban transactions have one operation.
pub(crate) fn apply_fees(
    tx: &mut Transaction,
    mut data: SorobanTransactionData,
    minimum: u64,
    headroom: Headroom,
    compute: Option<&NetworkCompute>,
    config: Option<&crate::FeeBump>,
) -> Result<Option<crate::fee_bump::Plan>, &'static str> {
    let base_fee = tx.fee;
    let (cap, inclusion) = match config {
        Some(config) => (config.max_fee, 2 * u64::from(base_fee)),
        None => (u64::from(u32::MAX), u64::from(base_fee)),
    };
    let resource_limit = cap
        .checked_sub(inclusion)
        .ok_or("inclusion fee exceeds fee budget")?;
    let resource =
        minimum.max(u64::try_from(data.resource_fee).map_err(|_| "negative resource fee")?);
    if resource > resource_limit {
        return Err("required resource fee exceeds fee budget");
    }
    data.resource_fee = resource as i64;
    if let Some(compute) = compute {
        with_instruction_headroom(&mut data, headroom.instructions, compute, resource_limit);
    }
    let room = resource_limit - data.resource_fee as u64;
    let extra = (data.resource_fee as f64 * headroom.resource_fee)
        .ceil()
        .min(room as f64);
    data.resource_fee += extra as i64;
    tx.fee = if config.is_some() {
        0
    } else {
        base_fee + data.resource_fee as u32
    };
    tx.ext = TransactionExt::V1(data);
    config
        .map(|c| c.plan(tx, base_fee))
        .transpose()
        .map_err(|_| "invalid fee bump bid")
}

/// Raise the instruction declaration and its accompanying charge only if both fit.
fn with_instruction_headroom(
    data: &mut SorobanTransactionData,
    headroom: f64,
    compute: &NetworkCompute,
    limit: u64,
) {
    let simulated = i128::from(data.resources.instructions);
    let wanted = simulated.saturating_add((simulated as f64 * headroom).ceil() as i128);
    let declared = wanted.min(i128::from(compute.tx_max_instructions));
    if declared <= simulated {
        return;
    }
    let compute_fee = |instructions: i128| {
        let scaled = instructions * i128::from(compute.fee_rate_per_instructions_increment);
        -(-scaled).div_euclid(INSTRUCTIONS_INCREMENT)
    };
    let extra = compute_fee(declared) - compute_fee(simulated);
    let total = i128::from(data.resource_fee) + extra;
    if total <= i128::from(limit)
        && let Ok(declared) = u32::try_from(declared)
    {
        data.resources.instructions = declared;
        data.resource_fee = total as i64;
    }
}

const TRUSTLINE_MARKER: &str = "trustline entry is missing";

/// `Error(Contract, #N)` at the start of a simulation error, as the SDK's diagnostics read it.
fn leading_contract_code(message: &str) -> Option<u32> {
    let rest = message.strip_prefix("HostError: ").unwrap_or(message);
    let digits = rest.strip_prefix("Error(Contract, #")?;
    let end = digits.find(')')?;
    let code = &digits[..end];
    if code.is_empty() || code.len() > 10 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    u32::try_from(code.parse::<u64>().ok()?).ok()
}

/// The first `Error(Contract, #N)` anywhere in `text`.
fn contract_code_in(text: &str) -> Option<u32> {
    let mut rest = text;
    while let Some(start) = rest.find("Error(Contract, #") {
        let digits = &rest[start + "Error(Contract, #".len()..];
        let length = digits.bytes().take_while(u8::is_ascii_digit).count();
        if length > 0 && digits[length..].starts_with(')') {
            // An oversized number cannot be a contract error code; the SDK's integer parse
            // would accept it, and no u32 code matches it.
            return digits[..length]
                .parse::<u64>()
                .ok()
                .and_then(|code| u32::try_from(code).ok());
        }
        rest = &rest[start + 1..];
    }
    None
}

fn classify_contract_code(code: u32) -> ContractFailure {
    match code {
        2005 | 2006 | 2020 => ContractFailure::Slippage(code),
        205 | 206 | 207 | 2139 => ContractFailure::Paused(code),
        _ => ContractFailure::Contract(code),
    }
}

fn is_error_topic(topic: &ScVal) -> bool {
    matches!(topic, ScVal::Symbol(symbol) if symbol.0.as_slice() == b"error")
}

/// A `trust` call the host refused for want of authorization.
fn is_unauthorized_trust(event: &DiagnosticEvent) -> bool {
    let ContractEventBody::V0(body) = &event.event.body;
    if !body
        .topics
        .iter()
        .any(|topic| matches!(topic, ScVal::Error(ScError::Auth(_))))
    {
        return false;
    }
    let ScVal::Vec(Some(data)) = &body.data else {
        return false;
    };
    data.len() >= 2
        && matches!(&data[0], ScVal::String(text) if text.0.as_slice() == b"contract call failed")
        && matches!(&data[1], ScVal::Symbol(symbol) if symbol.0.as_slice() == b"trust")
}

/// The SDK's `error_from_diagnostics`: only the trailing cascade of error events, the
/// failure that took the call down, decides.
pub fn classify_diagnostics(events: &[String]) -> Option<ContractFailure> {
    let decoded: Vec<(Vec<u8>, DiagnosticEvent, bool)> = events
        .iter()
        .filter_map(|raw| {
            let bytes = STANDARD.decode(raw).ok()?;
            let event: DiagnosticEvent = scval::from_xdr(&bytes)?;
            let ContractEventBody::V0(body) = &event.event.body;
            let is_error = body.topics.iter().any(is_error_topic);
            Some((bytes, event, is_error))
        })
        .collect();
    let mut cascade = Vec::new();
    let mut seen_error = false;
    for (bytes, event, is_error) in decoded.iter().rev() {
        if *is_error {
            seen_error = true;
            cascade.push((bytes, event));
        } else if seen_error {
            break;
        }
    }
    if cascade.is_empty() {
        return None;
    }
    let mut code = None;
    let mut storage = false;
    for (bytes, event) in cascade {
        let marker = TRUSTLINE_MARKER.as_bytes();
        if bytes.windows(marker.len()).any(|window| window == marker)
            || is_unauthorized_trust(event)
        {
            return Some(ContractFailure::NoTrustline);
        }
        let ContractEventBody::V0(body) = &event.event.body;
        for topic in body.topics.iter() {
            match topic {
                ScVal::Error(ScError::Contract(contract)) if code.is_none() => {
                    code = Some(*contract);
                }
                ScVal::Error(ScError::Storage(_)) => storage = true,
                _ => {}
            }
        }
    }
    match (code, storage) {
        (Some(code), _) => Some(classify_contract_code(code)),
        (None, true) => Some(ContractFailure::StaleFootprint),
        (None, false) => None,
    }
}

/// The SDK's `classify_contract_error` of a simulation error message and its events.
pub fn classify_contract_error(message: &str, events: &[String]) -> ContractFailure {
    if message
        .lines()
        .next()
        .is_some_and(|s| s.contains("Error(Storage, MissingValue)"))
    {
        return ContractFailure::MissingValue;
    }
    if let Some(failure) = classify_diagnostics(events) {
        return failure;
    }
    let failure = message.split('\n').next().unwrap_or_default();
    let mut error_lines = Vec::new();
    if message.contains("Event log (newest first):") {
        for line in message.lines() {
            let trimmed = line.trim_start();
            let numbered = trimmed.find(':').is_some_and(|colon| {
                colon > 0 && trimmed[..colon].bytes().all(|b| b.is_ascii_digit())
            });
            if !numbered {
                continue;
            }
            if is_error_event_line(line) {
                error_lines.push(line);
            } else if !error_lines.is_empty() {
                break;
            }
        }
    }
    if failure.contains(TRUSTLINE_MARKER)
        || error_lines
            .iter()
            .any(|line| line.contains(TRUSTLINE_MARKER))
    {
        return ContractFailure::NoTrustline;
    }
    if let Some(code) = contract_code_in(failure) {
        return classify_contract_code(code);
    }
    if failure.contains("Error(Budget, ExceededLimit)") {
        return ContractFailure::ResourceLimit;
    }
    ContractFailure::Unclassified
}

/// `topics:\s*\[\s*error\b`: an event log line whose topics start with `error`.
fn is_error_event_line(line: &str) -> bool {
    let mut rest = line;
    while let Some(start) = rest.find("topics:") {
        let after = rest[start + "topics:".len()..].trim_start();
        if let Some(inner) = after.strip_prefix('[') {
            let inner = inner.trim_start();
            if let Some(tail) = inner.strip_prefix("error")
                && !tail.starts_with(|c: char| c.is_alphanumeric() || c == '_')
            {
                return true;
            }
        }
        rest = &rest[start + 1..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulation_messages_classify_as_the_sdk_does() {
        assert_eq!(
            classify_contract_error("HostError: Error(Budget, ExceededLimit)", &[]),
            ContractFailure::ResourceLimit
        );
        assert_eq!(
            classify_contract_error("HostError: Error(Contract, #2006)\nmore", &[]),
            ContractFailure::Slippage(2006)
        );
        assert_eq!(
            classify_contract_error("HostError: Error(Contract, #4011)", &[]),
            ContractFailure::Contract(4011)
        );
        assert_eq!(
            classify_contract_error("RPC resource configuration unavailable", &[]),
            ContractFailure::Unclassified
        );
        // Only the first line decides; a later debug code is not the failure.
        assert_eq!(
            classify_contract_error(
                "HostError: Error(Auth, InvalidAction)\nDebug: Error(Contract, #205)",
                &[]
            ),
            ContractFailure::Unclassified
        );
        assert_eq!(
            leading_contract_code("HostError: Error(Contract, #205) extra context"),
            Some(205)
        );
        assert_eq!(leading_contract_code("Error(Auth, InvalidAction)"), None);
    }

    #[test]
    fn event_log_lines_with_error_topics_are_found() {
        assert!(is_error_event_line(
            "  0: [Diagnostic Event] topics:[error, Error(Contract, #1)]"
        ));
        assert!(!is_error_event_line(
            "  0: [Diagnostic Event] topics:[errors]"
        ));
        assert!(!is_error_event_line(
            "  0: [Diagnostic Event] topics:[fn_call]"
        ));
    }
}
