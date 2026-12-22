//! Wallet order review, detached authorization and guarded placement.

use super::{
    AquariusClient, Asset, Contract, Error, I128_MAX, LIMIT_ORDER_MAX_TTL_LEDGERS, LimitOrderDraft,
    LimitOrderPage, LimitOrderRecord, OrderIntent, PlacementMode, PreparedOrderTransaction,
    RecordContext, TxOptions, address_strkey, assert_limit_order_signatures, hex,
    normalize_signed_auth_entry, order, placement, tx,
};
use crate::{Network, Signer, fee_bump::Signed, rpc::SendStatus};
use serde_json::{Value, json};
use std::{
    fmt,
    time::{Duration, Instant},
};

pub const LIMIT_ORDER_MAX_DURATION_SECONDS: u32 = (LIMIT_ORDER_MAX_TTL_LEDGERS + 1) * 5;

/// Wallet capability used when selecting a placement mode. A transaction-only
/// signer can implement this trait using the default methods.
pub trait LimitOrderSigner: Signer {
    fn supports_detached(&self) -> bool {
        false
    }
    /// Return a base64 signature or a complete signed authorization entry.
    fn sign_auth_entry(&self, _unsigned_xdr: &str, _network: Network) -> Result<String, Error> {
        Err(Error::Invalid(
            "wallet does not support detached authorizations",
        ))
    }
}

#[derive(Clone, Debug)]
pub struct PrepareLimitOrderParams {
    pub sell: Asset,
    pub sell_amount: u128,
    pub buy: Asset,
    pub min_buy_amount: u128,
    pub expires_in_seconds: u32,
}

