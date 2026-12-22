"""SubmitEngine sequence-recovery tests on a fake RPC server — no network."""
import math
from types import SimpleNamespace

import pytest
from stellar_sdk import Account, Keypair, Network, SorobanDataBuilder, SorobanServer, scval, xdr
from stellar_sdk.exceptions import ConnectionError as RpcConnectionError
from stellar_sdk.soroban_rpc import AuthMode, GetTransactionStatus, SendTransactionStatus
from stellar_sdk.xdr import (
    Int64,
    TransactionResult,
    TransactionResultCode,
    TransactionResultExt,
    TransactionResultResult,
)

from aquarius import AquariusClient, AquariusError, SlippageError, XLM
from aquarius import submit
from aquarius.authorization import authorized_invocation, source_account_entry
from aquarius.submit import SubmitEngine

PASSPHRASE = Network.TESTNET_NETWORK_PASSPHRASE
KEYPAIR = Keypair.random()
STALE_SEQUENCE = 100  # what the lagging replica serves on the first load
CHAIN_SEQUENCE = 105  # where the chain actually is
CONTRACT = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC"
CONFIRMED_LEDGER = 1000  # the ledger that applies every submitted transaction


def rejection_xdr(code: TransactionResultCode) -> str:
    return TransactionResult(
        fee_charged=Int64(0),
        result=TransactionResultResult(code=code, inner_result_pair=None, results=None),
        ext=TransactionResultExt(0),
    ).to_xdr()


def rejected(code: TransactionResultCode) -> SimpleNamespace:
    return SimpleNamespace(
        status=SendTransactionStatus.ERROR, error_result_xdr=rejection_xdr(code), hash="rejected"
    )


PENDING = SimpleNamespace(status=SendTransactionStatus.PENDING, hash="abc123")
BAD_SEQ = rejected(TransactionResultCode.txBAD_SEQ)


class FakeServer:
    """Scripted send_transaction responses; the first account load serves a
    stale sequence (lagging replica), later loads the converged one."""

    def __init__(self, send_responses, latest_ledgers=()):
        self.send_responses = list(send_responses)
        self.loads = 0
        self.submitted = []
        self.latest_ledgers = list(latest_ledgers)  # the last one repeats
        self.calls = []

    def load_account(self, account_id: str) -> Account:
        self.loads += 1
        return Account(account_id, STALE_SEQUENCE if self.loads == 1 else CHAIN_SEQUENCE)

    def send_transaction(self, envelope):
        self.submitted.append(envelope)
        return self.send_responses.pop(0)

    def poll_transaction(self, tx_hash, max_attempts, sleep_strategy):
        return SimpleNamespace(
            status=GetTransactionStatus.SUCCESS, result_meta_xdr=None, ledger=CONFIRMED_LEDGER
        )

    def get_health(self):
        self.calls.append("get_health")
        latest = self.latest_ledgers[0]
        if len(self.latest_ledgers) > 1:
            self.latest_ledgers.pop(0)
        if isinstance(latest, Exception):
            raise latest
        return SimpleNamespace(latest_ledger=latest)

    def simulate_transaction(self, tx, *, auth_mode=None):
        self.calls.append("simulate")
        return SimpleNamespace(restore_preamble=None, error=None, results=[
            SimpleNamespace(xdr=scval.to_uint32(7).to_xdr())
        ])

    def prepare_transaction(self, tx, simulation):
        return tx


@pytest.fixture(autouse=True)
def no_delays(monkeypatch):
    monkeypatch.setattr(SubmitEngine, "_bad_seq_delays_s", (0, 0))


def submit_through(server: FakeServer):
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100)
    tx = engine.build_transaction(
        KEYPAIR.public_key, lambda b: b.append_manage_data_op("test", "1")
    )
    assert tx.transaction.sequence == STALE_SEQUENCE + 1
    return engine.sign_and_submit(tx, KEYPAIR)


def test_bad_seq_is_resigned_with_fresh_sequence_and_resubmitted():
    server = FakeServer([BAD_SEQ, PENDING])
    confirmed = submit_through(server)

    assert confirmed.tx_hash == "abc123"
    assert len(server.submitted) == 2
    resubmitted = server.submitted[1]
    assert resubmitted.transaction.sequence == CHAIN_SEQUENCE + 1  # reloaded, not stale
    assert len(resubmitted.signatures) == 1  # stale signature dropped, re-signed
    KEYPAIR.verify(resubmitted.hash(), resubmitted.signatures[0].signature)


