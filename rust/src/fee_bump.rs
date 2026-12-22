//! Fee-bump envelopes for self-paid or sponsored transactions.
use crate::{
    AquariusClient, Error, Prepared, Signer,
    network::network_id,
    order::canonical_xdr,
    scval, tx,
    xdr::{
        DecoratedSignature, FeeBumpTransaction, FeeBumpTransactionEnvelope,
        FeeBumpTransactionInnerTx, Hash, MuxedAccount, Transaction, TransactionEnvelope,
        TransactionExt, TransactionSignaturePayload, TransactionSignaturePayloadTaggedTransaction,
        TransactionV1Envelope, Uint256,
    },
};
use sha2::{Digest, Sha256};
use std::fmt;

/// Opt in to a fee bump for each transaction on this client.
/// A separate restore and a subsequent invocation each have their own cap.
pub struct FeeBump {
    pub(crate) max_fee: u64,
    sponsor: Option<([u8; 32], Box<dyn Signer + Send + Sync>)>,
}

impl fmt::Debug for FeeBump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeeBump")
            .field("max_fee", &self.max_fee)
            .field("sponsored", &self.sponsor.is_some())
            .finish()
    }
}

impl FeeBump {
    /// Set the maximum total bid in stroops, including resources and inclusion.
    /// The transaction signer pays unless a different fee source is configured.
    pub fn new(max_fee: u64) -> Result<Self, Error> {
        if !(1..=1 << 50).contains(&max_fee) {
            return Err(Error::Invalid("invalid fee bump maximum in stroops"));
        }
        Ok(Self {
            max_fee,
            sponsor: None,
        })
    }

    /// Pin the sponsor's account. Changing the selected account requires new configuration.
    pub fn with_fee_source(mut self, signer: impl Signer + Send + Sync + 'static) -> Self {
        self.sponsor = Some((signer.account(), Box::new(signer)));
        self
    }

    fn fee_source(&self, source: [u8; 32]) -> [u8; 32] {
        self.sponsor
            .as_ref()
            .map_or(source, |(account, _)| *account)
    }

    pub(crate) fn plan(&self, inner: &Transaction, base_fee: u32) -> Result<Plan, Error> {
        let MuxedAccount::Ed25519(Uint256(source)) = inner.source_account else {
            return Err(Error::Invalid("expected a Stellar source account"));
        };
        Plan::new(inner, self.fee_source(source), base_fee, self.max_fee)
    }
}

/// A reviewed total fee and payer, independent of wallet state and signature bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Plan {
    pub(crate) source: [u8; 32],
    pub(crate) fee: u64,
}

impl Plan {
    fn new(
        inner: &Transaction,
        source: [u8; 32],
        base_fee: u32,
        max_fee: u64,
    ) -> Result<Self, Error> {
        if base_fee < 100 || inner.operations.is_empty() {
            return Err(Error::Invalid(
                "invalid fee bump base fee or operation count",
            ));
        }
        let resource = match &inner.ext {
            TransactionExt::V0 => 0,
            TransactionExt::V1(data) => u64::try_from(data.resource_fee)
                .map_err(|_| Error::Invalid("negative Soroban resource fee"))?,
        };
        let inclusion = u64::from(base_fee) * (inner.operations.len() as u64);
        let covered = resource + inclusion;
        if covered < u64::from(inner.fee) {
            return Err(Error::Invalid("fee bump bid below inner bid"));
        }
        // XDR allows up to 100 operations, a uint32 base fee and a signed int64 resource fee.
        let fee = covered + u64::from(base_fee);
        if fee > max_fee {
            return Err(Error::Invalid("fee bump exceeds maximum fee"));
        }
        Ok(Self { source, fee })
    }

    pub(crate) fn envelope(self, inner: TransactionV1Envelope) -> TransactionEnvelope {
        TransactionEnvelope::TxFeeBump(FeeBumpTransactionEnvelope {
            tx: FeeBumpTransaction {
                fee_source: MuxedAccount::Ed25519(Uint256(self.source)),
                fee: self.fee as i64,
                inner_tx: FeeBumpTransactionInnerTx::Tx(inner),
                ext: Default::default(),
            },
            signatures: Default::default(),
        })
    }
}

