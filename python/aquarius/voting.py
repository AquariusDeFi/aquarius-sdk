"""Builders and reads for Market allocations and DAO ballots."""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal, Sequence

from stellar_sdk import Address, StrKey, scval, xdr

from .authorization import authorized_invocation, source_account_entry
from .errors import AquariusError, StaleSimulationError

if TYPE_CHECKING:
    from .client import AquariusClient

Lane = Literal["Own", "Incoming"]


def _lane(name: Lane):
    if name not in ("Own", "Incoming"):
        raise AquariusError("Voting lane must be Own or Incoming")
    return scval.to_enum(name, None)


def _digest(content_hash: bytes):
    if not isinstance(content_hash, bytes) or len(content_hash) != 32:
        raise AquariusError("Proposal content hash must contain exactly 32 bytes")
    return scval.to_bytes(content_hash)


def _hint(value: int | None):
    return scval.to_void() if value is None else scval.to_uint64(value)


@dataclass(frozen=True)
class VotingClient:
    """Configured contracts on the client's network. Builders return unsigned envelope XDR."""

    client: AquariusClient
    market: str
    dao: str
    upvote: str
    aqua_token: str

    def __post_init__(self):
        if not all(
            StrKey.is_valid_contract(c)
            for c in (self.market, self.dao, self.upvote, self.aqua_token)
        ):
            raise AquariusError("Voting contracts must be Stellar contract addresses")

    def _read(self, contract, method, args):
        value = self.client._read_contract(contract, method, args, allow_restore=False)
        return scval.to_native(value)

    def _owner(self):
        return scval.to_address(self.client._read_source(require_signer=True))

    def _build(self, contract, method, args, *, deposit=0):
        if type(deposit) is not int or not 0 <= deposit < 2**127:
            raise AquariusError("Expected deposit must be a nonnegative i128 in token base units")
        children = []
        if deposit:
            children.append(
                authorized_invocation(self.aqua_token, "burn", [args[0], scval.to_int128(deposit)])
            )
        auth = [source_account_entry(authorized_invocation(contract, method, args, children))]
        source = self.client._read_source(require_signer=True)

        def append(builder):
            return builder.append_invoke_contract_function_op(
                contract_id=contract, function_name=method, parameters=args, auth=auth
            )

        if method in ("vote_lane", "unvote_lane"):
            return self._prepare_market(source, append)
        return self.client.engine.prepare(source, append).to_xdr()

    def _prepare_market(self, source, append):
        engine = self.client.engine
        server = engine.server
        market = Address(self.market).to_xdr_sc_address()
        for _ in range(5):
            tx, simulation = engine._prepare_with_simulation(source, append)
            ledger = simulation.latest_ledger
            footprint = tx.transaction.soroban_data.resources.footprint
            watched = []
            for key in [*footprint.read_only, *footprint.read_write]:
                entry = key.contract_data
                if (
                    entry is None
                    or entry.contract != market
                    or entry.key.type != xdr.SCValType.SCV_VEC
                ):
                    continue
                tag, *_ = entry.key.vec.sc_vec
                if tag.type == xdr.SCValType.SCV_SYMBOL and scval.from_symbol(tag) in (
                    "Lane",
                    "PairHead",
                ):
                    watched.append(key)
            if not watched:
                raise AquariusError("Market simulation omitted its voting state")
            observed = server.get_ledger_entries(watched)
            if observed.latest_ledger != ledger:
                continue
            if any(row.last_modified_ledger == ledger for row in observed.entries or ()):
                engine.wait_for_next_ledger(ledger)
                continue
            return tx.to_xdr()
        raise StaleSimulationError(
            "Market voting state changed during preparation. Try again after the next ledger."
        )

    def build_market_vote(
        self, lane: Lane, allocations: Sequence[tuple[Sequence[str], int]]
    ) -> str:
        """Replace one lane. Percentages use basis points, with 10,000 representing 100%."""
        if not 1 <= len(allocations) <= 8:
            raise AquariusError("A vote requires between one and eight markets")
        encoded = []
        seen = set()
        total = 0
        for assets, bps in allocations:
            if type(bps) is not int or not 0 <= bps <= 10000 or total + bps > 10000:
                raise AquariusError(
                    "Market allocations must be nonnegative and sum to at most 10,000 basis points"
                )
            key = tuple(sorted(assets))
            if bps:
                if len(key) < 2 or len(set(key)) != len(key) or key in seen:
                    raise AquariusError("Market allocations must name distinct markets and assets")
                seen.add(key)
            total += bps
            encoded.append(
                scval.to_vec(
                    [scval.to_vec([scval.to_address(a) for a in key]), scval.to_uint32(bps)]
                )
            )
        return self._build(
            self.market, "vote_lane", [self._owner(), _lane(lane), scval.to_vec(encoded)]
        )

    def build_market_unvote(self, lane: Lane) -> str:
        return self._build(self.market, "unvote_lane", [self._owner(), _lane(lane)])

    def allocations(self, owner: str, lane: Lane) -> dict[bytes, int]:
        """Allocation in basis points by market hash."""
        return self._read(
            self.market, "get_lane_allocations", [scval.to_address(owner), _lane(lane)]
        )

    def market_assets(self, pair_hash: bytes) -> list[str]:
        return [
            v.address
            for v in self._read(self.market, "get_pair_assets", [scval.to_bytes(pair_hash)])
        ]

    def build_proposal(
        self,
        proposal_type: int,
        content_hash: bytes,
        actions: Sequence[tuple[str, bool]],
        *,
        expected_deposit: int,
    ) -> str:
        items = []
        for asset, allowed in actions:
            if type(allowed) is not bool:
                raise AquariusError("An asset action requires a boolean allowed value")
            items.append(
                scval.to_struct(
                    {"asset": scval.to_address(asset), "allowed": scval.to_bool(allowed)}
                )
            )
        return self._build(
            self.dao,
            "create_proposal",
            [
                self._owner(),
                scval.to_uint32(proposal_type),
                _digest(content_hash),
                scval.to_vec(items),
            ],
            deposit=expected_deposit,
        )

    def build_proposal_update(
        self, proposal_id: int, version: int, content_hash: bytes, *, expected_deposit: int
    ) -> str:
        return self._build(
            self.dao,
            "update_proposal_content",
            [
                self._owner(),
                scval.to_uint32(proposal_id),
                scval.to_uint32(version),
                _digest(content_hash),
            ],
            deposit=expected_deposit,
        )

    def build_booking(
        self,
        proposal_id: int,
        version: int,
        content_hash: bytes,
        voting_starts: int,
        *,
        expected_deposit: int,
    ) -> str:
        return self._build(
            self.dao,
            "activate_proposal",
            [
                self._owner(),
                scval.to_uint32(proposal_id),
                scval.to_uint32(version),
                _digest(content_hash),
                scval.to_uint64(voting_starts),
            ],
            deposit=expected_deposit,
        )

    def build_ballot(
        self,
        proposal_id: int,
        votes_for: int,
        votes_against: int,
        votes_abstain: int,
        hint: int | None = None,
    ) -> str:
        ballot = scval.to_struct(
            {
                "votes_for": scval.to_uint128(votes_for),
                "votes_against": scval.to_uint128(votes_against),
                "votes_abstain": scval.to_uint128(votes_abstain),
            }
        )
        return self._build(
            self.dao, "vote", [self._owner(), scval.to_uint32(proposal_id), ballot, _hint(hint)]
        )

    def build_ballot_removal(self, proposal_id: int) -> str:
        return self._build(self.dao, "unvote", [self._owner(), scval.to_uint32(proposal_id)])

    def build_reward_claim(self, proposal_id: int) -> str:
        return self._build(self.dao, "claim_proposal_reward", [scval.to_uint32(proposal_id)])

    def proposal(self, proposal_id: int) -> dict:
        return self._read(self.dao, "get_proposal", [scval.to_uint32(proposal_id)])

    def ballot(self, owner: str, proposal_id: int) -> dict | None:
        return self._read(
            self.dao, "get_vote", [scval.to_address(owner), scval.to_uint32(proposal_id)]
        )

    def tally(self, proposal_id: int) -> dict:
        return self._read(self.dao, "get_proposal_result", [scval.to_uint32(proposal_id)])

    def ballot_limit(self, owner: str, proposal_id: int, hint: int | None = None) -> dict:
        return self._read(
            self.dao,
            "get_ballot_limit",
            [scval.to_address(owner), scval.to_uint32(proposal_id), _hint(hint)],
        )

    def find_source_hint(self, owner: str, voting_starts: int) -> int | None:
        """Find the last version strictly before voting opens, or the zero-power genesis witness."""
        account = scval.to_address(owner)
        last = self._read(self.upvote, "source_ordinal", [account])
        if last is None:
            return None
        first, end = 0, last + 1
        while first < end:
            mid = (first + end) // 2
            version = self._read(self.upvote, "get_source_version", [account, scval.to_uint64(mid)])
            if version is None:
                raise AquariusError("The Upvote source history is incomplete")
            if version["mutation_ts"] < voting_starts:
                first = mid + 1
            else:
                end = mid
        if first:
            return first - 1
        genesis = self._read(self.upvote, "get_source_version", [account, scval.to_uint64(0)])
        return 0 if genesis is not None and genesis["source_revision"] == 0 else None
