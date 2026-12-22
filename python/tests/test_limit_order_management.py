from __future__ import annotations

import hashlib
from types import SimpleNamespace
from unittest.mock import Mock

import pytest
from stellar_sdk import Account, Address, Keypair, Network, StrKey, scval, xdr
from stellar_sdk.auth import authorize_entry

from aquarius import (
    AquariusClient,
    AquariusError,
    Asset,
    FeeBump,
    LimitOrderConfig,
    parse_limit_order_record,
    route_scval_from_swap_chain,
    validate_fill_receipt,
)


def contract(seed: int) -> str:
    return StrKey.encode_contract(bytes([seed]) * 32)


SETTLEMENT = contract(1)
SELL_TOKEN = contract(2)
BUY_TOKEN = contract(3)
NETWORK = Network.TESTNET_NETWORK_PASSPHRASE
XLM_TOKEN = Asset.native().contract_id(NETWORK)


def order_scval(maker: str, placement_mode: str = "Detached") -> xdr.SCVal:
    return scval.to_struct(
        {
            "version": scval.to_uint32(1),
            "placement_mode": scval.to_vec([scval.to_symbol(placement_mode)]),
            "salt": scval.to_bytes(bytes(range(32))),
            "maker": scval.to_address(maker),
            "sell_token": scval.to_address(SELL_TOKEN),
            "sell_amount": scval.to_uint128(1_000),
            "buy_token": scval.to_address(BUY_TOKEN),
            "min_buy_amount": scval.to_uint128(900),
            "valid_after_ledger": scval.to_uint32(100),
            "expires_at_ledger": scval.to_uint32(200),
            "executor_reward_xlm": scval.to_uint128(5_000_000),
        }
    )


def authorization_invocation(order: xdr.SCVal, maker: str) -> xdr.SorobanAuthorizedInvocation:
    maker_value = scval.to_address(maker)
    settlement_value = scval.to_address(SETTLEMENT)

    def contract_call(contract_id, function_name, args, sub_invocations=None):
        return xdr.SorobanAuthorizedInvocation(
            function=xdr.SorobanAuthorizedFunction(
                type=xdr.SorobanAuthorizedFunctionType.SOROBAN_AUTHORIZED_FUNCTION_TYPE_CONTRACT_FN,
                contract_fn=xdr.InvokeContractArgs(
                    contract_address=Address(contract_id).to_xdr_sc_address(),
                    function_name=xdr.SCSymbol(function_name.encode()),
                    args=args,
                ),
            ),
            sub_invocations=sub_invocations or [],
        )

    return contract_call(
        SETTLEMENT,
        "fill",
        [order],
        [
            contract_call(
                SELL_TOKEN,
                "transfer",
                [maker_value, settlement_value, scval.to_int128(1_000)],
            ),
            contract_call(
                XLM_TOKEN,
                "transfer",
                [maker_value, settlement_value, scval.to_int128(5_000_000)],
            ),
        ],
    )


def detached_payload() -> tuple[dict, Keypair]:
    maker = Keypair.random()
    order = order_scval(maker.public_key)
    unsigned = xdr.SorobanAuthorizationEntry(
        credentials=xdr.SorobanCredentials(
            type=xdr.SorobanCredentialsType.SOROBAN_CREDENTIALS_ADDRESS_V2,
            address_v2=xdr.SorobanAddressCredentials(
                address=Address(maker.public_key).to_xdr_sc_address(),
                nonce=xdr.Int64(42),
                signature_expiration_ledger=xdr.Uint32(200),
                signature=xdr.SCVal(type=xdr.SCValType.SCV_VOID),
            ),
        ),
        root_invocation=authorization_invocation(order, maker.public_key),
    )
    signed = authorize_entry(unsigned, maker, 200, NETWORK)
    order_id = hashlib.sha256(order.to_xdr_bytes()).hexdigest()
    return (
        {
            "order_id": order_id,
            "status": "OPEN",
            "version": 1,
            "placement_mode": "DETACHED",
            "network_id": Network(NETWORK).network_id().hex(),
            "settlement_address": SETTLEMENT,
            "salt": bytes(range(32)).hex(),
            "maker": maker.public_key,
            "sell_token": SELL_TOKEN,
            "sell_amount": "1000",
            "buy_token": BUY_TOKEN,
            "min_buy_amount": "900",
            "valid_after_ledger": 100,
            "expires_at_ledger": 200,
            "executor_reward_xlm": "5000000",
            "order_xdr": order.to_xdr(),
            "authorization_xdr": signed.to_xdr(),
        },
        maker,
    )


