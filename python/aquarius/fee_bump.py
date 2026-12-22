"""Offline fee sponsorship for signed Stellar transactions."""

from copy import deepcopy

from stellar_sdk import FeeBumpTransactionEnvelope, StrKey, TransactionBuilder, TransactionEnvelope

from .errors import AquariusError


def validate_max_fee(max_fee: int) -> None:
    if type(max_fee) is not int or not 0 < max_fee <= 1 << 50:
        raise AquariusError("max_fee must be a positive integer of at most 2^50 stroops")


def validate_base_fee(base_fee: int) -> None:
    if type(base_fee) is not int or not 100 <= base_fee <= 0xFFFFFFFF:
        raise AquariusError("base_fee must be an integer from 100 to 4294967295 stroops")


def fee_bump_bid(inner: TransactionEnvelope, base_fee: int, max_fee: int) -> int:
    """Check the fee before asking either signer for a signature."""
    validate_max_fee(max_fee)
    validate_base_fee(base_fee)
    if not isinstance(inner, TransactionEnvelope) or not inner.transaction.v1:
        raise AquariusError("Fee bumps require a Stellar v1 inner transaction")
    tx = inner.transaction
    count = len(tx.operations)
    if not count:
        raise AquariusError("The inner transaction has no operations")
    resource = tx.soroban_data.resource_fee.int64 if tx.soroban_data is not None else 0
    if type(resource) is not int or resource < 0:
        raise AquariusError("Invalid Soroban resource fee")
    if type(tx.fee) is not int or not 0 <= tx.fee <= 0xFFFFFFFF:
        raise AquariusError("Invalid inner fee")
    if base_fee * count < tx.fee - resource:
        raise AquariusError("base_fee is below the inner inclusion fee per operation")
    total = base_fee * (count + 1) + resource
    if total > max_fee:
        raise AquariusError(f"Fee bump requires {total} stroops, above max_fee of {max_fee}")
    return total


def build_fee_bump(
    signed_inner: TransactionEnvelope, fee_source: str, base_fee: int, max_fee: int
) -> FeeBumpTransactionEnvelope:
    """Build an unsigned outer envelope on the signed inner transaction's network.

    The caller reviews the inner transaction and supplies a G-address, an
    inclusion bid per operation and a total ceiling, both in stroops. This
    helper checks for signatures but leaves threshold verification to Stellar.
    It does not sign, submit, or modify the original envelope.
    """
    total = fee_bump_bid(signed_inner, base_fee, max_fee)
    if not signed_inner.signatures or any(not item.signature for item in signed_inner.signatures):
        raise AquariusError("The inner transaction must be signed")
    if not isinstance(fee_source, str) or not StrKey.is_valid_ed25519_public_key(fee_source):
        raise AquariusError("fee_source must be a Stellar G-address")
    outer = TransactionBuilder.build_fee_bump_transaction(
        fee_source, base_fee, deepcopy(signed_inner), signed_inner.network_passphrase
    )
    if outer.transaction.fee != total:
        raise AquariusError("Unexpected fee bump bid")
    return outer
