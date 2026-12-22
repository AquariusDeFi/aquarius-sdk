//! Verification of wallet responses for limit orders.

use super::{Error, Network};
use crate::{
    network::network_id,
    order::canonical_xdr,
    prepare::Prepared,
    scval, tx,
    xdr::{
        Hash, HashIdPreimage, HashIdPreimageSorobanAuthorizationWithAddress, ScVal,
        SorobanAuthorizationEntry, SorobanCredentials, TransactionEnvelope, TransactionV1Envelope,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

fn unsigned_entry(
    unsigned_xdr: &str,
    maker: &[u8; 32],
) -> Result<SorobanAuthorizationEntry, Error> {
    let entry: SorobanAuthorizationEntry =
        canonical_xdr(unsigned_xdr).ok_or(Error::Invalid("invalid authorization XDR"))?;
    if !matches!(&entry.credentials, SorobanCredentials::AddressV2(c) if c.address==tx::account(maker) && c.signature==ScVal::Void)
    {
        return Err(Error::Invalid(
            "expected an unsigned ADDRESS_V2 authorization from the maker",
        ));
    }
    Ok(entry)
}

/// Construct the wallet signing preimage for a validated ADDRESS_V2 authorization.
pub fn auth_entry_preimage(
    unsigned_xdr: &str,
    maker: &[u8; 32],
    network: Network,
) -> Result<HashIdPreimage, Error> {
    let entry = unsigned_entry(unsigned_xdr, maker)?;
    let SorobanCredentials::AddressV2(c) = entry.credentials else {
        unreachable!()
    };
    Ok(HashIdPreimage::SorobanAuthorizationWithAddress(
        HashIdPreimageSorobanAuthorizationWithAddress {
            network_id: Hash(network_id(network.passphrase())),
            nonce: c.nonce,
            signature_expiration_ledger: c.signature_expiration_ledger,
            address: c.address,
            invocation: entry.root_invocation,
        },
    ))
}

fn verify(key: &[u8; 32], digest: &[u8; 32], signature: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (
        VerifyingKey::from_bytes(key),
        Signature::from_slice(signature),
    ) else {
        return false;
    };
    key.verify_strict(digest, &sig).is_ok()
}

/// Accept a base64 raw Ed25519 signature or a complete wallet authorization entry.
/// Match the entire invocation tree, nonce, account, expiry and network before publishing.
pub fn normalize_signed_auth_entry(
    unsigned_xdr: &str,
    wallet_result: &str,
    maker: &[u8; 32],
    network: Network,
) -> Result<String, Error> {
    let mut entry = unsigned_entry(unsigned_xdr, maker)?;
    let invalid = Error::Invalid("wallet authorization differs from the reviewed draft");
    let bytes = STANDARD
        .decode(wallet_result)
        .map_err(|_| Error::Invalid("invalid wallet response encoding"))?;
    let signature = if bytes.len() == 64 {
        bytes
    } else {
        let Some(mut returned) = canonical_xdr::<SorobanAuthorizationEntry>(wallet_result) else {
            return Err(invalid);
        };
        let SorobanCredentials::AddressV2(c) = &mut returned.credentials else {
            return Err(invalid);
        };
        let signed = std::mem::replace(&mut c.signature, ScVal::Void);
        if returned != entry {
            return Err(invalid);
        }
        let Some([item]) = scval::as_vec(&signed) else {
            return Err(invalid);
        };
        let Some(ScVal::Bytes(sig)) = scval::field(item, "signature") else {
            return Err(invalid);
        };
        let expected = scval::structure(vec![
            ("public_key", scval::bytes(maker)),
            ("signature", scval::bytes(sig.as_slice())),
        ]);
        if item != &expected {
            return Err(invalid);
        }
        sig.as_slice().to_vec()
    };
    let preimage = auth_entry_preimage(unsigned_xdr, maker, network)?;
    let digest = Sha256::digest(scval::to_xdr(&preimage)).into();
    if !verify(maker, &digest, &signature) {
        return Err(Error::Invalid("invalid maker signature on authorization"));
    }
    let SorobanCredentials::AddressV2(c) = &mut entry.credentials else {
        unreachable!()
    };
    c.signature = scval::vec(vec![scval::structure(vec![
        ("public_key", scval::bytes(maker)),
        ("signature", scval::bytes(&signature)),
    ])]);
    Ok(scval::to_base64(&entry))
}

/// Require signatures on exactly the transaction reviewed by the user.
pub fn assert_limit_order_transaction<T>(
    prepared: &Prepared<T>,
    signed_xdr: &str,
) -> Result<TransactionV1Envelope, Error> {
    let Some(TransactionEnvelope::Tx(envelope)) = canonical_xdr(signed_xdr) else {
        return Err(Error::Invalid("invalid signed envelope"));
    };
    if envelope.signatures.is_empty() || &envelope.tx != prepared.transaction() {
        return Err(Error::Invalid("missing signatures or changed transaction"));
    }
    Ok(envelope)
}

/// For an all-Ed25519 account, also check signer weights and the medium threshold.
/// Other signer types require verification by Stellar.
pub fn assert_limit_order_signatures<T>(
    prepared: &Prepared<T>,
    signed_xdr: &str,
    account: &Value,
) -> Result<(), Error> {
    let envelope = assert_limit_order_transaction(prepared, signed_xdr)?;
    check_threshold(&envelope, &prepared.hash(), account)
}

fn check_threshold(
    envelope: &TransactionV1Envelope,
    hash: &[u8; 32],
    account: &Value,
) -> Result<(), Error> {
    let invalid = || Error::Invalid("invalid account signing requirements");
    let threshold = &account["thresholds"];
    let required = threshold["med_threshold"]
        .as_u64()
        .ok_or_else(invalid)?
        .max(1)
        .max(threshold["low_threshold"].as_u64().unwrap_or_default());
    let signers = account["signers"].as_array().ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    let mut weight = 0u64;
    for signer in signers {
        match signer["type"].as_str() {
            Some("ed25519_public_key") => {}
            Some("sha256_hash" | "preauth_tx" | "ed25519_signed_payload") => return Ok(()),
            _ => return Err(invalid()),
        }
        let key = stellar_strkey::ed25519::PublicKey::from_string(
            signer["key"].as_str().ok_or_else(invalid)?,
        )
        .map_err(|_| invalid())?
        .0;
        if !seen.insert(key) {
            return Err(invalid());
        }
        let w = signer["weight"]
            .as_u64()
            .filter(|w| *w <= 255)
            .ok_or_else(invalid)?;
        if envelope
            .signatures
            .iter()
            .any(|sig| sig.hint.0 == key[28..] && verify(&key, hash, sig.signature.0.as_slice()))
        {
            weight += w;
        }
    }
    if weight < required {
        return Err(Error::Invalid("additional signatures required"));
    }
    Ok(())
}
