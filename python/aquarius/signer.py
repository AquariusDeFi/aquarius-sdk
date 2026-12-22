from __future__ import annotations

from typing import TypeVar

from stellar_sdk import FeeBumpTransactionEnvelope, Keypair, StrKey, TransactionEnvelope

from .errors import AquariusError, UserRejectedError, is_user_rejection

_Envelope = TypeVar("_Envelope", TransactionEnvelope, FeeBumpTransactionEnvelope)

# A signer is anything that identifies an account and signs a transaction
# envelope. A stellar-sdk Keypair satisfies this as-is (public_key and secret
# attributes); custom signers provide `public_key` plus `sign(tx_xdr) -> str`
# returning the signed envelope XDR. Raw secret strings are never accepted.


def signer_public_key(signer) -> str:
    key = signer.public_key
    return key() if callable(key) else key


def signing_account(signer) -> str:
    """Require a signing keypair or an XDR wallet with a Stellar account."""
    if isinstance(signer, Keypair):
        if not signer.can_sign():
            raise AquariusError("A fee bump requires a signing Keypair")
    elif not callable(getattr(signer, "sign", None)):
        raise AquariusError("A fee bump requires a Keypair or a wallet signer")
    try:
        key = signer_public_key(signer)
    except AttributeError as error:
        raise AquariusError("The fee bump signer must identify a Stellar account") from error
    if not isinstance(key, str) or not StrKey.is_valid_ed25519_public_key(key):
        raise AquariusError("The fee bump signer must identify a Stellar account")
    return key


def sign_transaction(signer, tx: _Envelope, passphrase: str) -> _Envelope:
    try:
        secret = getattr(signer, "secret", None)
        if isinstance(secret, str):
            tx.sign(Keypair.from_secret(secret))
            return tx
        signed_xdr = signer.sign(tx.to_xdr())
        try:
            return type(tx).from_xdr(signed_xdr, passphrase)
        except Exception as error:
            raise AquariusError("Signer returned an invalid transaction envelope") from error
    except Exception as error:  # noqa: BLE001 — classify, then re-raise
        if is_user_rejection(error):
            raise UserRejectedError("Transaction cancelled by the user") from error
        raise


def sign_checked(signer, account: str, tx: _Envelope) -> _Envelope:
    """Check the account and every byte the wallet was asked to sign.

    The outer signature base includes the complete signed inner envelope.
    Stellar checks account thresholds and signature validity at submission.
    """
    if signing_account(signer) != account:
        raise AquariusError("Fee bump signer account changed before signing")
    expected = tx.signature_base()
    signed = sign_transaction(signer, tx, tx.network_passphrase)
    if signing_account(signer) != account:
        raise AquariusError("Fee bump signer account changed while signing")
    if (signed.signature_base() != expected
            or isinstance(signed, TransactionEnvelope) and not signed.transaction.v1):
        raise AquariusError("Signer changed the fee bump transaction")
    if not signed.signatures or any(not item.signature for item in signed.signatures):
        raise AquariusError("Signer returned a transaction without signatures")
    return signed