def route_xdr() -> str:
    return scval.to_vec(
        [
            scval.to_vec(
                [
                    scval.to_vec(
                        [scval.to_address(SELL_TOKEN), scval.to_address(BUY_TOKEN)]
                    ),
                    scval.to_bytes(bytes([5]) * 32),
                    scval.to_address(BUY_TOKEN),
                ]
            )
        ]
    ).to_xdr()


def fill_receipt(order_id: str, reward_to: str, maker_delta: int = 950) -> xdr.SCVal:
    return scval.to_struct(
        {
            "order_id": scval.to_bytes(bytes.fromhex(order_id)),
            "router_output": scval.to_uint128(950),
            "maker_buy_delta_before_reward": scval.to_uint128(maker_delta),
            "reward_xlm": scval.to_uint128(5_000_000),
            "reward_to": scval.to_address(reward_to),
        }
    )


def test_registry_record_validates_canonical_body_and_detached_auth():
    payload, _ = detached_payload()
    record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
    )

    assert record.order_id == payload["order_id"]
    assert record.order.required_router_min(XLM_TOKEN) == 900
    assert record.authorization is not None

    changed = dict(payload, sell_amount="1001")
    with pytest.raises(AquariusError, match="canonical order XDR"):
        parse_limit_order_record(
            changed,
            network_passphrase=NETWORK,
            settlement_address=SETTLEMENT,
            xlm_token=XLM_TOKEN,
        )


def test_contract_onchain_record_requires_confirmed_placement():
    payload, _ = detached_payload()
    maker = contract(6)
    order = order_scval(maker, "ContractOnChain")
    payload.update(
        {
            "order_id": hashlib.sha256(order.to_xdr_bytes()).hexdigest(),
            "placement_mode": "CONTRACT_ONCHAIN",
            "maker": maker,
            "order_xdr": order.to_xdr(),
            "authorization_xdr": "",
        }
    )
    with pytest.raises(AquariusError, match="placement reference"):
        parse_limit_order_record(
            payload,
            network_passphrase=NETWORK,
            settlement_address=SETTLEMENT,
            xlm_token=XLM_TOKEN,
        )

    payload.update(
        placement_ledger=101,
        placement_transaction_hash="ab" * 32,
    )
    record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
    )
    assert record.authorization is None


def test_client_follows_registry_pages_and_rejects_duplicate_orders():
    payload, _ = detached_payload()
    client = AquariusClient(
        network="testnet",
        limit_orders=LimitOrderConfig(settlement=SETTLEMENT),
    )
    client.api.list_limit_orders = Mock(
        side_effect=[
            {"orders": [payload], "next_cursor": "next"},
            {"orders": [payload], "next_cursor": None},
        ]
    )

    with pytest.raises(AquariusError, match="repeated an order"):
        client.open_limit_orders()
    assert client.api.list_limit_orders.call_count == 2


def test_route_and_fill_receipt_preserve_contract_shape_and_maker_minimum():
    payload, maker = detached_payload()
    record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
    )
    route = scval.to_native(route_scval_from_swap_chain(route_xdr()))
    assert route[0]["pool_index"] == bytes([5]) * 32
    assert [item.address for item in route[0]["pool_tokens"]] == [
        SELL_TOKEN,
        BUY_TOKEN,
    ]

    receipt = validate_fill_receipt(
        record,
        maker.public_key,
        fill_receipt(record.order_id, maker.public_key),
    )
    assert receipt.maker_buy_delta_before_reward == 950
    with pytest.raises(AquariusError, match="maker payout"):
        validate_fill_receipt(
            record,
            maker.public_key,
            fill_receipt(record.order_id, maker.public_key, maker_delta=899),
        )