def test_bad_seq_gives_up_after_bounded_retries():
    server = FakeServer([BAD_SEQ, BAD_SEQ, BAD_SEQ])
    with pytest.raises(AquariusError, match="txBAD_SEQ"):
        submit_through(server)
    assert len(server.submitted) == 3  # initial + one per configured delay


def test_other_rejections_are_not_retried():
    server = FakeServer([rejected(TransactionResultCode.txINSUFFICIENT_BALANCE)])
    with pytest.raises(AquariusError, match="txINSUFFICIENT_BALANCE"):
        submit_through(server)
    assert len(server.submitted) == 1


def diagnostic_event(contract_code=None):
    topics = [scval.to_symbol("error")]
    if contract_code is not None:
        topics.append(xdr.SCVal(
            xdr.SCValType.SCV_ERROR,
            error=xdr.SCError(xdr.SCErrorType.SCE_CONTRACT, contract_code=xdr.Uint32(contract_code)),
        ))
    return xdr.DiagnosticEvent(False, xdr.ContractEvent(
        ext=xdr.ExtensionPoint(0), contract_id=None,
        type=xdr.ContractEventType.DIAGNOSTIC,
        body=xdr.ContractEventBody(0, xdr.ContractEventV0(topics, scval.to_void())),
    )).to_xdr()


@pytest.mark.parametrize("events, error_type, attempts", [
    (None, AquariusError, 1),
    ([], AquariusError, 1),
    ([diagnostic_event()], AquariusError, 1),
    ([diagnostic_event(2006)], SlippageError, 3),
])
def test_swap_retries_failed_transactions_only_for_diagnosed_slippage(
    monkeypatch, events, error_type, attempts
):
    client = AquariusClient(network="testnet")
    monkeypatch.setattr(AquariusClient, "_requote_delays_s", (0, 0))
    server = FakeServer([])
    server.poll_transaction = lambda *a, **k: SimpleNamespace(
        status=GetTransactionStatus.FAILED, diagnostic_events_xdr=events, ledger=None,
    )
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100)
    quotes = []

    def quote(*args, **kwargs):
        quotes.append(1)
        return SimpleNamespace(execute=lambda: engine._poll("failed-hash"))

    monkeypatch.setattr(client, "quote", quote)
    with pytest.raises(error_type) as caught:
        client.swap(XLM, XLM, amount_out=1, retries=2)
    assert type(caught.value) is error_type
    assert caught.value.tx_hash == "failed-hash"
    assert len(quotes) == attempts
    if error_type is AquariusError:
        assert "without recognized diagnostics" in str(caught.value)


def test_read_with_no_result_raises_typed_error():
    server = FakeServer([])
    server.simulate_transaction = lambda tx: SimpleNamespace(
        restore_preamble=None, error=None, results=[]
    )
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100)
    with pytest.raises(AquariusError, match="no result"):
        engine.read(KEYPAIR.public_key, lambda b: b.append_manage_data_op("test", "1"))


def test_reads_share_one_account_fetch():
    server = FakeServer([])
    server.simulate_transaction = lambda tx: SimpleNamespace(
        restore_preamble=None, error=None,
        results=[SimpleNamespace(xdr=scval.to_uint32(7).to_xdr())],
    )
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100)
    for _ in range(3):
        value = engine.read(KEYPAIR.public_key, lambda b: b.append_manage_data_op("t", "1"))
    assert scval.from_uint32(value) == 7
    assert server.loads == 1  # sequence numbers are irrelevant to simulation


def test_write_builds_always_load_a_fresh_account():
    server = FakeServer([])
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100)
    engine.build_transaction(KEYPAIR.public_key, lambda b: b.append_manage_data_op("t", "1"))
    engine.build_transaction(KEYPAIR.public_key, lambda b: b.append_manage_data_op("t", "1"))
    assert server.loads == 2  # writes must never reuse a cached sequence


