"""Resource-fee and instruction headroom tests on a fake RPC server — no network."""
import math
from types import SimpleNamespace

import pytest
from stellar_sdk import (
    Account,
    FeeBumpTransactionEnvelope,
    Keypair,
    Network,
    SorobanDataBuilder,
    SorobanServer,
    StrKey,
    TransactionBuilder,
    TransactionEnvelope,
    scval,
    xdr,
)
from stellar_sdk.soroban_rpc import (
    GetTransactionStatus,
    SendTransactionStatus,
    SimulateTransactionResponse,
)
from stellar_sdk.xdr import (
    ConfigSettingContractComputeV0,
    ConfigSettingEntry,
    ConfigSettingID,
    Int64,
    LedgerEntryData,
    LedgerEntryType,
    Uint32,
)

from aquarius import AquariusClient, AquariusError, FeeBump, TxTimeoutError, UserRejectedError
from aquarius.submit import SubmitEngine, with_resource_fee_headroom

PASSPHRASE = Network.TESTNET_NETWORK_PASSPHRASE
KEYPAIR = Keypair.random()
CONTRACT = StrKey.encode_contract(bytes([1]) * 32)
BASE_FEE = 100
RESOURCE_FEE = 105_273  # a production swap's declared fee (with 15% headroom), 2026-09-25
# A production swap that failed on-chain with RESOURCE_LIMIT_EXCEEDED, 2026-09-25:
# 5_546_000 instructions declared from simulation, 5_546_342 used.
INSTRUCTIONS = 5_546_000
# Mainnet CONFIG_SETTING_CONTRACT_COMPUTE_V0, 2026-09-25.
TX_MAX_INSTRUCTIONS = 400_000_000
FEE_RATE_PER_INSTRUCTIONS_INCREMENT = 7


def transaction_data(resource_fee: int, instructions: int = 0) -> str:
    return (
        SorobanDataBuilder()
        .set_resource_fee(resource_fee)
        .set_resources(instructions, 0, 0)
        .build()
        .to_xdr()
    )


def compute_fee(instructions: int) -> int:
    """The network's non-refundable fee for declared instructions."""
    return -(-instructions * FEE_RATE_PER_INSTRUCTIONS_INCREMENT // 10_000)


def simulated_with(instructions: int, resource_fee: int = RESOURCE_FEE) -> dict:
    return {**SUCCESS, "transactionData": transaction_data(resource_fee, instructions)}


SUCCESS = {
    "latestLedger": 1,
    "transactionData": transaction_data(RESOURCE_FEE),
    "minResourceFee": RESOURCE_FEE,
    "results": [{"auth": [], "xdr": scval.to_void().to_xdr()}],
}


def restore_needed(restore_fee: int) -> dict:
    return {
        **SUCCESS,
        "restorePreamble": {
            "transactionData": transaction_data(1),  # differs: min_resource_fee must win
            "minResourceFee": restore_fee,
        },
    }


class FakeServer:
    """Scripted simulations; submissions are recorded and confirm at once.
    Assembly is the stellar-sdk's own prepare_transaction."""

    def __init__(self, simulations, tx_max_instructions=TX_MAX_INSTRUCTIONS):
        self.simulations = list(simulations)
        self.submitted = []
        self.tx_max_instructions = tx_max_instructions
        self.config_reads = 0

    def load_account(self, account_id: str) -> Account:
        return Account(account_id, 100)

    def simulate_transaction(self, tx, *, auth_mode=None):
        return SimulateTransactionResponse.model_validate(self.simulations.pop(0))

    def get_ledger_entries(self, keys):
        self.config_reads += 1
        compute = ConfigSettingContractComputeV0(
            ledger_max_instructions=Int64(580_000_000),
            tx_max_instructions=Int64(self.tx_max_instructions),
            fee_rate_per_instructions_increment=Int64(FEE_RATE_PER_INSTRUCTIONS_INCREMENT),
            tx_memory_limit=Uint32(41_943_040),
        )
        entry = LedgerEntryData(
            type=LedgerEntryType.CONFIG_SETTING,
            config_setting=ConfigSettingEntry(
                config_setting_id=ConfigSettingID.CONFIG_SETTING_CONTRACT_COMPUTE_V0,
                contract_compute=compute,
            ),
        )
        return SimpleNamespace(entries=[SimpleNamespace(xdr=entry.to_xdr())], latest_ledger=1)

    def prepare_transaction(self, tx, simulation):
        return SorobanServer.prepare_transaction(self, tx, simulation)

    def send_transaction(self, envelope):
        self.submitted.append(envelope)
        return SimpleNamespace(status=SendTransactionStatus.PENDING, hash=envelope.hash_hex())

    def poll_transaction(self, tx_hash, max_attempts, sleep_strategy):
        self.polled = tx_hash
        return SimpleNamespace(
            status=GetTransactionStatus.SUCCESS, transaction_hash=tx_hash,
            envelope_xdr=self.submitted[-1].to_xdr(), result_meta_xdr=None, ledger=None
        )


def invoke(builder):
    return builder.append_invoke_contract_function_op(CONTRACT, "swap", [])


def prepare_with(headroom=None, simulations=(SUCCESS,), server=None, **kwargs):
    server = server or FakeServer(simulations)
    if headroom is not None:
        kwargs["resource_fee_headroom"] = headroom
    engine = SubmitEngine(server, PASSPHRASE, base_fee=BASE_FEE, **kwargs)
    return engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR), server