#[derive(Clone, Debug)]
pub struct LimitOrderSummary {
    pub intent: OrderIntent,
    pub placement_mode: PlacementMode,
    pub expires_in_seconds: u32,
    /// When missing, a trustline is created at detached execution or on-chain placement.
    pub trustline_required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalletReceipt {
    Pending { hash: [u8; 32] },
    Confirmed { hash: [u8; 32], ledger: u32 },
    Failed,
}

impl WalletReceipt {
    /// Decode an external submitter response. Confirmation timestamps may be
    /// integer Unix seconds or decimal strings as returned by Stellar RPC.
    pub fn from_json(value: &Value) -> Result<Self, Error> {
        let invalid = || Error::Invalid("invalid wallet placement receipt");
        if value["status"] == "failed" {
            return Ok(Self::Failed);
        }
        let hash = value["transactionHash"]
            .as_str()
            .and_then(crate::address::parse_hash)
            .ok_or_else(invalid)?;
        match value["status"].as_str() {
            Some("pending") => Ok(Self::Pending { hash }),
            Some("confirmed") => {
                let ledger = value["ledger"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid)?;
                let timestamp = match &value["createdAt"] {
                    Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => {
                        s.parse::<u64>().ok()
                    }
                    other => other.as_u64(),
                };
                if timestamp.is_none_or(|n| n > 8_640_000_000_000) {
                    return Err(invalid());
                }
                Ok(Self::Confirmed { hash, ledger })
            }
            _ => Err(invalid()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementResult {
    Pending { hash: [u8; 32] },
    Placed(Box<LimitOrderRecord>),
}

#[derive(Clone, Copy, Debug)]
pub struct LimitOrderManager<'a> {
    client: &'a AquariusClient,
    batcher: Contract,
    guard: Option<Contract>,
}

impl AquariusClient {
    /// Use the configured settlement. Guarded approval batches require a trusted guard.
    pub fn limit_orders(&self) -> Result<LimitOrderManager<'_>, Error> {
        self.settlement()?;
        Ok(LimitOrderManager {
            client: self,
            batcher: self.network.batch(),
            guard: None,
        })
    }
}

fn can_authorize(account: &Value, maker: &str) -> Result<bool, Error> {
    let invalid = || Error::Invalid("invalid signing requirements on maker account");
    let signers = account["signers"].as_array().ok_or_else(invalid)?;
    let thresholds = &account["thresholds"];
    let mut required = 1;
    for name in ["low_threshold", "med_threshold", "high_threshold"] {
        required = required.max(thresholds[name].as_u64().ok_or_else(invalid)?);
    }
    let mut eligible = false;
    for signer in signers {
        let weight = signer["weight"]
            .as_u64()
            .filter(|w| *w <= 255)
            .ok_or_else(invalid)?;
        if weight == 0 {
            continue;
        }
        if eligible
            || weight < required
            || signer["key"] != maker
            || signer["type"] != "ed25519_public_key"
        {
            return Ok(false);
        }
        eligible = true;
    }
    Ok(eligible)
}

fn needs_trustline(
    client: &AquariusClient,
    account: &Value,
    maker: &str,
    buy: &Asset,
) -> Result<bool, Error> {
    let Asset::Classic { code, issuer } = buy else {
        return Ok(false);
    };
    if issuer == maker {
        return Ok(false);
    }
    let balances = account["balances"]
        .as_array()
        .ok_or(Error::Invalid("missing maker account balances"))?;
    if let Some(balance) = balances
        .iter()
        .find(|b| b["asset_code"] == *code && b["asset_issuer"] == *issuer)
    {
        if balance["is_authorized"] == false {
            return Err(Error::Invalid(
                "receive trustline requires issuer authorization",
            ));
        }
        return Ok(false);
    }
    if client.account_info(issuer)?["flags"]["auth_required"] == true {
        return Err(Error::Invalid(
            "receive asset requires issuer authorization",
        ));
    }
    Ok(true)
}

impl<'a> LimitOrderManager<'a> {
    pub fn with_guard(mut self, guard: Contract) -> Self {
        self.guard = Some(guard);
        self
    }
    pub fn with_batcher(mut self, batcher: Contract) -> Self {
        self.batcher = batcher;
        self
    }
    pub fn get(&self, order_id: &str) -> Result<LimitOrderRecord, Error> {
        self.client.get_limit_order(order_id)
    }
    pub fn open(&self, maker: Option<&str>) -> Result<Vec<LimitOrderRecord>, Error> {
        self.client.open_limit_orders(maker)
    }
    pub fn history(
        &self,
        maker: &str,
        cursor: Option<&str>,
        limit: u8,
    ) -> Result<LimitOrderPage, Error> {
        self.client.limit_order_history(maker, cursor, limit)
    }

    pub fn list(
        &self,
        maker: Option<&str>,
        status: Option<order::OrderStatus>,
        cursor: Option<&str>,
        limit: u8,
    ) -> Result<LimitOrderPage, Error> {
        self.client.list_limit_orders(maker, status, cursor, limit)
    }

    /// Resolve the maker and available signing methods without requesting a signature.
    pub fn prepare_for_wallet(
        &self,
        wallet: &dyn LimitOrderSigner,
        params: PrepareLimitOrderParams,
    ) -> Result<PreparedLimitOrder<'a>, Error> {
        let maker = wallet.account();
        let reviewed = self.prepare(maker, wallet.supports_detached(), params)?;
        if wallet.account() != maker {
            return Err(Error::Invalid("wallet account changed"));
        }
        Ok(reviewed)
    }

    /// Resolve terms before opening a signing prompt. Set `supports_detached`
    /// only when the wallet can sign an ADDRESS_V2 authorization entry.
    pub fn prepare(
        &self,
        maker: [u8; 32],
        supports_detached: bool,
        params: PrepareLimitOrderParams,
    ) -> Result<PreparedLimitOrder<'a>, Error> {
        let client = self.client;
        let seconds = params.expires_in_seconds;
        if !(1..=LIMIT_ORDER_MAX_DURATION_SECONDS).contains(&seconds)
            || !(1..=I128_MAX).contains(&params.sell_amount)
            || !(1..=I128_MAX).contains(&params.min_buy_amount)
            || params.sell.contract_id(client.network)? == params.buy.contract_id(client.network)?
        {
            return Err(Error::Invalid("invalid order amounts, pair or duration"));
        }
        let settings = client.settlement_config()?;
        let ttl = settings.max_order_ttl.min(LIMIT_ORDER_MAX_TTL_LEDGERS);
        if seconds > (ttl + 1) * 5 {
            return Err(Error::Invalid("order duration exceeds settlement lifetime"));
        }
        let duration = seconds.div_ceil(5).min(ttl);
        let latest = client.latest_ledger()?;
        let expiration = latest
            .checked_add(duration)
            .ok_or(Error::Invalid("order expiry exceeds ledger range"))?;
        let address = address_strkey(&tx::account(&maker));
        let account = client.account_info(&address)?;
        let mode = if supports_detached && can_authorize(&account, &address)? {
            PlacementMode::Detached
        } else {
            PlacementMode::ContractOnChain
        };
        let trustline_required = needs_trustline(client, &account, &address, &params.buy)?;
        let intent = OrderIntent {
            maker,
            sell: params.sell,
            sell_amount: params.sell_amount,
            buy: params.buy,
            min_buy_amount: params.min_buy_amount,
            valid_after_ledger: latest,
            expires_at_ledger: expiration,
            expected_executor_reward_xlm: settings.executor_reward_xlm,
        };
        let draft = client.request_draft(&intent, mode, trustline_required)?;
        let summary = LimitOrderSummary {
            intent,
            placement_mode: mode,
            expires_in_seconds: duration * 5,
            trustline_required,
        };
        Ok(PreparedLimitOrder {
            manager: *self,
            draft,
            summary,
            authorization: None,
            transaction: None,
            placed: None,
        })
    }
}

struct PlacementTransaction {
    prepared: PreparedOrderTransaction,
    options: TxOptions,
    state: SubmissionState,
}

enum SubmissionState {
    Unsigned,
    RetryLater(Signed),
    Submitted(Signed),
}

impl PlacementTransaction {
    fn hash(&self) -> [u8; 32] {
        match &self.state {
            SubmissionState::Unsigned => self.prepared.hash(),
            SubmissionState::RetryLater(tx) | SubmissionState::Submitted(tx) => tx.hash,
        }
    }
}

/// Immutable review details and retry state. Reuse this value to avoid
/// requesting a second signature or creating another order after a timeout.
pub struct PreparedLimitOrder<'a> {
    manager: LimitOrderManager<'a>,
    draft: LimitOrderDraft,
    summary: LimitOrderSummary,
    authorization: Option<String>,
    transaction: Option<PlacementTransaction>,
    placed: Option<LimitOrderRecord>,
}