def test_prepare_fill_attaches_auth_reports_fee_and_submits_through_engine():
    payload, filler = detached_payload()
    client = AquariusClient(
        network="testnet",
        signer=filler,
        limit_orders=LimitOrderConfig(settlement=SETTLEMENT),
        base_fee=1_000,
    )
    record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
        client=client,
    )
    captured = []

    class Builder:
        def append_invoke_contract_function_op(self, **kwargs):
            captured.append(kwargs)
            return self

    client.engine.build_transaction = Mock(
        side_effect=lambda _source, append: append(Builder()) and SimpleNamespace()
    )
    client.server.simulate_transaction = Mock(
        return_value=SimpleNamespace(
            restore_preamble=None,
            error=None,
            results=[
                SimpleNamespace(
                    xdr=fill_receipt(record.order_id, filler.public_key).to_xdr(), auth=[]
                )
            ],
        )
    )
    prepared_tx = SimpleNamespace(
        transaction=SimpleNamespace(fee=1_000_000),
        to_xdr=lambda: "prepared-xdr",
    )
    client.engine._operation_xdr = Mock(return_value=())
    client.engine._assemble = Mock(return_value=prepared_tx)
    client.engine.sign_and_submit = Mock(
        return_value=SimpleNamespace(tx_hash="cd" * 32, return_value=fill_receipt(record.order_id, filler.public_key))
    )

    prepared = record.prepare_fill(route_xdr())
    assert prepared.maximum_fee == 1_000_000
    assert captured[-1]["contract_id"] == SETTLEMENT
    assert captured[-1]["function_name"] == "fill"
    assert captured[-1]["auth"] == [record.authorization]
    result = prepared.execute()
    assert result.tx_hash == "cd" * 32

    for fee in (5_000_000, 5_000_001):
        prepared_tx.transaction.fee = fee
        assert record.prepare_fill(route_xdr()).maximum_fee == fee


def test_record_cancel_requires_the_maker_and_uses_canonical_order():
    payload, maker = detached_payload()
    client = AquariusClient(
        network="testnet",
        signer=maker,
        limit_orders=LimitOrderConfig(settlement=SETTLEMENT),
    )
    record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
        client=client,
    )
    captured = []

    class Builder:
        def append_invoke_contract_function_op(self, **kwargs):
            captured.append(kwargs)
            return self

    client.engine.prepare = Mock(
        side_effect=lambda _source, append, _signer: append(Builder())
        and SimpleNamespace()
    )
    client.engine.sign_and_submit = Mock(
        return_value=SimpleNamespace(tx_hash="ef" * 32)
    )

    assert record.cancel().tx_hash == "ef" * 32
    assert captured[-1]["parameters"] == [record.order.order_scval]

    other = AquariusClient(
        network="testnet",
        signer=Keypair.random(),
        limit_orders=LimitOrderConfig(settlement=SETTLEMENT),
    )
    other_record = parse_limit_order_record(
        payload,
        network_passphrase=NETWORK,
        settlement_address=SETTLEMENT,
        xlm_token=XLM_TOKEN,
        client=other,
    )
    with pytest.raises(AquariusError, match="maker"):
        other_record.cancel()


def prepared_client(*, resource_fee=17, resource_headroom=0, instruction_headroom=0,
                    route_format="legacy", fee_bump=None):
    from stellar_sdk import SorobanDataBuilder
    from stellar_sdk.soroban_rpc import AuthMode
    from aquarius.submit import NetworkCompute

    payload, filler = detached_payload()
    client = AquariusClient(
        network="testnet", signer=filler,
        limit_orders=LimitOrderConfig(settlement=SETTLEMENT, route_format=route_format), base_fee=100,
        resource_fee_headroom=resource_headroom,
        instruction_headroom=instruction_headroom,
        fee_bump=fee_bump,
    )
    record = client._parse_limit_order_record(payload)
    client.server.load_account = Mock(side_effect=lambda source: Account(source, 42))
    client.engine._network_compute = Mock(return_value=NetworkCompute(1_000_000, 1_000_000))
    data = SorobanDataBuilder().set_resources(10_000, 0, 0).set_resource_fee(resource_fee).build()
    simulation = SimpleNamespace(
        restore_preamble=None, error=None, min_resource_fee=resource_fee,
        transaction_data=data.to_xdr(),
        results=[SimpleNamespace(auth=[], xdr=fill_receipt(record.order_id, filler.public_key).to_xdr())],
    )
    client.server.simulate_transaction = Mock(return_value=simulation)
    client.engine.sign_and_submit = Mock()
    return client, record, filler, simulation


