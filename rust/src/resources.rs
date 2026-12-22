//! Network resource checks and bounded re-quoting of unsigned split swaps.
use crate::{
    AquariusClient, Error, Network, Plan,
    prepare::PreparedSwap,
    route,
    rpc::{LedgerEntries, PrepareRpc},
    scval,
};
use serde_json::json;
use std::collections::HashSet;
use stellar_xdr::{
    ConfigSettingEntry as Entry, ConfigSettingId as Setting, ContractEventType, DiagnosticEvent,
    LedgerEntryData, LedgerKey, LedgerKeyConfigSetting, MuxedAccount, Operation, OperationBody,
    ScVal, SorobanTransactionDataExt, TransactionEnvelope, TransactionExt, Uint256,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapResourceLimits {
    pub network: Network,
    pub protocol_version: u32,
    pub latest_ledger: u32,
    pub instructions: u64,
    pub disk_read_bytes: u32,
    pub write_bytes: u32,
    pub disk_read_entries: u32,
    pub write_entries: u32,
    pub transaction_size_bytes: u32,
    pub events_and_return_bytes: u32,
    pub footprint_entries: Option<u32>,
}

fn keys(version: u32) -> Result<Vec<String>, Error> {
    if !(20..=30).contains(&version) {
        return Err(Error::Invalid("unsupported resource protocol"));
    }
    let mut ids = vec![
        Setting::ContractComputeV0,
        Setting::ContractLedgerCostV0,
        Setting::ContractBandwidthV0,
    ];
    if version >= 23 {
        ids.push(Setting::ContractLedgerCostExtV0)
    }
    ids.push(Setting::ContractEventsV0);
    Ok(ids
        .into_iter()
        .map(|config_setting_id| {
            scval::to_base64(&LedgerKey::ConfigSetting(LedgerKeyConfigSetting {
                config_setting_id,
            }))
        })
        .collect())
}

impl SwapResourceLimits {
    /// Each requested key must have exactly one response of the expected type.
    pub fn from_entries(
        network: Network,
        protocol_version: u32,
        entries: &LedgerEntries,
    ) -> Result<Self, Error> {
        let missing = Error::Invalid("missing or inconsistent resource settings");
        if entries.latest_ledger == 0 {
            return Err(missing);
        }
        let mut settings = Vec::new();
        for key in keys(protocol_version)? {
            let mut matching = entries.entries.iter().filter(|e| e.key == key);
            let Some(entry) = matching.next() else {
                return Err(missing);
            };
            if matching.next().is_some() {
                return Err(missing);
            }
            let Some(LedgerEntryData::ConfigSetting(data)) = scval::from_base64(&entry.xdr) else {
                return Err(missing);
            };
            settings.push(data);
        }
        let [
            Entry::ContractComputeV0(cpu),
            Entry::ContractLedgerCostV0(ledger),
            Entry::ContractBandwidthV0(bandwidth),
            tail @ ..,
            Entry::ContractEventsV0(events),
        ] = settings.as_slice()
        else {
            return Err(missing);
        };
        if cpu.tx_max_instructions <= 0 || bandwidth.tx_max_size_bytes == 0 {
            return Err(missing);
        }
        let footprint_entries = match tail {
            [Entry::ContractLedgerCostExtV0(ext)] if protocol_version >= 23 => {
                Some(ext.tx_max_footprint_entries)
            }
            [] if protocol_version < 23 => None,
            _ => return Err(missing),
        };
        Ok(Self {
            network,
            protocol_version,
            latest_ledger: entries.latest_ledger,
            instructions: cpu.tx_max_instructions.try_into().map_err(|_| missing)?,
            disk_read_entries: ledger.tx_max_disk_read_entries,
            write_entries: ledger.tx_max_write_ledger_entries,
            disk_read_bytes: ledger.tx_max_disk_read_bytes,
            write_bytes: ledger.tx_max_write_bytes,
            transaction_size_bytes: bandwidth.tx_max_size_bytes,
            events_and_return_bytes: events.tx_max_contract_events_size_bytes,
            footprint_entries,
        })
    }

    pub fn check_prepared(&self, prepared: &PreparedSwap) -> Result<(), Error> {
        let sim = prepared
            .simulation()
            .ok_or(Error::Invalid("missing simulation"))?;
        let events = sim
            .events
            .as_ref()
            .ok_or(Error::Invalid("missing simulation events"))?
            .iter()
            .map(|s| scval::from_base64(s).ok_or(Error::Invalid("bad diagnostic event")))
            .collect::<Result<Vec<_>, _>>()?;
        let value = crate::prepare::result_value(sim)?;
        let tx = crate::tx::envelope(prepared.transaction());
        let tx = match (prepared.fee_bump, tx) {
            (Some(plan), TransactionEnvelope::Tx(inner)) => plan.envelope(inner),
            (_, tx) => tx,
        };
        assert_swap_resources(&tx, prepared.network(), &events, &value, self)
    }
}

impl AquariusClient {
    pub fn load_swap_resource_limits(&self) -> Result<SwapResourceLimits, Error> {
        let rpc = self.rpc();
        let reply = rpc.call("getNetwork", json!({}))?;
        if reply["passphrase"] != self.network().passphrase() {
            return Err(Error::Invalid("network passphrase mismatch"));
        }
        let protocol = reply["protocolVersion"]
            .as_u64()
            .or_else(|| {
                let text = reply["protocolVersion"].as_str()?;
                text.bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| text.parse().ok())
                    .flatten()
            })
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(Error::Invalid("missing protocol version"))?;
        let entries = rpc.get_ledger_entries(&keys(protocol)?)?;
        SwapResourceLimits::from_entries(self.network(), protocol, &entries)
    }
}