def resource_fee_of(tx) -> int:
    return tx.transaction.soroban_data.resource_fee.int64


def instructions_of(tx) -> int:
    return tx.transaction.soroban_data.resources.instructions.uint32


def test_default_headroom_raises_resource_and_total_fee_by_half():
    tx, _ = prepare_with()
    extra = math.ceil(RESOURCE_FEE * 0.5)  # 52_637
    assert resource_fee_of(tx) == RESOURCE_FEE + extra
    assert tx.transaction.fee == BASE_FEE + RESOURCE_FEE + extra  # inclusion fee unchanged


def test_custom_headroom_is_applied():
    tx, _ = prepare_with(0.3)
    extra = math.ceil(RESOURCE_FEE * 0.3)  # 31_582
    assert resource_fee_of(tx) == RESOURCE_FEE + extra
    assert tx.transaction.fee == BASE_FEE + RESOURCE_FEE + extra


def test_zero_headroom_keeps_the_simulated_resource_fee():
    tx, _ = prepare_with(0)
    assert resource_fee_of(tx) == RESOURCE_FEE
    assert tx.transaction.fee == BASE_FEE + RESOURCE_FEE


def test_client_passes_resource_fee_headroom_to_the_engine():
    client = AquariusClient(network="testnet", resource_fee_headroom=0.25)
    assert client.engine.resource_fee_headroom == 0.25
    assert AquariusClient(network="testnet").engine.resource_fee_headroom == 0.5
    none = AquariusClient(network="testnet", resource_fee_headroom=None)
    assert none.engine.resource_fee_headroom == 0.5
    assert SubmitEngine(FakeServer([]), PASSPHRASE, base_fee=100).resource_fee_headroom == 0.5


@pytest.mark.parametrize("invalid", [-0.1, math.nan, math.inf, 10**400, "0.5", True])
def test_invalid_headroom_is_rejected(invalid):
    with pytest.raises(AquariusError, match="resource_fee_headroom"):
        SubmitEngine(FakeServer([]), PASSPHRASE, base_fee=100, resource_fee_headroom=invalid)
    with pytest.raises(AquariusError, match="resource_fee_headroom"):
        AquariusClient(network="testnet", resource_fee_headroom=invalid)


def test_restore_transaction_gets_the_same_headroom_on_its_minimum_resource_fee():
    restore_fee = 20_001
    tx, server = prepare_with(simulations=(restore_needed(restore_fee), SUCCESS))

    assert len(server.submitted) == 1
    restore = server.submitted[0]
    assert restore.transaction.operations[0].__class__.__name__ == "RestoreFootprint"
    extra = math.ceil(restore_fee * 0.5)  # 10_001
    assert resource_fee_of(restore) == restore_fee + extra
    assert restore.transaction.fee == BASE_FEE + restore_fee + extra
    KEYPAIR.verify(restore.hash(), restore.signatures[0].signature)  # signed final fee

    assert resource_fee_of(tx) == RESOURCE_FEE + math.ceil(RESOURCE_FEE * 0.5)