def test_fill_enforces_exact_maker_auth_and_applies_headroom():
    from stellar_sdk.soroban_rpc import AuthMode

    client, record, _, simulation = prepared_client(resource_headroom=0.5, instruction_headroom=0.25)
    prepared = record.prepare_fill(route_xdr())
    tx = prepared._transaction
    assert tx.transaction.operations[0].auth[0].to_xdr() == record.authorization.to_xdr()
    assert tx.transaction.soroban_data.resources.instructions.uint32 == 12_500
    assert prepared.maximum_fee == 375_126
    assert client.server.simulate_transaction.call_args.kwargs == {"auth_mode": AuthMode.ENFORCE}
    client.engine.sign_and_submit.assert_not_called()


def test_fill_is_prepared_when_maximum_fee_exceeds_executor_reward():
    client, record, _, _ = prepared_client(resource_fee=4_000_000, resource_headroom=0.5)
    prepared = record.prepare_fill(route_xdr())
    assert prepared.maximum_fee == prepared._transaction.transaction.fee
    assert prepared.maximum_fee > record.order.executor_reward_xlm
    client.engine.sign_and_submit.assert_not_called()


def test_sponsored_fill_reports_the_outer_bid_and_preserves_maker_auth():
    sponsor = Keypair.random()
    budget = 6_000_000_200
    client, record, filler, _ = prepared_client(
        resource_fee=budget - 200, fee_bump=FeeBump(budget, sponsor),
    )
    prepared = record.prepare_fill(route_xdr())
    assert prepared.maximum_fee == budget
    assert prepared._transaction.transaction.fee == 0
    assert prepared._transaction.to_xdr() == prepared.transaction_xdr
    assert not prepared._transaction.signatures
    client.engine.sign_and_submit.assert_not_called()
    outer = client.engine._sign_for_submission(prepared._transaction, filler)
    assert outer.transaction.fee == prepared.maximum_fee
    assert outer.transaction.fee_source.account_id == sponsor.public_key
    inner = outer.transaction.inner_transaction_envelope
    assert inner.hash() == prepared._transaction.hash()
    assert inner.transaction.operations[0].auth[0].to_xdr() == record.authorization.to_xdr()


def test_fill_rejects_rpc_auth_without_submission():
    from aquarius.authorization import authorized_invocation, source_account_entry

    client, record, _, simulation = prepared_client()
    simulation.results[0].auth = [source_account_entry(authorized_invocation(SETTLEMENT, "unexpected", [])).to_xdr()]
    with pytest.raises(AquariusError, match="authorization"):
        record.prepare_fill(route_xdr())
    client.engine.sign_and_submit.assert_not_called()



def test_execute_uses_validated_confirmed_receipt_instead_of_preview():
    client, record, filler, _ = prepared_client()
    prepared = record.prepare_fill(route_xdr())
    client.engine.sign_and_submit.return_value = SimpleNamespace(
        tx_hash="cd" * 32, return_value=fill_receipt(record.order_id, filler.public_key, maker_delta=975)
    )
    assert prepared.execute().receipt.maker_buy_delta_before_reward == 975
    assert prepared.receipt.maker_buy_delta_before_reward == 950
    client.engine.sign_and_submit.return_value.return_value = None
    with pytest.raises(AquariusError, match="receipt"):
        prepared.execute()


def test_detached_auth_and_route_match_shared_wire_vectors():
    import json
    from pathlib import Path

    vectors = json.loads((Path(__file__).resolve().parents[2] / "testdata/limit_order_vectors.json").read_text())
    order = order_scval("GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF")
    entry = xdr.SorobanAuthorizationEntry.from_xdr(vectors["detached_auth_xdr"])
    assert order.to_xdr() == vectors["detached_order_xdr"]
    assert entry.root_invocation.to_xdr_bytes() == authorization_invocation(order, "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF").to_xdr_bytes()
    assert route_scval_from_swap_chain(vectors["route_xdr"]).to_xdr() == vectors["route_scval_xdr"]