/// Check declared resources, allowing room for the maximum signature count.
/// This cannot predict memory usage or replace simulation and admission.
pub fn assert_swap_resources(
    envelope: &TransactionEnvelope,
    network: Network,
    events: &[DiagnosticEvent],
    retval: &ScVal,
    limits: &SwapResourceLimits,
) -> Result<(), Error> {
    if network != limits.network {
        return Err(Error::Invalid("network mismatch"));
    }
    let (v1, extra_signatures) = match envelope {
        TransactionEnvelope::Tx(v1) => (v1, 0),
        TransactionEnvelope::TxFeeBump(outer) => {
            let stellar_xdr::FeeBumpTransactionInnerTx::Tx(inner) = &outer.tx.inner_tx;
            (inner, 20 - outer.signatures.len())
        }
        _ => return Err(Error::Invalid("expected a v1 swap transaction")),
    };
    let TransactionExt::V1(data) = &v1.tx.ext else {
        return Err(Error::Invalid("missing Soroban resources"));
    };
    let resources = &data.resources;
    let writes = &resources.footprint.read_write;
    let keys = resources.footprint.read_only.iter().chain(writes.iter());
    let length = resources.footprint.read_only.len() + writes.len();
    let archived: &[u32] = match &data.ext {
        SorobanTransactionDataExt::V0 => &[],
        SorobanTransactionDataExt::V1(ext) if limits.protocol_version >= 23 => {
            ext.archived_soroban_entries.as_slice()
        }
        _ => return Err(Error::Invalid("unsupported archive extension")),
    };
    let is_contract =
        |key: &LedgerKey| matches!(key, LedgerKey::ContractData(_) | LedgerKey::ContractCode(_));
    let mut seen = HashSet::new();
    for &index in archived {
        if !seen.insert(index) || !writes.get(index as usize).is_some_and(is_contract) {
            return Err(Error::Invalid("invalid archived footprint entry"));
        }
    }
    let disk_entries = if limits.protocol_version >= 23 {
        keys.filter(|k| !is_contract(k)).count() + archived.len()
    } else {
        length
    };
    let signed_size =
        scval::to_xdr(envelope).len() + (20 - v1.signatures.len() + extra_signatures) * 72;
    let event_bytes = scval::to_xdr(retval).len()
        + events
            .iter()
            .filter(|e| {
                e.in_successful_contract_call && e.event.type_ != ContractEventType::Diagnostic
            })
            .map(|e| scval::to_xdr(&e.event).len())
            .sum::<usize>();
    let check = |resource, used, limit| {
        if used > limit {
            Err(Error::ResourceLimit {
                resource,
                used,
                limit,
            })
        } else {
            Ok(())
        }
    };
    check(
        "instructions",
        resources.instructions.into(),
        limits.instructions,
    )?;
    check(
        "disk read bytes",
        resources.disk_read_bytes.into(),
        limits.disk_read_bytes.into(),
    )?;
    check(
        "write bytes",
        resources.write_bytes.into(),
        limits.write_bytes.into(),
    )?;
    check(
        "disk read entries",
        disk_entries as u64,
        limits.disk_read_entries.into(),
    )?;
    check(
        "write entries",
        writes.len() as u64,
        limits.write_entries.into(),
    )?;
    check(
        "transaction size",
        signed_size as u64,
        limits.transaction_size_bytes.into(),
    )?;
    check(
        "events and return bytes",
        event_bytes as u64,
        limits.events_and_return_bytes.into(),
    )?;
    if let Some(max) = limits.footprint_entries {
        check("footprint entries", length as u64, max.into())?
    }
    Ok(())
}

