"""Offline payment and Soroban fee-bump vectors shared with JS and Rust."""
import json
from pathlib import Path

import pytest
from stellar_sdk import TransactionEnvelope

from aquarius import AquariusError, build_fee_bump

CASES = json.loads((Path(__file__).parents[2] / "testdata/fee-bump.json").read_text())


@pytest.mark.parametrize("case", CASES, ids=lambda c: c["name"])
def test_offline_fee_bump(case):
    inner = TransactionEnvelope.from_xdr(case["signed_inner"], case["passphrase"])
    payer, bid, total = case["fee_source"], case["base_fee"], case["total"]
    outer = build_fee_bump(inner, payer, bid, total)
    assert inner.to_xdr() == case["signed_inner"]
    assert inner.hash_hex() == case["inner_hash"]
    assert outer.to_xdr() == case["unsigned_outer"]
    assert outer.hash_hex() == case["outer_hash"]
    assert outer.transaction.fee == total
    with pytest.raises(AquariusError, match="max_fee"):
        build_fee_bump(inner, payer, bid, total - 1)
    with pytest.raises(AquariusError, match="v1"):
        build_fee_bump(outer, payer, bid, total)
    inner.signatures.clear()
    assert outer.to_xdr() == case["unsigned_outer"]
    with pytest.raises(AquariusError, match="signed"):
        build_fee_bump(inner, payer, bid, total)


def test_fee_bump_rejects_bad_inputs():
    case = CASES[0]
    inner = TransactionEnvelope.from_xdr(case["signed_inner"], case["passphrase"])
    payer = case["fee_source"]
    for bid, cap in [(99, 5000), (100.0, 5000), (2**32, 5000), (100, True),
                     (100, 0), (100, 300.0), (100, (1 << 50) + 1)]:
        with pytest.raises(AquariusError):
            build_fee_bump(inner, payer, bid, cap)
    with pytest.raises(AquariusError, match="G-address"):
        build_fee_bump(inner, "invalid", 100, 300)
    # A 201-stroop fee across two operations requires rounding up to 101.
    inner.transaction.fee = 201
    with pytest.raises(AquariusError, match="inclusion"):
        build_fee_bump(inner, payer, 100, 1000)
    assert build_fee_bump(inner, payer, 101, 1000).transaction.fee == 303