def test_signed_envelope_carries_the_raised_fee():
    tx, _ = prepare_with()
    fee, resource_fee = tx.transaction.fee, resource_fee_of(tx)
    server = FakeServer([])
    SubmitEngine(server, PASSPHRASE, base_fee=BASE_FEE).sign_and_submit(tx, KEYPAIR)
    signed = server.submitted[0]
    assert signed.transaction.fee == fee
    assert resource_fee_of(signed) == resource_fee
    KEYPAIR.verify(signed.hash(), signed.signatures[0].signature)


def test_headroom_is_capped_so_the_total_fee_fits_in_uint32():
    bare, _ = prepare_with(0)
    raised = with_resource_fee_headroom(bare, 1e12)
    assert raised.transaction.fee == 4_294_967_295
    assert resource_fee_of(raised) == 4_294_967_295 - BASE_FEE
    raised.to_xdr()  # still encodes


def test_minimum_fee_at_the_limit_still_encodes():
    fee = 4_294_967_295 - BASE_FEE
    result = {**simulated_with(INSTRUCTIONS, fee), "minResourceFee": fee}
    tx, _ = prepare_with(simulations=(result,))
    assert tx.transaction.fee == 4_294_967_295
    assert resource_fee_of(tx) == fee
    tx.to_xdr()


LARGE_FEE = 6_000_000_000
BUMP_LIMIT = 10_000_000_000


def oversized(fee=LARGE_FEE):
    return {**simulated_with(INSTRUCTIONS, fee), "minResourceFee": fee}


def bump_engine(server, limit=BUMP_LIMIT, *, fee_source=None, passphrase=PASSPHRASE, **kwargs):
    return SubmitEngine(
        server, passphrase, base_fee=BASE_FEE,
        fee_bump=FeeBump(max_fee=limit, fee_source=fee_source), **kwargs,
    )


def test_fee_bump_preserves_resources_and_authorization_and_signs_both_envelopes():
    server = FakeServer([oversized()])
    engine = bump_engine(server)
    tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    expected_ops = engine._operation_xdr(tx)
    assert tx.transaction.fee == 0
    expected = LARGE_FEE + compute_fee(instructions_of(tx)) - compute_fee(INSTRUCTIONS)
    assert resource_fee_of(tx) == expected + math.ceil(expected * 0.5)
    engine.sign_and_submit(tx, KEYPAIR)
    outer, = server.submitted
    assert isinstance(outer, FeeBumpTransactionEnvelope)
    outer = FeeBumpTransactionEnvelope.from_xdr(outer.to_xdr(), PASSPHRASE)
    inner = outer.transaction.inner_transaction_envelope
    assert inner.transaction.fee == 0
    assert outer.transaction.fee == resource_fee_of(tx) + 2 * BASE_FEE
    assert outer.transaction.fee_source.account_id == KEYPAIR.public_key
    assert engine._operation_xdr(inner) == expected_ops
    assert inner.hash() == tx.hash()
    for envelope in (outer, inner):
        KEYPAIR.verify(envelope.hash(), envelope.signatures[0].signature)


def test_fee_bump_budget_clamps_only_optional_headroom():
    fee = 4_000_000_000
    engine = bump_engine(FakeServer([oversized(fee)]), 5_000_000_000)
    tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    assert tx.transaction.fee == 0
    assert resource_fee_of(tx) == 5_000_000_000 - 2 * BASE_FEE
    server = FakeServer([oversized()])
    engine = bump_engine(server, LARGE_FEE + 2 * BASE_FEE - 1)
    with pytest.raises(AquariusError, match="max_fee"):
        engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    assert not server.submitted


def test_sponsorship_never_falls_back_to_an_ordinary_fee():
    server = FakeServer([oversized(4_294_967_295 - BASE_FEE)])
    engine = bump_engine(server, 4_294_967_296)
    with pytest.raises(AquariusError, match="max_fee"):
        engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    assert not server.submitted