@pytest.mark.parametrize(
    "mutation", [None, "recipient", "token", "duplicate", "nested"]
)
def test_detached_trust_authorization_is_exact_and_keeps_the_order_id(mutation):
    payload, maker = detached_payload()
    entry = xdr.SorobanAuthorizationEntry.from_xdr(payload["authorization_xdr"])
    trust = authorization_invocation(
        order_scval(maker.public_key), maker.public_key
    ).sub_invocations[0]
    trust.function.contract_fn.contract_address = Address(BUY_TOKEN).to_xdr_sc_address()
    trust.function.contract_fn.function_name = xdr.SCSymbol(b"trust")
    trust.function.contract_fn.args = [scval.to_address(maker.public_key)]
    if mutation == "recipient":
        trust.function.contract_fn.args = [
            scval.to_address(Keypair.random().public_key)
        ]
    elif mutation == "token":
        trust.function.contract_fn.contract_address = Address(
            SELL_TOKEN
        ).to_xdr_sc_address()
    elif mutation == "nested":
        trust.sub_invocations = [entry.root_invocation.sub_invocations[0]]
    entry.root_invocation.sub_invocations.insert(0, trust)
    if mutation == "duplicate":
        entry.root_invocation.sub_invocations.insert(0, trust)
    payload["authorization_xdr"] = authorize_entry(entry, maker, 200, NETWORK).to_xdr()

    def parse():
        return parse_limit_order_record(
            payload,
            network_passphrase=NETWORK,
            settlement_address=SETTLEMENT,
            xlm_token=XLM_TOKEN,
        )

    if mutation is None:
        assert parse().order_id == payload["order_id"]
    else:
        with pytest.raises(AquariusError, match="invocation tree"):
            parse()


@pytest.mark.parametrize("legacy_preamble", [False, True])
def test_fill_preserves_automatic_restore_list_without_separate_restore(legacy_preamble):
    client, record, _, simulation = prepared_client(
        resource_headroom=0.5, instruction_headroom=0.25)
    data = xdr.SorobanTransactionData.from_xdr(simulation.transaction_data)
    data.resources.footprint.read_write = [xdr.LedgerKey(
        xdr.LedgerEntryType.CONTRACT_CODE,
        contract_code=xdr.LedgerKeyContractCode(xdr.Hash(bytes([7]) * 32)),
    )]
    data.ext = xdr.SorobanTransactionDataExt(
        1, xdr.SorobanResourcesExtV0([xdr.Uint32(0)]))
    simulation.transaction_data = data.to_xdr()
    if legacy_preamble:
        simulation.restore_preamble = object()
    client.engine._restore = Mock(side_effect=AssertionError("unexpected separate restore"))
    prepared = record.prepare_fill(route_xdr())
    assembled = prepared._transaction.transaction
    assert assembled.soroban_data.ext.to_xdr() == data.ext.to_xdr()
    assert assembled.soroban_data.resources.footprint.to_xdr() == data.resources.footprint.to_xdr()
    assert assembled.operations[0].auth[0].to_xdr() == record.authorization.to_xdr()
    client.engine._restore.assert_not_called()
    client.engine.sign_and_submit.assert_not_called()


@pytest.mark.parametrize("split", [False, True])
def test_typed_fill_preserves_the_maker_proof_and_enforced_simulation(split):
    from stellar_sdk.soroban_rpc import AuthMode

    from aquarius import SwapSplitPart, SwapSplitPlan

    client, record, _, _ = prepared_client(route_format="typed")
    route = SwapSplitPlan("1000", "950", [[SwapSplitPart(
        10000, "1000", "950", route_xdr(), [SETTLEMENT], [SELL_TOKEN, BUY_TOKEN], [],
    )]]) if split else route_xdr()
    prepared = record.prepare_fill(route)
    operation = prepared._transaction.transaction.operations[0]
    route = operation.host_function.invoke_contract.args[2]
    assert scval.to_native(route)[0] == ("Split" if split else "Chained")
    assert operation.auth[0].to_xdr() == record.authorization.to_xdr()
    assert client.server.simulate_transaction.call_args.kwargs == {"auth_mode": AuthMode.ENFORCE}
    client.engine.sign_and_submit.assert_not_called()


@pytest.mark.parametrize("message,resource", [
    ("Error(Budget, ExceededLimit)", True),
    ("Error(Contract, #2006)", False),
    ("RPC resource configuration unavailable", False),
])
def test_fill_classifies_only_confirmed_resource_failure_before_signing(message, resource):
    from aquarius import ResourceLimitError
    client, record, _, simulation = prepared_client()
    simulation.error = message
    with pytest.raises(AquariusError) as caught:
        record.prepare_fill(route_xdr())
    assert isinstance(caught.value, ResourceLimitError) is resource
    client.engine.sign_and_submit.assert_not_called()