/// Wrap a signed v1 transaction for external signing without contacting the network.
/// `base_fee` is the inclusion bid per operation. The total is capped by `max_fee` in stroops.
/// Review the inner transaction and its network before signing. Stellar verifies signatures.
pub fn build_fee_bump(
    signed_inner_xdr: &str,
    fee_source: [u8; 32],
    base_fee: u32,
    max_fee: u64,
) -> Result<TransactionEnvelope, Error> {
    FeeBump::new(max_fee)?;
    let inner = signed_inner(signed_inner_xdr, true)?;
    Ok(Plan::new(&inner.tx, fee_source, base_fee, max_fee)?.envelope(inner))
}

/// The outer transaction hash used for signing, submission and confirmation.
pub fn fee_bump_hash(tx: &FeeBumpTransaction, network_id: &[u8; 32]) -> [u8; 32] {
    let payload = TransactionSignaturePayload {
        network_id: Hash(*network_id),
        tagged_transaction: TransactionSignaturePayloadTaggedTransaction::TxFeeBump(tx.clone()),
    };
    Sha256::digest(scval::to_xdr(&payload)).into()
}

fn has_signatures(signatures: &[DecoratedSignature]) -> bool {
    !signatures.is_empty() && signatures.iter().all(|s| !s.signature.0.is_empty())
}

fn signed_inner(xdr: &str, fee_bump: bool) -> Result<TransactionV1Envelope, Error> {
    match canonical_xdr(xdr) {
        Some(TransactionEnvelope::Tx(inner))
            if !inner.signatures.is_empty() && (!fee_bump || has_signatures(&inner.signatures)) =>
        {
            Ok(inner)
        }
        _ => Err(Error::Invalid("expected a signed v1 transaction")),
    }
}

impl<T> Prepared<T> {
    /// Payer of the outer fee, or `None` for an ordinary transaction.
    pub fn fee_source(&self) -> Option<[u8; 32]> {
        self.fee_bump.map(|plan| plan.source)
    }

    /// Build the unsigned outer envelope for an externally signed, reviewed inner transaction.
    pub fn fee_bump_xdr(&self, signed_inner_xdr: &str) -> Result<String, Error> {
        let plan = self
            .fee_bump
            .ok_or(Error::Invalid("no fee bump configured"))?;
        let inner = signed_inner(signed_inner_xdr, true)?;
        if &inner.tx != self.transaction() {
            return Err(Error::Invalid("wallet changed inner transaction"));
        }
        Ok(scval::to_base64(&plan.envelope(inner)))
    }
}

#[derive(Clone)]
pub(crate) struct Signed {
    pub(crate) xdr: String,
    pub(crate) hash: [u8; 32],
}

impl Signed {
    pub(crate) fn inner_xdr(&self) -> Result<String, Error> {
        match scval::from_base64(&self.xdr) {
            Some(TransactionEnvelope::Tx(_)) => Ok(self.xdr.clone()),
            Some(TransactionEnvelope::TxFeeBump(outer)) => {
                let FeeBumpTransactionInnerTx::Tx(inner) = outer.tx.inner_tx;
                Ok(scval::to_base64(&TransactionEnvelope::Tx(inner)))
            }
            _ => Err(Error::Invalid("invalid signed envelope")),
        }
    }
}

impl AquariusClient {
    /// Enable fee bumps for preparations and submissions. Off by default on both networks.
    pub fn with_fee_bump(mut self, fee_bump: FeeBump) -> Self {
        self.fee_bump = Some(fee_bump);
        self
    }

    fn check_plan<T>(&self, prepared: &Prepared<T>) -> Result<(), Error> {
        if prepared.network() != self.network() {
            return Err(Error::Invalid("transaction belongs to another network"));
        }
        match (&self.fee_bump, prepared.fee_bump) {
            (None, None) => Ok(()),
            (Some(config), Some(plan))
                if plan.fee <= config.max_fee
                    && matches!(prepared.transaction().source_account,
                    MuxedAccount::Ed25519(Uint256(source)) if config.fee_source(source) == plan.source) =>
            {
                Ok(())
            }
            _ => Err(Error::Invalid(
                "fee bump policy differs from prepared transaction",
            )),
        }
    }