def test_fee_bump_exact_budget_disables_optional_instruction_and_fee_headroom():
    server = FakeServer([simulated_with(INSTRUCTIONS)])
    engine = bump_engine(server, RESOURCE_FEE + 2 * BASE_FEE)
    tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    assert tx.transaction.fee == 0
    assert instructions_of(tx) == INSTRUCTIONS
    assert resource_fee_of(tx) == RESOURCE_FEE
    assert engine.submission_fee(tx) == RESOURCE_FEE + 2 * BASE_FEE


def test_unsigned_builds_stay_ordinary_and_cannot_pay_for_a_restore():
    server = FakeServer([SUCCESS, oversized(), restore_needed(LARGE_FEE)])
    engine = bump_engine(server)
    assert engine.prepare(KEYPAIR.public_key, invoke).transaction.fee > 0
    with pytest.raises(AquariusError, match="required transaction fee"):
        engine.prepare(KEYPAIR.public_key, invoke)
    with pytest.raises(AquariusError, match="archived"):
        engine.prepare(KEYPAIR.public_key, invoke)
    assert not server.submitted


@pytest.mark.parametrize("fee_bump", [None, FeeBump(BUMP_LIMIT)])
def test_read_and_unsigned_quote_do_not_submit_archive_restores(fee_bump):
    client = AquariusClient(network="testnet", signer=KEYPAIR, fee_bump=fee_bump)
    server = FakeServer([restore_needed(123), restore_needed(123)])
    client.engine.server = server
    assert client._read_contract(CONTRACT, "balance", []) == scval.to_void()
    client._swap_append = lambda quote: invoke
    with pytest.raises(AquariusError, match="archived"):
        client._build_unsigned(None)
    assert not server.submitted


@pytest.mark.parametrize("fee_bump", [None, FeeBump(BUMP_LIMIT)])
@pytest.mark.parametrize("minimum,data", [(1, 200), (200, 1), (-1, 200), (200, -1)])
def test_resource_budget_uses_higher_simulation_value_and_rejects_negatives(
    fee_bump, minimum, data,
):
    simulation = {**simulated_with(0, data), "minResourceFee": minimum}
    server = FakeServer([simulation])
    engine = SubmitEngine(server, PASSPHRASE, BASE_FEE, fee_bump=fee_bump, resource_fee_headroom=0)
    if min(minimum, data) < 0:
        with pytest.raises(AquariusError, match="Negative"):
            engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    else:
        tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
        assert resource_fee_of(tx) == max(minimum, data)
        assert engine.submission_fee(tx) == max(minimum, data) + (2 if fee_bump else 1) * BASE_FEE
    assert not server.submitted


def test_fee_bump_checks_network_and_account_before_either_signature():
    server = FakeServer([oversized()])
    engine = bump_engine(server)
    inner = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    with pytest.raises(AquariusError, match="account"):
        engine.sign_and_submit(inner, Keypair.random())
    with pytest.raises(AquariusError, match="network"):
        bump_engine(server, passphrase=Network.PUBLIC_NETWORK_PASSPHRASE).sign_and_submit(inner, KEYPAIR)
    assert not inner.signatures and not server.submitted


def test_fee_bump_validates_options_and_signing_capability():
    for signer in (object(), KEYPAIR.public_key, Keypair.from_public_key(KEYPAIR.public_key)):
        with pytest.raises(AquariusError, match="Keypair"):
            AquariusClient(network="testnet", signer=signer, fee_bump=FeeBump(BUMP_LIMIT))
        with pytest.raises(AquariusError, match="Keypair"):
            FeeBump(BUMP_LIMIT, signer)
    for limit in (True, 0, -1, float(BUMP_LIMIT), (1 << 50) + 1):
        with pytest.raises(AquariusError, match="max_fee"):
            bump_engine(FakeServer([]), limit)
    for base_fee in (True, 99, 2**32, 100.5):
        with pytest.raises(AquariusError, match="base_fee"):
            AquariusClient(base_fee=base_fee, fee_bump=FeeBump(BUMP_LIMIT))
    with pytest.raises(AquariusError, match="FeeBump"):
        AquariusClient(fee_bump=BUMP_LIMIT)
    assert AquariusClient(fee_bump=FeeBump(1 << 50)).engine.fee_bump.max_fee == 1 << 50
    assert AquariusClient().engine.fee_bump is None