class PreparingServer(FakeServer):
    """Use stellar-sdk's real assembly, including its empty-auth fallback.

    It serves no network config, so engines on it disable instruction headroom.
    """

    def __init__(self, *, restore=False, error=None):
        super().__init__([BAD_SEQ, PENDING])
        self.restore = restore
        self.error = error
        self.simulations = []
        self.operations = []
        self.assembled = []
        self.rpc_auth = source_account_entry(authorized_invocation(
            CONTRACT, "unexpected_transfer", [scval.to_int128(999)]
        )).to_xdr()

    def simulate_transaction(self, tx, *, auth_mode=None):
        self.simulations.append((auth_mode, [e.to_xdr() for e in tx.transaction.operations[0].auth]))
        self.operations.append(tx.transaction.operations[0].to_xdr_object().to_xdr())
        return SimpleNamespace(
            restore_preamble=object() if self.restore and len(self.simulations) == 1 else None,
            error=self.error,
            min_resource_fee=17,
            transaction_data=SorobanDataBuilder().build().to_xdr(),
            results=[SimpleNamespace(auth=[self.rpc_auth], xdr=scval.to_uint32(7).to_xdr())],
        )

    def prepare_transaction(self, tx, simulation):
        self.assembled.append(simulation)
        return SorobanServer.prepare_transaction(self, tx, simulation)


def contract_append(auth):
    return lambda b: b.append_invoke_contract_function_op(
        CONTRACT, "fixed", [scval.to_uint32(5)], auth=auth
    )


@pytest.mark.parametrize("empty", [False, True])
def test_prepare_enforces_and_preserves_auth_despite_rpc_auth(empty):
    server = PreparingServer()
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    auth = [] if empty else [source_account_entry(authorized_invocation(
        CONTRACT, "fixed", [scval.to_uint32(5)]
    ))]
    expected = [entry.to_xdr() for entry in auth]

    tx = engine.prepare(KEYPAIR.public_key, contract_append(auth))

    assert server.simulations == [(AuthMode.ENFORCE, expected)]
    assert [entry.to_xdr() for entry in tx.transaction.operations[0].auth] == expected
    # The simulation's minimum of 17 exceeds its resourceFee of 0.
    # It must stay in the resource budget, including 50% headroom.
    assert tx.transaction.soroban_data.resource_fee.int64 == 26
    assert tx.transaction.fee == 126


def test_prepare_restores_then_enforces_the_same_auth(monkeypatch):
    server = PreparingServer(restore=True)
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    auth = [source_account_entry(authorized_invocation(CONTRACT, "fixed", [scval.to_uint32(5)]))]
    expected = [entry.to_xdr() for entry in auth]
    restores = []
    monkeypatch.setattr(engine, "_restore", lambda *args: restores.append(args))

    tx = engine.prepare(KEYPAIR.public_key, contract_append(auth), signer=object())

    assert len(restores) == 1
    assert server.simulations == [(AuthMode.ENFORCE, expected)] * 2
    assert [entry.to_xdr() for entry in tx.transaction.operations[0].auth] == expected


def test_restore_reuses_the_original_operation_without_rebuilding_auth(monkeypatch):
    server = PreparingServer(restore=True)
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    builds = []

    def append(builder):
        builds.append(True)
        return builder.append_invoke_contract_function_op(
            CONTRACT, "fixed", [scval.to_uint32(len(builds))], auth=[]
        )

    monkeypatch.setattr(engine, "_restore", lambda *args: None)
    tx = engine.prepare(KEYPAIR.public_key, append, signer=object())

    assert len(builds) == 1
    assert server.operations[0] == server.operations[1]
    assert tx.transaction.operations[0].to_xdr_object().to_xdr() == server.operations[0]


def test_second_restore_preamble_stops_before_assembly(monkeypatch):
    server = PreparingServer()
    simulate = server.simulate_transaction

    def archived(tx, *, auth_mode):
        result = simulate(tx, auth_mode=auth_mode)
        result.restore_preamble = object()
        return result

    server.simulate_transaction = archived
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    monkeypatch.setattr(engine, "_restore", lambda *args: None)
    with pytest.raises(AquariusError, match="archived"):
        engine.prepare(KEYPAIR.public_key, contract_append([]), signer=object())
    assert server.assembled == []


