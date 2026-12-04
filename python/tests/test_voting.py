import json
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from stellar_sdk import Account, Address, Keypair, StrKey, TransactionEnvelope, scval
from stellar_sdk.soroban_rpc import GetTransactionStatus, SendTransactionStatus

from aquarius import AquariusClient, StaleSimulationError

from aquarius.voting import VotingClient


class SourceHints(TestCase):
    def setUp(self):
        contract = StrKey.encode_contract(bytes(32))
        self.voting = VotingClient(Mock(), contract, contract, contract, contract)
        self.owner = Keypair.from_raw_ed25519_seed(bytes(32)).public_key

    def hint(self, versions, monday):
        def read(_, method, args):
            if method == "source_ordinal":
                return len(versions) - 1 if versions else None
            return versions[args[-1].u64.uint64]

        with patch.object(VotingClient, "_read", side_effect=read):
            return self.voting.find_source_hint(self.owner, monday)

    def test_select_latest_strictly_before_open(self):
        versions = [{"mutation_ts": ts, "source_revision": 1} for ts in (80, 90, 99, 100, 100)]
        self.assertEqual(self.hint(versions, 100), 2)
        self.assertEqual(self.hint(versions, 101), 4)

    def test_new_owner_requires_true_genesis_witness(self):
        self.assertIsNone(self.hint([], 100))
        self.assertIsNone(self.hint([{"mutation_ts": 100, "source_revision": 1}], 100))
        self.assertEqual(self.hint([{"mutation_ts": 101, "source_revision": 0}], 100), 0)

    def test_zero_allocation_clears_the_lane(self):
        # Zero is discarded by vote_lane before it checks the pair.
        with (
            patch.object(VotingClient, "_owner", return_value=None),
            patch.object(VotingClient, "_build") as build,
        ):
            self.voting.build_market_vote("Own", [([], 0)])
        self.assertEqual(build.call_args.args[1], "vote_lane")
        self.assertEqual(build.call_args.args[2][2].vec.sc_vec[0].vec.sc_vec[1].u32.uint32, 0)

    def test_numeric_zero_builds_an_unbounded_envelope(self):
        client = AquariusClient("testnet", timeout=0)
        client.server.load_account = Mock(return_value=Account(self.owner, 1))
        tx = client.engine.build_transaction(self.owner, lambda b: b.append_manage_data_op("key", "x"))
        decoded = TransactionEnvelope.from_xdr(tx.to_xdr(), client.network.passphrase)
        self.assertEqual(decoded.transaction.preconditions.time_bounds.max_time, 0)

    def test_market_uses_the_enforcing_simulation_ledger(self):
        engine = self.voting.client.engine
        contract = Address(self.voting.market).to_xdr_sc_address()
        entry = SimpleNamespace(contract=contract, key=scval.to_vec([scval.to_symbol("Lane")]))
        tx = Mock()
        tx.transaction.soroban_data.resources.footprint.read_only = []
        tx.transaction.soroban_data.resources.footprint.read_write = [SimpleNamespace(contract_data=entry)]
        tx.to_xdr.return_value = "fresh"
        engine._prepare_with_simulation.side_effect = [(tx, SimpleNamespace(latest_ledger=n)) for n in (40, 42)]
        engine.server.get_health.return_value.latest_ledger = 41
        engine.server.get_ledger_entries.side_effect = [SimpleNamespace(latest_ledger=n, entries=[]) for n in (41, 42)]
        self.assertEqual(self.voting._prepare_market(self.owner, None), "fresh")
        self.assertEqual(engine._prepare_with_simulation.call_count, 2)

    def test_signed_wallet_reports_footprint_failure_without_resubmitting(self):
        client = AquariusClient("testnet", timeout=0)
        client.server.load_account = Mock(return_value=Account(self.owner, 1))
        tx = client.engine.build_transaction(self.owner, lambda b: b.append_manage_data_op("key", "x"))
        tx.sign(Keypair.from_raw_ed25519_seed(bytes(32)))
        events = json.loads((Path(__file__).resolve().parents[2] / "testdata" /
                             "diagnostic_events_footprint_withdraw.json").read_text())["events_xdr"]
        client.server.send_transaction = Mock(return_value=SimpleNamespace(status=SendTransactionStatus.PENDING, hash="abc"))
        client.server.poll_transaction = Mock(return_value=SimpleNamespace(
            status=GetTransactionStatus.FAILED, ledger=40, diagnostic_events_xdr=events))
        with self.assertRaises(StaleSimulationError) as error:
            client.submit_signed_transaction(tx.to_xdr())
        self.assertEqual(error.exception.tx_hash, "abc")
        self.assertEqual(client.server.send_transaction.call_count, 1)