def test_restore_and_invocation_are_sponsored_and_capped_per_envelope():
    server = FakeServer([restore_needed(LARGE_FEE), SUCCESS])
    sponsor = Keypair.random()
    engine = bump_engine(server, LARGE_FEE + 2 * BASE_FEE, fee_source=sponsor, resource_fee_headroom=0)
    tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    engine.sign_and_submit(tx, KEYPAIR)
    restore, invocation = server.submitted
    assert restore.transaction.fee == LARGE_FEE + 2 * BASE_FEE
    assert invocation.transaction.fee == RESOURCE_FEE + 2 * BASE_FEE
    for outer in server.submitted:
        inner = outer.transaction.inner_transaction_envelope
        assert inner.transaction.fee == 0
        assert outer.transaction.fee_source.account_id == sponsor.public_key
        sponsor.verify(outer.hash(), outer.signatures[0].signature)
        KEYPAIR.verify(inner.hash(), inner.signatures[0].signature)


class Wallet:
    def __init__(self, keypair, passphrase=PASSPHRASE):
        self.keypair = keypair
        self.public_key = keypair.public_key
        self.passphrase = passphrase
        self.calls = []
        self.edit = lambda tx: None

    def sign(self, wire):
        self.calls.append(wire)
        tx = TransactionBuilder.from_xdr(wire, self.passphrase)
        self.edit(tx)
        tx.sign(self.keypair)
        return tx.to_xdr()


@pytest.mark.parametrize("network", ["testnet", "mainnet"])
@pytest.mark.parametrize("sponsored", [True, False])
def test_wallet_sponsorship_for_a_small_fee_on_both_networks(network, sponsored):
    phrase = Network.PUBLIC_NETWORK_PASSPHRASE if network == "mainnet" else PASSPHRASE
    source = Wallet(KEYPAIR, phrase)
    payer = Wallet(Keypair.random(), phrase) if sponsored else source
    client = AquariusClient(
        network=network, signer=source,
        fee_bump=FeeBump(1_000_000, payer if sponsored else None),
    )
    server = FakeServer([SUCCESS])
    client.engine.server = server
    tx = client.engine.prepare(source.public_key, invoke, source)
    receipt = client.engine.sign_and_submit(tx, source)
    outer, = server.submitted
    inner = outer.transaction.inner_transaction_envelope
    assert outer.transaction.fee_source.account_id == payer.public_key
    assert outer.network_passphrase == inner.network_passphrase == phrase
    assert inner.transaction.source.account_id == source.public_key
    assert inner.transaction.fee == 0
    assert not tx.signatures
    assert inner.hash() == tx.hash()
    assert receipt.tx_hash == server.polled == outer.hash_hex()
    assert receipt.tx_hash != tx.hash_hex()
    assert len(source.calls) == (1 if sponsored else 2)
    payer.keypair.verify(outer.hash(), outer.signatures[0].signature)
    source.keypair.verify(inner.hash(), inner.signatures[0].signature)


def test_sponsorship_covers_classic_operation_and_rejects_over_budget_before_signing():
    source, payer = Wallet(KEYPAIR), Wallet(Keypair.random())
    server = FakeServer([])
    engine = bump_engine(server, 2 * BASE_FEE, fee_source=payer)
    tx = engine.build_transaction(source.public_key, lambda b: b.append_manage_data_op("key", "value"))
    with pytest.raises(AquariusError, match="max_fee"):
        bump_engine(server, 2 * BASE_FEE - 1, fee_source=payer).sign_and_submit(tx, source)
    assert not source.calls and not payer.calls and not server.submitted
    engine.sign_and_submit(tx, source)
    outer, = server.submitted
    assert outer.transaction.fee == 2 * BASE_FEE
    assert outer.transaction.inner_transaction_envelope.hash() == tx.hash()


@pytest.mark.parametrize("change", ["inner", "outer", "inner_signature", "account",
                                     "empty", "wrong_type", "rejection"])
