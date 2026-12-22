//! External signing, account readiness and transaction confirmation.
use crate::{AquariusClient, Error, Network, address::parse_address, network::address_strkey, tx};
use serde_json::{Value, json};
use stellar_xdr::ScVal;

pub trait Signer {
    fn account(&self) -> [u8; 32];
    fn sign_transaction(&self, unsigned_xdr: &str, network: Network) -> Result<String, Error>;
}
#[derive(Clone, Debug)]
pub struct Confirmed {
    pub hash: [u8; 32],
    pub ledger: u32,
    pub return_value: Option<ScVal>,
}

impl AquariusClient {
    pub fn latest_ledger(&self) -> Result<u32, Error> {
        let reply = self.rpc().call("getLatestLedger", json!({}))?;
        reply["sequence"]
            .as_u64()
            .and_then(|n| n.try_into().ok())
            .filter(|n| *n > 0)
            .ok_or(Error::Invalid("invalid latest ledger"))
    }
    pub fn account_info(&self, account: &str) -> Result<Value, Error> {
        if !matches!(parse_address(account)?, stellar_xdr::ScAddress::Account(_)) {
            return Err(Error::Invalid("expected a Stellar account"));
        }
        let url = format!(
            "{}/accounts/{account}",
            self.endpoints.horizon.trim_end_matches('/')
        );
        let result = self.transport.request(&url, None)?;
        if result.get("account_id").is_some_and(|id| id != account) {
            return Err(Error::Invalid("Horizon account mismatch"));
        }
        Ok(result)
    }
    pub fn has_trustline(&self, account: &str, code: &str, issuer: &str) -> Result<bool, Error> {
        self.network.classic(code, issuer)?;
        if account == issuer {
            return Ok(true);
        }
        let info = self.account_info(account)?;
        Ok(info["balances"]
            .as_array()
            .ok_or(Error::Invalid("missing account balances"))?
            .iter()
            .any(|b| b["asset_code"] == code && b["asset_issuer"] == issuer))
    }
}

use crate::{
    Asset, TxOptions,
    address::hex,
    prepare::{self, ContractFailure, Prepared},
    rpc::{RestorePreamble, RpcError, SendStatus, Simulation},
    scval,
    transport::TransportError,
};
use std::{
    sync::atomic::Ordering,
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use stellar_xdr::{
    ChangeTrustAsset, ChangeTrustOp, MuxedAccount, Operation, OperationBody, RestoreFootprintOp,
    SorobanTransactionData, TransactionMeta, Uint256,
};

/// Decode the final contract return value from Stellar transaction metadata.
pub fn transaction_return_value(meta: &str) -> Result<Option<ScVal>, Error> {
    match scval::from_base64(meta).ok_or(Error::Invalid("invalid transaction metadata"))? {
        TransactionMeta::V3(v) => Ok(v.soroban_meta.map(|m| m.return_value)),
        TransactionMeta::V4(v) => Ok(v.soroban_meta.and_then(|m| m.return_value)),
        _ => Ok(None),
    }
}

fn deadline(timeout: Duration) -> Result<Instant, Error> {
    Instant::now()
        .checked_add(timeout)
        .filter(|_| !timeout.is_zero())
        .ok_or(Error::Invalid("expected a positive, bounded timeout"))
}

fn pause(deadline: Instant, delay: Duration) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    sleep(delay.min(remaining));
    Instant::now() < deadline
}

fn temporary(err: &RpcError) -> bool {
    matches!(
        err,
        RpcError::Transport(
            TransportError::Connection
                | TransportError::Http {
                    status: 408 | 429 | 500..=599,
                    ..
                }
        )
    )
}

impl Error {
    pub fn contract_failure(&self) -> Option<ContractFailure> {
        match self {
            Self::Prepare(e) => e.failure,
            Self::Failed { failure, .. } => Some(*failure),
            _ => None,
        }
    }

    /// The hash of an admitted, uncertain or rejected transaction, if available.
    pub fn transaction_hash(&self) -> Option<&str> {
        match self {
            Self::UnknownSubmission(h)
            | Self::InvalidConfirmation(h)
            | Self::SubmissionRejected(h)
            | Self::Failed { hash: h, .. } => Some(h),
            _ => None,
        }
    }