    pub(crate) fn submission_hash<T>(
        &self,
        prepared: &Prepared<T>,
        signed: &str,
    ) -> Result<[u8; 32], Error> {
        self.check_plan(prepared)?;
        match (prepared.fee_bump, canonical_xdr(signed)) {
            (None, Some(TransactionEnvelope::Tx(inner)))
                if !inner.signatures.is_empty() && &inner.tx == prepared.transaction() =>
            {
                Ok(prepared.hash())
            }
            (Some(plan), Some(TransactionEnvelope::TxFeeBump(outer))) => {
                let FeeBumpTransactionInnerTx::Tx(inner) = &outer.tx.inner_tx;
                if !has_signatures(&inner.signatures)
                    || &inner.tx != prepared.transaction()
                    || !has_signatures(&outer.signatures)
                    || outer.tx.fee != plan.fee as i64
                    || outer.tx.fee_source != MuxedAccount::Ed25519(Uint256(plan.source))
                {
                    return Err(Error::Invalid("invalid signed fee bump envelope"));
                }
                Ok(fee_bump_hash(
                    &outer.tx,
                    &network_id(self.network().passphrase()),
                ))
            }
            _ => Err(Error::Invalid("transaction changed or signatures missing")),
        }
    }

    /// Only the sequence of a rejected transaction can differ from the original preparation.
    pub(crate) fn sign_for_submission<T>(
        &self,
        prepared: &Prepared<T>,
        sequence: i64,
        signer: &dyn Signer,
        verify_inner: impl FnOnce(&str) -> Result<(), Error>,
    ) -> Result<Signed, Error> {
        self.check_plan(prepared)?;
        let mut transaction = prepared.transaction().clone();
        transaction.seq_num.0 = sequence;
        let MuxedAccount::Ed25519(Uint256(source)) = transaction.source_account else {
            return Err(Error::Invalid("invalid transaction source"));
        };
        let payer = match self.fee_bump.as_ref().and_then(|b| b.sponsor.as_ref()) {
            Some((_, sponsor)) => sponsor.as_ref() as &dyn Signer,
            None => signer,
        };
        let check_accounts = || {
            if signer.account() != source
                || prepared.fee_source().is_some_and(|s| payer.account() != s)
            {
                return Err(Error::Invalid("wallet changed account"));
            }
            Ok(())
        };
        check_accounts()?;
        let unsigned = scval::to_base64(&tx::envelope(&transaction));
        let xdr = signer.sign_transaction(&unsigned, self.network())?;
        check_accounts()?;
        let inner = signed_inner(&xdr, prepared.fee_bump.is_some())?;
        if inner.tx != transaction {
            return Err(Error::Invalid("wallet changed inner transaction"));
        }
        verify_inner(&xdr)?;
        let network = network_id(self.network().passphrase());
        let Some(plan) = prepared.fee_bump else {
            return Ok(Signed {
                xdr,
                hash: tx::transaction_hash(&transaction, &network),
            });
        };
        check_accounts()?;
        let envelope = plan.envelope(inner);
        let xdr = payer.sign_transaction(&scval::to_base64(&envelope), self.network())?;
        check_accounts()?;
        let Some(TransactionEnvelope::TxFeeBump(signed)) = canonical_xdr(&xdr) else {
            return Err(Error::Invalid("expected a signed fee bump envelope"));
        };
        let TransactionEnvelope::TxFeeBump(expected) = envelope else {
            unreachable!()
        };
        if !has_signatures(&signed.signatures) || signed.tx != expected.tx {
            return Err(Error::Invalid(
                "missing signatures or changed fee bump transaction",
            ));
        }
        Ok(Signed {
            xdr,
            hash: fee_bump_hash(&signed.tx, &network),
        })
    }
}