def test_prepare_with_no_result_stops_before_assembly():
    server = PreparingServer()
    simulate = server.simulate_transaction

    def no_result(tx, *, auth_mode):
        result = simulate(tx, auth_mode=auth_mode)
        result.results = []
        return result

    server.simulate_transaction = no_result
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    with pytest.raises(AquariusError, match="no result"):
        engine.prepare(KEYPAIR.public_key, contract_append([]))
    assert server.assembled == []


def test_prepare_fails_closed_if_assembly_changes_auth():
    server = PreparingServer()
    original_prepare = server.prepare_transaction

    def changed_auth(tx, simulation):
        assembled = original_prepare(tx, simulation)
        assembled.transaction.operations[0].auth = [source_account_entry(
            authorized_invocation(CONTRACT, "unexpected_transfer", [])
        )]
        return assembled

    server.prepare_transaction = changed_auth
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    with pytest.raises(AquariusError, match="authorization"):
        engine.prepare(KEYPAIR.public_key, contract_append([]))


def test_enforcement_error_stops_before_assembly():
    server = PreparingServer(error="Error(Auth, InvalidAction)")
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    with pytest.raises(AquariusError, match="Auth"):
        engine.prepare(KEYPAIR.public_key, contract_append([]))
    assert server.assembled == []


def test_sequence_retry_keeps_prepared_auth(monkeypatch):
    server = PreparingServer()
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    auth = [source_account_entry(authorized_invocation(CONTRACT, "fixed", [scval.to_uint32(5)]))]
    expected = [entry.to_xdr() for entry in auth]
    tx = engine.prepare(KEYPAIR.public_key, contract_append(auth))
    # No real signing: exercise only the sequence-refresh and resubmit wiring.
    monkeypatch.setattr("aquarius.submit.sign_transaction", lambda signer, tx, passphrase: tx)

    engine.sign_and_submit(tx, object())

    assert len(server.submitted) == 2
    assert all([e.to_xdr() for e in tx.transaction.operations[0].auth] == expected
               for tx in server.submitted)
    assert len(server.simulations) == 1


class FakeClock:
    def __init__(self):
        self.now = 0.0
        self.sleeps = []

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds


@pytest.fixture
def clock(monkeypatch):
    fake = FakeClock()
    monkeypatch.setattr(submit, "time", fake)
    return fake


def manage_data(builder):
    return builder.append_manage_data_op("t", "1")


def write(engine):
    tx = engine.prepare(KEYPAIR.public_key, manage_data, KEYPAIR)
    return engine.sign_and_submit(tx, KEYPAIR)


def client_on(server):
    client = AquariusClient(network="testnet")
    client.engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    return client


def test_simulations_and_writes_never_poll_for_the_next_ledger(clock):
    server = FakeServer([PENDING, PENDING], latest_ledgers=[CONFIRMED_LEDGER])
    engine = SubmitEngine(server, PASSPHRASE, base_fee=100, instruction_headroom=0)
    engine.read(KEYPAIR.public_key, manage_data)
    write(engine)
    write(engine)
    engine.read(KEYPAIR.public_key, manage_data)
    assert server.calls == ["simulate"] * 4
    assert clock.sleeps == []


def test_wait_for_next_ledger_without_a_transaction_waits_past_the_current_ledger(clock):
    server = FakeServer(
        [], latest_ledgers=[CONFIRMED_LEDGER, CONFIRMED_LEDGER, CONFIRMED_LEDGER + 1]
    )
    assert client_on(server).wait_for_next_ledger() == CONFIRMED_LEDGER + 1
    assert server.calls == ["get_health"] * 3
    assert clock.sleeps == [1.0, 1.0]


def test_wait_for_next_ledger_defaults_to_the_last_transaction_ledger(clock):
    server = FakeServer(
        [PENDING], latest_ledgers=[CONFIRMED_LEDGER, CONFIRMED_LEDGER, CONFIRMED_LEDGER + 1]
    )
    client = client_on(server)
    write(client.engine)
    server.calls.clear()
    assert client.wait_for_next_ledger() == CONFIRMED_LEDGER + 1
    assert server.calls == ["get_health"] * 3

    server.calls.clear()
    server.latest_ledgers = [CONFIRMED_LEDGER + 1]  # already past it: no further wait
    assert client.wait_for_next_ledger() == CONFIRMED_LEDGER + 1
    assert server.calls == ["get_health"]