impl fmt::Debug for PreparedLimitOrder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedLimitOrder")
            .field("draft", &self.draft)
            .field("placed", &self.placed.is_some())
            .finish_non_exhaustive()
    }
}

impl PreparedLimitOrder<'_> {
    pub fn summary(&self) -> &LimitOrderSummary {
        &self.summary
    }
    pub fn draft(&self) -> &LimitOrderDraft {
        &self.draft
    }
    pub fn order_id(&self) -> String {
        self.draft.order_id()
    }
    pub fn authorization_entry_xdr(&self) -> Option<&str> {
        self.draft.authorization_entry_xdr()
    }
    pub fn placed(&self) -> Option<&LimitOrderRecord> {
        self.placed.as_ref()
    }

    fn recheck(&self) -> Result<(), Error> {
        let client = self.manager.client;
        let intent = &self.summary.intent;
        let settings = client.settlement_config()?;
        let ledger = client.latest_ledger()?;
        if intent.expected_executor_reward_xlm != settings.executor_reward_xlm
            || !self.draft.order.valid_in(ledger)
            || intent.expires_at_ledger
                > ledger.saturating_add(settings.max_order_ttl.min(LIMIT_ORDER_MAX_TTL_LEDGERS))
        {
            return Err(Error::Invalid("order reward or ledger window changed"));
        }
        let maker = address_strkey(&tx::account(&intent.maker));
        let account = client.account_info(&maker)?;
        if self.summary.placement_mode == PlacementMode::Detached
            && !can_authorize(&account, &maker)?
        {
            return Err(Error::Invalid("maker authorization changed"));
        }
        if needs_trustline(client, &account, &maker, &intent.buy)?
            && !self.summary.trustline_required
        {
            return Err(Error::Invalid("receive trustline changed"));
        }
        Ok(())
    }

    /// Place the reviewed order with the wallet. A rejected detached signature
    /// never triggers a paid placement transaction.
    pub fn place(
        &mut self,
        wallet: &dyn LimitOrderSigner,
        timeout: Duration,
    ) -> Result<PlacementResult, Error> {
        if let Some(record) = &self.placed {
            return Ok(PlacementResult::Placed(Box::new(record.clone())));
        }
        let maker = self.draft.maker;
        if wallet.account() != maker {
            return Err(Error::Invalid("wallet account changed"));
        }
        match self.summary.placement_mode {
            PlacementMode::Detached => {
                let record = self.place_detached(|unsigned, network| {
                    if wallet.account() != maker || !wallet.supports_detached() {
                        return Err(Error::Invalid("wallet authorization changed"));
                    }
                    let proof = wallet.sign_auth_entry(unsigned, network)?;
                    if wallet.account() != maker {
                        return Err(Error::Invalid("wallet account changed"));
                    }
                    Ok(proof)
                })?;
                Ok(PlacementResult::Placed(Box::new(record)))
            }
            PlacementMode::ContractOnChain => {
                let options = match &self.transaction {
                    Some(tx) => tx.options,
                    None => self.manager.client.options_for_signer(wallet, timeout)?,
                };
                self.place_onchain(&options, wallet, timeout)
            }
        }
    }

    /// Request a detached signature once, then retry publication with the same
    /// verified entry. The callback receives the unsigned XDR and network.
    pub fn place_detached(
        &mut self,
        sign: impl FnOnce(&str, Network) -> Result<String, Error>,
    ) -> Result<LimitOrderRecord, Error> {
        if self.summary.placement_mode != PlacementMode::Detached {
            return Err(Error::Invalid("expected a detached order"));
        }
        if let Some(record) = &self.placed {
            return Ok(record.clone());
        }
        if self.authorization.is_none() {
            self.recheck()?;
            let unsigned = self
                .authorization_entry_xdr()
                .ok_or(Error::Invalid("missing authorization"))?;
            let signed = sign(unsigned, self.draft.network)?;
            self.authorization = Some(normalize_signed_auth_entry(
                unsigned,
                &signed,
                &self.draft.maker,
                self.draft.network,
            )?);
        }
        self.recheck()?;
        let client = self.manager.client;
        let proof = self
            .authorization
            .as_deref()
            .ok_or(Error::Invalid("missing authorization proof"))?;
        let reply = client
            .api()
            .authorize_limit_order(&self.order_id(), proof)?;
        let context = RecordContext::new(client.network.passphrase(), self.draft.settlement);
        let record = order::parse_record(&reply, &context)?;
        if record.id() != self.draft.id()
            || record.authorization().is_some_and(|proof| {
                Some(&crate::scval::to_base64(proof)) != self.authorization.as_ref()
            })
        {
            return Err(Error::Invalid("registry returned another order or proof"));
        }
        self.placed = Some(record.clone());
        Ok(record)
    }

    /// Verify and admit an authorization already returned by a wallet.
    pub fn authorize(&mut self, signed_xdr: &str) -> Result<LimitOrderRecord, Error> {
        self.place_detached(|_, _| Ok(signed_xdr.to_owned()))
    }

    /// Build the guarded approval transaction without signing it.
    pub fn build_transaction(
        &self,
        options: &TxOptions,
    ) -> Result<PreparedOrderTransaction, Error> {
        let guard = self
            .manager
            .guard
            .ok_or(Error::Invalid("configure a trusted allowance guard"))?;
        let client = self.manager.client;
        self.draft
            .check(client, &options.source, PlacementMode::ContractOnChain)?;
        self.recheck()?;
        placement::prepare_guarded(client, self.manager.batcher, guard, &self.draft, options)
    }

    /// Delegate submission to an external signing flow. Its receipt must be
    /// for the exact prepared transaction. Keep a pending transaction for retry.
    /// For fee bumps use `place_onchain` so the SDK can verify the outer hash.
    pub fn place_onchain_with(
        &mut self,
        options: &TxOptions,
        submit: impl FnOnce(&PreparedOrderTransaction) -> Result<WalletReceipt, Error>,
    ) -> Result<PlacementResult, Error> {
        self.place_transaction(options, |tx| {
            if !matches!(tx.state, SubmissionState::Unsigned) {
                return Err(Error::UnknownSubmission(hex(&tx.hash())));
            }
            if tx.prepared.fee_source().is_some() {
                return Err(Error::Invalid(
                    "fee bumps require signed placement envelopes",
                ));
            }
            submit(&tx.prepared)
        })
    }

    fn place_transaction(
        &mut self,
        options: &TxOptions,
        submit: impl FnOnce(&mut PlacementTransaction) -> Result<WalletReceipt, Error>,
    ) -> Result<PlacementResult, Error> {
        self.draft.check(
            self.manager.client,
            &options.source,
            PlacementMode::ContractOnChain,
        )?;
        if let Some(record) = &self.placed {
            return Ok(PlacementResult::Placed(Box::new(record.clone())));
        }
        match &self.transaction {
            None => {
                self.transaction = Some(PlacementTransaction {
                    prepared: self.build_transaction(options)?,
                    options: *options,
                    state: SubmissionState::Unsigned,
                })
            }
            // Confirmation of an earlier submission must still work after expiry.
            Some(tx) if matches!(tx.state, SubmissionState::Submitted(_)) => {}
            Some(_) => self.recheck()?,
        }
        let tx = self.transaction.as_mut().expect("prepared transaction");
        let receipt = match submit(tx) {
            Ok(receipt) => receipt,
            Err(error @ (Error::Failed { .. } | Error::SubmissionRejected(_))) => {
                self.transaction = None;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let expected = tx.hash();
        match receipt {
            WalletReceipt::Failed => {
                self.transaction = None;
                Err(Error::SubmissionRejected(hex(&expected)))
            }
            WalletReceipt::Pending { hash } if hash == expected => {
                Ok(PlacementResult::Pending { hash })
            }
            WalletReceipt::Confirmed { hash, ledger }
                if hash == expected && ledger > 0 && self.draft.order.valid_in(ledger) =>
            {
                let mut payload = self.draft.raw().clone();
                payload["status"] = json!("OPEN");
                payload["placement_transaction_hash"] = json!(hex(&hash));
                payload["placement_ledger"] = json!(ledger);
                let context =
                    RecordContext::new(self.draft.network.passphrase(), self.draft.settlement);
                let record = order::parse_record(&payload, &context)?;
                self.placed = Some(record.clone());
                self.transaction = None;
                Ok(PlacementResult::Placed(Box::new(record)))
            }
            _ => Err(Error::InvalidConfirmation(hex(&expected))),
        }
    }

    /// Use the application's signer and check the maker's medium threshold
    /// before submitting the signed placement envelope. Retry on the same
    /// order to check the original hash and reuse the signed bytes.
    pub fn place_onchain(
        &mut self,
        options: &TxOptions,
        signer: &dyn Signer,
        timeout: Duration,
    ) -> Result<PlacementResult, Error> {
        let client = self.manager.client;
        let maker = self.draft.maker;
        let deadline = Instant::now()
            .checked_add(timeout)
            .filter(|_| !timeout.is_zero())
            .ok_or(Error::Invalid("invalid signing timeout"))?;
        self.place_transaction(options, |pending| {
            if signer.account() != maker {
                return Err(Error::Invalid("wallet account changed"));
            }
            let tx = &pending.prepared;
            let confirm = |signed: &Signed| {
                if Instant::now() >= deadline {
                    return Err(Error::UnknownSubmission(hex(&signed.hash)));
                }
                let result = client.poll(&signed.hash, deadline, Some(&signed.xdr))?;
                Ok(WalletReceipt::Confirmed {
                    hash: result.hash,
                    ledger: result.ledger,
                })
            };
            let verify = |inner: &str| {
                let account = client.account_info(&address_strkey(&tx::account(&maker)))?;
                assert_limit_order_signatures(tx, inner, &account)
            };
            let signed = match &pending.state {
                SubmissionState::Submitted(signed) => return confirm(signed),
                SubmissionState::RetryLater(signed) => {
                    verify(&signed.inner_xdr()?)?;
                    signed.clone()
                }
                SubmissionState::Unsigned => {
                    client.sign_for_submission(tx, tx.transaction().seq_num.0, signer, verify)?
                }
            };
            if signer.account() != maker {
                return Err(Error::Invalid("wallet account changed"));
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout("wallet signing"));
            }
            let receipt = match client.submit(tx, &signed.xdr) {
                Ok(reply) => match reply.status {
                    SendStatus::Rejected => {
                        return Err(Error::SubmissionRejected(hex(&signed.hash)));
                    }
                    SendStatus::TryAgainLater => {
                        let hash = signed.hash;
                        pending.state = SubmissionState::RetryLater(signed);
                        return Err(Error::UnknownSubmission(hex(&hash)));
                    }
                    SendStatus::Pending | SendStatus::Duplicate => confirm(&signed),
                },
                Err(error @ Error::Invalid(_)) => return Err(error),
                Err(error) => Err(error),
            };
            // A lost response can conceal admission. Resume with a lookup by hash
            // and keep the original bytes for any later rebroadcast.
            pending.state = SubmissionState::Submitted(signed);
            receipt
        })
    }
}
