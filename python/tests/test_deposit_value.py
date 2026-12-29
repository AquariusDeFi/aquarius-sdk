"""The value guard of volatile and stable deposits. The pool states are shared with JavaScript."""

import json
from pathlib import Path
from types import SimpleNamespace

import pytest
from stellar_sdk import scval

from aquarius import NETWORKS, AquariusError, SlippageError
from aquarius.pool import Pool
from aquarius.submit import ConfirmedTx

CASES = json.loads(
    (Path(__file__).parents[2] / "testdata" / "deposit-value.json").read_text()
)
TOKENS = [
    "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
    "CDNVQW44C3HALYNVQ4SOBXY5EWYTGVYXX6JPESOLQDABJI5FC5LTRRUE",
]
POOL = "CCSXYUVLYALKJGIIYMGYLZI447VS6TDWFTVDL43B4IKK2WERHLWUVCRC"
OWNER = "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER"


def _vector(values):
    return scval.to_vec([scval.to_uint128(int(v)) for v in values])


def _pool_in(state):
    values = {
        "deposit": scval.to_vec([_vector(state["charged"]), scval.to_uint128(int(state["minted"]))]),
        "get_total_shares": scval.to_uint128(int(state["supply"])),
        "get_reserves": _vector(state["reserves"]),
    }
    reads, writes = [], []

    def submit(fn, args, *, auth):
        writes.append(args)
        return ConfirmedTx("hash", values["deposit"])

    client = SimpleNamespace(
        network=NETWORKS["testnet"],
        _read_source=lambda **kwargs: OWNER,
        _read_router=lambda fn, args: reads.append(fn) or values[fn],
        _submit_router=submit,
    )
    return Pool(POOL, bytes(32), state["type"], 30, TOKENS, [], client), reads, writes


def _deposit(pool, state):
    return pool.deposit(
        [int(a) for a in state["charged"]], slippage=state.get("slippage", 0.01),
    )


@pytest.mark.parametrize("state", CASES["accepted"], ids=lambda s: s["name"])
def test_deposit_accepts(state):
    pool, reads, writes = _pool_in(state)
    _deposit(pool, state)
    assert reads == (
        ["deposit", "get_total_shares", "get_reserves"] if state["reads_state"] else ["deposit"]
    )
    assert [scval.from_uint128(args[-1]) for args in writes] == [int(state["min_shares"])]


@pytest.mark.parametrize("state", CASES["refused"], ids=lambda s: s["name"])
def test_deposit_refuses(state):
    pool, _, writes = _pool_in(state)
    with pytest.raises(AquariusError, match="too small for the pool's share price") as caught:
        _deposit(pool, state)
    assert not isinstance(caught.value, SlippageError)  # retrying the same amounts does not help
    assert f"{state['loss']} of the amount paid" in str(caught.value)
    assert state["advice"] in str(caught.value)
    assert writes == []


@pytest.mark.parametrize(
    "state", [s for s in CASES["accepted"] + CASES["refused"] if s["type"] == "volatile"],
    ids=lambda s: s["name"],
)
def test_volatile_states_mint_what_the_pool_formula_mints(state):
    supply, minted = int(state["supply"]), int(state["minted"])
    charged, reserves = ([int(v) for v in state[key]] for key in ("charged", "reserves"))
    if supply == 0:
        assert minted**2 == charged[0] * charged[1]
    else:
        assert minted == min((r + a) * supply // r for r, a in zip(reserves, charged)) - supply