    pub fn restore_preamble(&self) -> Option<&RestorePreamble> {
        match self {
            Self::Rpc(RpcError::RestoreRequired(data)) => Some(data),
            Self::Prepare(error) => match error.rpc_error.as_ref() {
                Some(RpcError::RestoreRequired(data)) => Some(data),
                _ => None,
            },
            _ => None,
        }
    }
}

impl AquariusClient {
    pub fn wait_for_next_ledger(
        &self,
        ledger: Option<u32>,
        timeout: Duration,
    ) -> Result<u32, Error> {
        let until = deadline(timeout)?;
        let mut baseline =
            ledger.or_else(|| Some(self.last_ledger.load(Ordering::Relaxed)).filter(|n| *n != 0));
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let response = self
                .rpc()
                .call_with_timeout("getHealth", json!({}), Some(remaining));
            if Instant::now() >= until {
                break;
            }
            match response {
                Ok(reply) => {
                    let current = reply["latestLedger"]
                        .as_u64()
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|n| *n > 0)
                        .ok_or(RpcError::Malformed("latestLedger"))?;
                    if current > *baseline.get_or_insert(current) {
                        return Ok(current);
                    }
                }
                Err(error) if temporary(&error) => (),
                Err(error) => return Err(error.into()),
            }
            if !pause(until, Duration::from_secs(1)) {
                break;
            }
        }
        Err(Error::Timeout("the next ledger"))
    }

    /// Fund a testnet G account and wait for both Horizon and RPC to observe it.
    pub fn fund_with_friendbot(&self, account: &str, timeout: Duration) -> Result<(), Error> {
        if self.network != Network::Testnet {
            return Err(Error::Invalid("Friendbot requires testnet"));
        }
        let until = deadline(timeout)?;
        let source = stellar_strkey::ed25519::PublicKey::from_string(account)
            .map_err(|_| Error::Invalid("invalid account"))?
            .0;
        self.transport.request(
            &format!("https://friendbot.stellar.org/?addr={account}"),
            None,
        )?;
        loop {
            match self.account_info(account) {
                Ok(_) => match prepare::account_sequence(&self.rpc(), &source) {
                    Ok(_) => return Ok(()),
                    Err(RpcError::Malformed("missing source account")) => (),
                    Err(error) => return Err(error.into()),
                },
                Err(Error::Transport(TransportError::Http { status: 404, .. })) => (),
                Err(error) => return Err(error),
            }
            if !pause(until, Duration::from_secs(1)) {
                return Err(Error::Timeout("funded account visibility"));
            }
        }
    }

    /// No transaction is needed for native XLM, an issuer or an existing line.
    pub fn prepare_trustline(
        &self,
        asset: &Asset,
        options: &TxOptions,
    ) -> Result<Option<Prepared<()>>, Error> {
        let Asset::Classic { code, issuer } = asset else {
            return if *asset == Asset::Native {
                Ok(None)
            } else {
                Err(Error::Invalid(
                    "provide a classic asset for trustline operations",
                ))
            };
        };
        let source = address_strkey(&tx::account(&options.source));
        if self.has_trustline(&source, code, issuer)? {
            return Ok(None);
        }
        if options.sequence <= 0 || options.base_fee == 0 || options.max_time == 0 {
            return Err(Error::Invalid("invalid transaction bounds"));
        }
        let line = match asset.to_classic()? {
            stellar_xdr::Asset::CreditAlphanum4(a) => ChangeTrustAsset::CreditAlphanum4(a),
            stellar_xdr::Asset::CreditAlphanum12(a) => ChangeTrustAsset::CreditAlphanum12(a),
            _ => return Err(Error::Invalid("expected a credit asset")),
        };
        let body = OperationBody::ChangeTrust(ChangeTrustOp {
            line,
            limit: i64::MAX,
        });
        let transaction = options.build(Operation {
            source_account: None,
            body,
        });
        let fee_bump = self
            .fee_bump
            .as_ref()
            .map(|config| config.plan(&transaction, options.base_fee))
            .transpose()?;
        Ok(Some(Prepared::from_transaction(
            transaction,
            self.network,
            (),
            0,
            fee_bump,
        )))
    }

    pub fn ensure_trustline(
        &self,
        asset: &Asset,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Option<Confirmed>, Error> {
        if *asset == Asset::Native {
            return Ok(None);
        }
        asset.to_classic()?;
        let options = self.options_for_signer(signer, timeout)?;
        self.prepare_trustline(asset, &options)?
            .map(|prepared| self.execute(&prepared, signer, timeout))
            .transpose()
    }

    /// Load a fresh sequence and set finite time bounds for wallet signing.
    pub fn options_for_signer(
        &self,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<TxOptions, Error> {
        deadline(timeout)?;
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Invalid("invalid system time"))?
            .as_secs()
            .checked_add(timeout.as_secs().max(1))
            .ok_or(Error::Invalid("transaction expiry overflow"))?;
        self.transaction_options(&address_strkey(&tx::account(&signer.account())), expires)
    }

    /// Apply a simulation to a fixed operation. RPC authorization never replaces client authorization.
    pub fn assemble_transaction(
        &self,
        operation: Operation,
        options: &TxOptions,
        simulation: Simulation,
    ) -> Result<Prepared<ScVal>, Error> {
        let rpc = self.rpc();
        let assembly = self.assembly(&rpc);
        let transaction = assembly.checked_transaction(options, operation)?;
        Ok(assembly.assemble(transaction, simulation, None, |v| Some(v.clone()))?)
    }

    pub fn prepare_restore(
        &self,
        preamble: &RestorePreamble,
        options: &TxOptions,
    ) -> Result<Prepared<()>, Error> {
        if options.sequence <= 0
            || options.max_time == 0
            || options.base_fee == 0
            || !self.headroom.is_valid()
        {
            return Err(Error::Invalid("invalid restore bounds"));
        }
        let data: SorobanTransactionData = scval::from_base64(&preamble.transaction_data)
            .ok_or(Error::Invalid("invalid restore data"))?;
        let mut transaction = options.build(Operation {
            source_account: None,
            body: OperationBody::RestoreFootprint(RestoreFootprintOp::default()),
        });
        let fee_bump = prepare::apply_fees(
            &mut transaction,
            data,
            preamble.min_resource_fee,
            self.headroom,
            None,
            self.fee_bump.as_ref(),
        )
        .map_err(Error::Invalid)?;
        Ok(Prepared::from_transaction(
            transaction,
            self.network,
            (),
            preamble.latest_ledger,
            fee_bump,
        ))
    }

    /// Explicitly allow a separate signed restore before repeating preparation once.
    pub fn prepare_with_restore<T>(
        &self,
        signer: &dyn Signer,
        timeout: Duration,
        mut prepare: impl FnMut(&TxOptions) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let options = self.options_for_signer(signer, timeout)?;
        match prepare(&options) {
            Err(e) if e.restore_preamble().is_some() => {
                let restore =
                    self.prepare_restore(e.restore_preamble().expect("checked above"), &options)?;
                self.execute(&restore, signer, timeout)?;
                prepare(&self.options_for_signer(signer, timeout)?)
            }
            result => result,
        }
    }

    /// Wait for confirmation without submitting. Uncertain outcomes retain the hash.
    pub fn confirm(&self, hash: &[u8; 32], timeout: Duration) -> Result<Confirmed, Error> {
        self.poll(hash, deadline(timeout)?, None)
    }

    pub(super) fn poll(
        &self,
        hash: &[u8; 32],
        until: Instant,
        signed: Option<&str>,
    ) -> Result<Confirmed, Error> {
        let id = hex(hash);
        let mut missing = 0;
        let mut rebroadcasts = 0;
        let mut delay = Duration::from_millis(500);
        loop {
            match self.rpc().lookup(hash) {
                Ok(reply) => match reply["status"].as_str() {
                    Some("NOT_FOUND") => {
                        missing += 1;
                        if let Some(signed) = signed
                            && missing == 30
                        {
                            // Admission was observed. Never change sequence or request a new
                            // signature on this path, even if a later send returns txBAD_SEQ.
                            if rebroadcasts >= 5
                                || !pause(until, Duration::from_millis(500 << rebroadcasts))
                            {
                                return Err(Error::UnknownSubmission(id));
                            }
                            let response = self
                                .rpc()
                                .send(signed, *hash)
                                .map_err(|_| Error::UnknownSubmission(id.clone()))?;
                            if response.status == SendStatus::Rejected {
                                return Err(Error::UnknownSubmission(id));
                            }
                            missing = 0;
                            rebroadcasts += 1;
                            delay = Duration::from_millis(500);
                        }
                    }
                    Some(status @ ("SUCCESS" | "FAILED")) => {
                        // The RPC can echo the requested hash. Check the returned
                        // envelope against the bid we submitted, when available.
                        if signed.is_some()
                            && self.fee_bump.is_some()
                            && let Some(wire) = reply["envelopeXdr"].as_str()
                        {
                            let Some(stellar_xdr::TransactionEnvelope::TxFeeBump(outer)) =
                                scval::from_base64(wire)
                            else {
                                return Err(Error::InvalidConfirmation(id));
                            };
                            let net = crate::network::network_id(self.network.passphrase());
                            if crate::fee_bump_hash(&outer.tx, &net) != *hash {
                                return Err(Error::InvalidConfirmation(id));
                            }
                        }
                        let ledger = reply["ledger"]
                            .as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|n| *n > 0)
                            .ok_or_else(|| Error::InvalidConfirmation(id.clone()))?;
                        self.last_ledger.fetch_max(ledger, Ordering::Relaxed);
                        if status == "FAILED" {
                            let events = reply["diagnosticEventsXdr"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect::<Vec<_>>();
                            let failure = prepare::classify_diagnostics(&events)
                                .unwrap_or(ContractFailure::Unclassified);
                            return Err(Error::Failed { hash: id, failure });
                        }
                        let return_value = match &reply["resultMetaXdr"] {
                            Value::Null => None,
                            Value::String(xdr) => transaction_return_value(xdr)
                                .map_err(|_| Error::InvalidConfirmation(id.clone()))?,
                            _ => return Err(Error::InvalidConfirmation(id)),
                        };
                        return Ok(Confirmed {
                            hash: *hash,
                            ledger,
                            return_value,
                        });
                    }
                    _ => return Err(Error::UnknownSubmission(id)),
                },
                Err(error) if temporary(&error) => (),
                Err(_) => return Err(Error::UnknownSubmission(id)),
            }
            if !pause(until, delay) {
                return Err(Error::UnknownSubmission(id));
            }
            delay = (delay + Duration::from_millis(500)).min(Duration::from_secs(2));
        }
    }

    /// Sign a prepared transaction and wait for finality. Congestion reuses the
    /// signed bytes. Only an explicit bad-sequence rejection permits re-signing.
    pub fn execute<T>(
        &self,
        prepared: &Prepared<T>,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<Confirmed, Error> {
        let until = deadline(timeout)?;
        let source = signer.account();
        if self.network != prepared.network()
            || prepared.transaction().source_account != MuxedAccount::Ed25519(Uint256(source))
        {
            return Err(Error::Invalid(
                "signer or network does not match prepared transaction",
            ));
        }
        let mut sequence = prepared.transaction().seq_num.0;
        let mut seq_retries = 0;
        loop {
            let signed = self.sign_for_submission(prepared, sequence, signer, |_| Ok(()))?;
            let hash = signed.hash;
            let signed = signed.xdr;
            let mut retries = 0;
            loop {
                if Instant::now() >= until {
                    return Err(Error::Timeout("wallet or admission"));
                }
                let admission = self
                    .rpc()
                    .send(&signed, hash)
                    .map_err(|_| Error::UnknownSubmission(hex(&hash)))?;
                match admission.status {
                    SendStatus::Pending | SendStatus::Duplicate => {
                        return self.poll(&hash, until, Some(&signed));
                    }
                    SendStatus::TryAgainLater if retries < 5 => {
                        if !pause(until, Duration::from_millis(500 << retries)) {
                            return Err(Error::SubmissionRejected(hex(&hash)));
                        }
                        retries += 1;
                    }
                    SendStatus::Rejected if admission.bad_sequence && seq_retries < 3 => {
                        if !pause(until, Duration::from_millis(500 << seq_retries)) {
                            return Err(Error::SubmissionRejected(hex(&hash)));
                        }
                        sequence = prepare::account_sequence(&self.rpc(), &source)?
                            .checked_add(1)
                            .filter(|n| *n > 0)
                            .ok_or(Error::Invalid("invalid sequence"))?;
                        seq_retries += 1;
                        break;
                    }
                    _ => return Err(Error::SubmissionRejected(hex(&hash))),
                }
            }
        }
    }
}