def test_wallet_must_return_the_same_transaction_with_signatures(change):
    server = FakeServer([SUCCESS])
    source, payer = Wallet(KEYPAIR), Wallet(Keypair.random())
    engine = bump_engine(server, fee_source=payer)
    tx = engine.prepare(source.public_key, invoke, source)
    if change == "inner":
        source.edit = lambda tx: setattr(tx.transaction, "sequence", 99)
    elif change == "outer":
        payer.edit = lambda outer: setattr(outer.transaction, "fee", 1)
    elif change == "inner_signature":
        payer.edit = lambda outer: outer.transaction.inner_transaction_envelope.signatures.clear()
    elif change == "account":
        source.edit = lambda tx: setattr(payer, "public_key", KEYPAIR.public_key)
    elif change == "empty":
        payer.sign = lambda wire: wire
    elif change == "wrong_type":
        payer.sign = lambda wire: tx.to_xdr()
    elif change == "rejection":
        def decline(tx):
            raise RuntimeError("cancelled_by_user")
        payer.edit = decline

    with pytest.raises(UserRejectedError if change == "rejection" else AquariusError):
        engine.sign_and_submit(tx, source)
    if change in ("inner", "account"):
        assert not payer.calls
    assert not server.submitted and not tx.signatures


@pytest.mark.parametrize("outcome", ["lost", "timeout", "wrong_hash", "wrong_confirmation", "wrong_outer"])
def test_ambiguous_submission_keeps_the_outer_hash_and_never_resigns(outcome, monkeypatch):
    monkeypatch.setattr("aquarius.submit._RETRY_DELAYS_S", ())
    server = FakeServer([SUCCESS])
    source = Wallet(KEYPAIR)
    engine = bump_engine(server)
    tx = engine.prepare(source.public_key, invoke, source)
    send = server.send_transaction

    def submit(outer):
        response = send(outer)
        if outcome == "lost":
            raise RuntimeError("RPC connection lost")
        if outcome == "wrong_hash":
            response.hash = tx.hash_hex()
        return response

    server.send_transaction = submit
    if outcome == "timeout":
        server.poll_transaction = lambda *a, **k: SimpleNamespace(status=GetTransactionStatus.NOT_FOUND)
    if outcome == "wrong_outer":
        def wrong_outer(tx_hash, **kwargs):
            other = FeeBumpTransactionEnvelope.from_xdr(server.submitted[-1].to_xdr(), PASSPHRASE)
            other.transaction.fee += 1
            return SimpleNamespace(status=GetTransactionStatus.SUCCESS, transaction_hash=tx_hash,
                                   envelope_xdr=other.to_xdr())
        server.poll_transaction = wrong_outer
    if outcome == "wrong_confirmation":
        server.poll_transaction = lambda *a, **k: SimpleNamespace(
            status=GetTransactionStatus.SUCCESS, transaction_hash=tx.hash_hex(),
        )
    with pytest.raises(TxTimeoutError if outcome == "timeout" else AquariusError) as error:
        engine.sign_and_submit(tx, source)
    outer, = server.submitted
    assert error.value.tx_hash == outer.hash_hex()
    assert len(source.calls) == 2


@pytest.mark.parametrize("matching_inner", [True, False])
def test_fee_bump_rebuilds_both_signatures_on_inner_bad_sequence(matching_inner):
    server = FakeServer([oversized()])
    engine = bump_engine(server)
    engine._bad_seq_delays_s = (0,)
    tx = engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    server.load_account = lambda account_id: Account(account_id, 125)
    bad_seq = xdr.TransactionResult(
        xdr.Int64(0), xdr.TransactionResultResult(
            xdr.TransactionResultCode.txFEE_BUMP_INNER_FAILED,
            inner_result_pair=xdr.InnerTransactionResultPair(
                xdr.Hash(tx.hash() if matching_inner else bytes(32)), xdr.InnerTransactionResult(
                    xdr.Int64(0), xdr.InnerTransactionResultResult(
                        xdr.TransactionResultCode.txBAD_SEQ
                    ), xdr.InnerTransactionResultExt(0),
                ),
            ),
        ), xdr.TransactionResultExt(0),
    )
    attempts = []

    def send(outer):
        server.submitted.append(outer)
        attempts.append(outer.to_xdr())
        if len(attempts) == 1:
            return SimpleNamespace(status=SendTransactionStatus.ERROR,
                                   error_result_xdr=bad_seq.to_xdr(), hash=outer.hash_hex())
        return SimpleNamespace(status=SendTransactionStatus.PENDING, hash=outer.hash_hex())

    server.send_transaction = send
    if not matching_inner:
        with pytest.raises(AquariusError, match="txFEE_BUMP_INNER_FAILED") as error:
            engine.sign_and_submit(tx, KEYPAIR)
        assert len(attempts) == 1
        assert error.value.tx_hash == FeeBumpTransactionEnvelope.from_xdr(attempts[0], PASSPHRASE).hash_hex()
        return
    receipt = engine.sign_and_submit(tx, KEYPAIR)
    assert len(attempts) == 2
    for wire, seq in zip(attempts, (101, 126)):
        outer = FeeBumpTransactionEnvelope.from_xdr(wire, PASSPHRASE)
        inner = outer.transaction.inner_transaction_envelope
        assert inner.transaction.sequence == seq
        for envelope in (outer, inner):
            KEYPAIR.verify(envelope.hash(), envelope.signatures[0].signature)
    assert receipt.tx_hash == outer.hash_hex()