def test_wait_for_next_ledger_waits_past_an_explicit_ledger(clock):
    server = FakeServer(
        [PENDING], latest_ledgers=[CONFIRMED_LEDGER, CONFIRMED_LEDGER + 1, CONFIRMED_LEDGER + 2]
    )
    client = client_on(server)
    write(client.engine)
    server.calls.clear()
    assert client.wait_for_next_ledger(CONFIRMED_LEDGER + 1) == CONFIRMED_LEDGER + 2
    assert server.calls == ["get_health"] * 3


def test_wait_for_next_ledger_recovers_before_and_after_the_first_ledger(clock):
    lost = RpcConnectionError("connection reset")
    server = FakeServer([], [lost, CONFIRMED_LEDGER, lost, CONFIRMED_LEDGER + 1])
    assert client_on(server).wait_for_next_ledger() == CONFIRMED_LEDGER + 1
    assert server.calls == ["get_health"] * 4


def test_wait_for_next_ledger_bounds_transport_retries(clock):
    lost = RpcConnectionError("connection reset")
    with pytest.raises(AquariusError) as exc:
        client_on(FakeServer([], [lost])).wait_for_next_ledger(timeout=2)
    assert exc.value.__cause__ is lost
    assert clock.sleeps == [1, 1]


def test_wait_for_next_ledger_raises_when_the_ledger_does_not_advance_in_time(clock):
    server = FakeServer([PENDING], latest_ledgers=[CONFIRMED_LEDGER])
    client = client_on(server)
    write(client.engine)
    server.calls.clear()
    with pytest.raises(AquariusError, match=f"did not advance past ledger {CONFIRMED_LEDGER} within 30 s"):
        client.wait_for_next_ledger()
    assert server.calls == ["get_health"] * 31  # at 0 s, 1 s, ..., 30 s


@pytest.mark.parametrize(
    "kwargs, message",
    [
        *[({"ledger": bad}, "ledger must be a non-negative integer")
          for bad in (-1, 1.5, True, "1")],
        *[({"timeout": bad}, "timeout must be a positive finite number")
          for bad in (0, -1, math.inf, math.nan, True, "30", 10**400)],
    ],
)
def test_wait_for_next_ledger_rejects_invalid_arguments(kwargs, message):
    server = FakeServer([], latest_ledgers=[CONFIRMED_LEDGER])
    with pytest.raises(AquariusError, match=message):
        client_on(server).wait_for_next_ledger(**kwargs)
    assert server.calls == []


@pytest.mark.parametrize("method", ["prepare", "read"])
@pytest.mark.parametrize("case", ["handled", "missing", "invalid", "trustline", "trustline_missing", "trustline_invalid"])
def test_simulation_error_ignores_handled_trustline_probe(method, case):
    import json
    from pathlib import Path
    from aquarius import NoTrustlineError

    testdata = Path(__file__).resolve().parents[2] / "testdata"
    fixture = json.loads((testdata / "simulation_error_after_handled_probe.json").read_text())
    events = fixture["events_xdr"]
    message = fixture["error"]
    error_type = SlippageError
    if case == "missing":
        events = None
    elif case == "invalid":
        events = ["invalid"]
    elif case.startswith("trustline"):
        message = fixture["missing_trustline_error"]
        fixture = json.loads((testdata / "diagnostic_events_missing_trustline.json").read_text())
        events = fixture["events_xdr"]
        if case == "trustline_missing":
            events = None
        elif case == "trustline_invalid":
            events = ["invalid"]
        error_type = NoTrustlineError
    server = FakeServer([])
    server.simulate_transaction = lambda *args, **kwargs: SimpleNamespace(
        error=message, events=events, restore_preamble=None,
    )
    engine = SubmitEngine(server, PASSPHRASE, "100")
    with pytest.raises(error_type) as caught:
        getattr(engine, method)(KEYPAIR.public_key, lambda builder: builder.append_manage_data_op("test", "1"))
    if error_type is SlippageError:
        assert "#2006" in str(caught.value)
    assert server.submitted == []