pub fn assert_swap_authorization(
    envelope: &TransactionEnvelope,
    source: &[u8; 32],
    expected: &Operation,
) -> Result<(), Error> {
    let source = MuxedAccount::Ed25519(Uint256(*source));
    if let TransactionEnvelope::Tx(v1) = envelope
        && v1.tx.source_account == source
        && let [op] = v1.tx.operations.as_slice()
        && op.source_account.as_ref().is_none_or(|a| *a == source)
        && matches!(op.body, OperationBody::InvokeHostFunction(_))
        && op.body == expected.body
    {
        return Ok(());
    }
    Err(Error::Invalid("swap operation or authorization changed"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryOutcome {
    ResourceLimit,
    Prepared,
    QuoteFailed,
    UnchangedRoute,
    BelowMinimum,
}
#[derive(Debug)]
pub struct SwapResourceRetryEvent<'a> {
    pub budget_bps: u32,
    pub outcome: RetryOutcome,
    pub plan: &'a Plan,
    pub error: Option<&'a Error>,
}
#[derive(Clone, Debug)]
pub struct PreparedSwapWithBudget<T> {
    pub prepared: T,
    pub plan: Plan,
    pub budget_bps: u32,
}

/// Retry a 7000-bps search once, at 5000 bps, only on an unsigned resource error.
/// Both callbacks must preserve the initial guard and must never submit transactions.
pub fn prepare_swap_with_resource_retry<T>(
    original: &Plan,
    minimum: u128,
    mut prepare: impl FnMut(&Plan) -> Result<T, Error>,
    requote: impl FnOnce(u32) -> Result<Plan, Error>,
    mut observe: impl FnMut(SwapResourceRetryEvent<'_>),
) -> Result<PreparedSwapWithBudget<T>, Error> {
    if minimum == 0 {
        return Err(Error::Invalid("swap minimum must be positive"));
    }
    let check = |plan: &Plan| {
        route::check_plan(
            plan,
            &original.token_in,
            &original.token_out,
            original.amount_in,
        )
    };
    check(original)?;
    let mut emit = |outcome, budget_bps, plan: &Plan, error: Option<&Error>| {
        let event = SwapResourceRetryEvent {
            outcome,
            budget_bps,
            plan,
            error,
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(event)));
    };
    let resource_error = |e: &Error| {
        matches!(e, Error::ResourceLimit { .. })
            || matches!(e,Error::Prepare(f) if f.is_resource_limit())
    };
    use RetryOutcome::*;
    let initial = match prepare(original) {
        Ok(prepared) => {
            emit(Prepared, 7000, original, None);
            return Ok(PreparedSwapWithBudget {
                prepared,
                plan: original.clone(),
                budget_bps: 7000,
            });
        }
        Err(e) if resource_error(&e) => e,
        Err(e) => return Err(e),
    };
    emit(ResourceLimit, 7000, original, Some(&initial));
    let plan = requote(5000).inspect_err(|_| emit(QuoteFailed, 5000, original, None))?;
    check(&plan)?;
    if plan.split_stages().map_err(route::RouteError::from)?
        == original.split_stages().map_err(route::RouteError::from)?
    {
        emit(UnchangedRoute, 5000, &plan, None);
        return Err(initial);
    }
    if plan.amount_out < minimum {
        emit(BelowMinimum, 5000, &plan, None);
        return Err(Error::BelowMinimum);
    }
    let prepared = prepare(&plan).inspect_err(|e| {
        if resource_error(e) {
            emit(ResourceLimit, 5000, &plan, Some(e))
        }
    })?;
    emit(Prepared, 5000, &plan, None);
    Ok(PreparedSwapWithBudget {
        prepared,
        plan,
        budget_bps: 5000,
    })
}