@pytest.mark.parametrize("reject", [False, True])
def test_poll_timeout_reuses_signed_outer_and_never_rebuilds_after_bad_seq(reject, monkeypatch):
    monkeypatch.setattr("aquarius.submit._RETRY_DELAYS_S", (0,))
    server = FakeServer([SUCCESS])
    source, payer = Wallet(KEYPAIR), Wallet(Keypair.random())
    engine = bump_engine(server, fee_source=payer)
    tx = engine.prepare(source.public_key, invoke, source)
    send, poll = server.send_transaction, server.poll_transaction

    def submit(outer):
        response = send(outer)
        if len(server.submitted) > 1 and reject:
            response.status = SendTransactionStatus.ERROR
            response.error_result_xdr = xdr.TransactionResult(
                xdr.Int64(0), xdr.TransactionResultResult(xdr.TransactionResultCode.txBAD_SEQ),
                xdr.TransactionResultExt(0),
            ).to_xdr()
        return response

    def confirm(*args, **kwargs):
        if len(server.submitted) == 1:
            return SimpleNamespace(status=GetTransactionStatus.NOT_FOUND)
        return poll(*args, **kwargs)

    server.send_transaction, server.poll_transaction = submit, confirm
    if reject:
        with pytest.raises(TxTimeoutError) as error:
            engine.sign_and_submit(tx, source)
        outcome = error.value
    else:
        outcome = engine.sign_and_submit(tx, source)
    original, repeated = server.submitted
    assert original.to_xdr() == repeated.to_xdr()
    assert len(source.calls) == len(payer.calls) == 1
    assert outcome.tx_hash == original.hash_hex()


@pytest.mark.parametrize("headroom", [0, 0.5])
@pytest.mark.parametrize("restore", [False, True])
def test_minimum_fee_over_the_limit_fails_before_submission(headroom, restore):
    fee = 4_294_967_295 - BASE_FEE + 1
    result = restore_needed(fee) if restore else {
        **simulated_with(INSTRUCTIONS, fee), "minResourceFee": fee,
    }
    server = FakeServer([result, SUCCESS])
    with pytest.raises(AquariusError, match="required transaction fee .* exceeds"):
        prepare_with(headroom, server=server)
    assert not server.submitted


def test_default_instruction_headroom_raises_instructions_by_a_quarter():
    tx, server = prepare_with(0, simulations=(simulated_with(INSTRUCTIONS),))
    declared = INSTRUCTIONS + math.ceil(INSTRUCTIONS * 0.25)  # 6_932_500
    extra_fee = compute_fee(declared) - compute_fee(INSTRUCTIONS)  # 970
    assert instructions_of(tx) == declared
    assert resource_fee_of(tx) == RESOURCE_FEE + extra_fee
    assert tx.transaction.fee == BASE_FEE + RESOURCE_FEE + extra_fee
    assert server.config_reads == 1


def test_custom_instruction_headroom_is_applied_before_the_fee_headroom():
    tx, _ = prepare_with(simulations=(simulated_with(INSTRUCTIONS),), instruction_headroom=0.1)
    declared = INSTRUCTIONS + math.ceil(INSTRUCTIONS * 0.1)
    raised_fee = RESOURCE_FEE + compute_fee(declared) - compute_fee(INSTRUCTIONS)
    assert instructions_of(tx) == declared
    assert resource_fee_of(tx) == raised_fee + math.ceil(raised_fee * 0.5)


def test_zero_instruction_headroom_keeps_the_simulated_instructions():
    tx, server = prepare_with(
        0, simulations=(simulated_with(INSTRUCTIONS),), instruction_headroom=0
    )
    assert instructions_of(tx) == INSTRUCTIONS
    assert resource_fee_of(tx) == RESOURCE_FEE
    assert server.config_reads == 0


def test_client_passes_instruction_headroom_to_the_engine():
    client = AquariusClient(network="testnet", instruction_headroom=0.5)
    assert client.engine.instruction_headroom == 0.5
    assert AquariusClient(network="testnet").engine.instruction_headroom == 0.25
    assert SubmitEngine(FakeServer([]), PASSPHRASE, base_fee=100).instruction_headroom == 0.25


@pytest.mark.parametrize("invalid", [-0.1, math.nan, math.inf, 10**400, "0.25", True])
def test_invalid_instruction_headroom_is_rejected(invalid):
    with pytest.raises(AquariusError, match="instruction_headroom"):
        SubmitEngine(FakeServer([]), PASSPHRASE, base_fee=100, instruction_headroom=invalid)
    with pytest.raises(AquariusError, match="instruction_headroom"):
        AquariusClient(network="testnet", instruction_headroom=invalid)


def test_instruction_headroom_is_capped_at_the_network_limit():
    simulated = 350_000_000
    tx, _ = prepare_with(0, simulations=(simulated_with(simulated),))
    assert instructions_of(tx) == TX_MAX_INSTRUCTIONS
    assert resource_fee_of(tx) == (
        RESOURCE_FEE + compute_fee(TX_MAX_INSTRUCTIONS) - compute_fee(simulated)
    )


def test_raised_resource_fee_covers_the_network_fee_for_the_raised_instructions():
    # The simulated fee is the non-refundable part (compute plus everything
    # else) plus the refundable part; only compute depends on instructions.
    other_non_refundable, refundable = 40_000, 60_000
    for simulated in (1, 9_999, INSTRUCTIONS, 123_456_789):
        simulated_fee = other_non_refundable + compute_fee(simulated) + refundable
        tx, _ = prepare_with(0, simulations=(simulated_with(simulated, simulated_fee),))
        network_fee = other_non_refundable + compute_fee(instructions_of(tx)) + refundable
        assert instructions_of(tx) > simulated
        assert resource_fee_of(tx) >= network_fee


def test_network_compute_is_read_once_per_engine():
    server = FakeServer([simulated_with(INSTRUCTIONS)] * 2)
    engine = SubmitEngine(server, PASSPHRASE, base_fee=BASE_FEE)
    engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    engine.prepare(KEYPAIR.public_key, invoke, KEYPAIR)
    assert server.config_reads == 1


def test_signed_envelopes_and_unsigned_xdr_carry_the_raised_instructions():
    tx, _ = prepare_with(simulations=(simulated_with(INSTRUCTIONS),))
    declared = instructions_of(tx)
    assert declared == INSTRUCTIONS + math.ceil(INSTRUCTIONS * 0.25)
    unsigned = TransactionEnvelope.from_xdr(tx.to_xdr(), PASSPHRASE)
    assert instructions_of(unsigned) == declared

    class Wallet:
        public_key = KEYPAIR.public_key

        def sign(self, tx_xdr):
            self.seen = TransactionEnvelope.from_xdr(tx_xdr, PASSPHRASE)
            self.seen.sign(KEYPAIR)
            return self.seen.to_xdr()

    wallet = Wallet()
    for signer in (KEYPAIR, wallet):
        server = FakeServer([])
        SubmitEngine(server, PASSPHRASE, base_fee=BASE_FEE).sign_and_submit(
            TransactionEnvelope.from_xdr(tx.to_xdr(), PASSPHRASE), signer
        )
        signed = server.submitted[0]
        assert instructions_of(signed) == declared
        assert resource_fee_of(signed) == resource_fee_of(tx)
        KEYPAIR.verify(signed.hash(), signed.signatures[0].signature)
    assert instructions_of(wallet.seen) == declared
