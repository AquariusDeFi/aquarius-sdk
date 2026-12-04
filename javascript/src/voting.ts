import { Address, StrKey, nativeToScVal, scValToNative, scvSortedMap, xdr } from "@stellar/stellar-sdk";

import { authorizedInvocation, sourceAccountEntry } from "./authorization.js";
import { AquariusError } from "./errors.js";

export interface VotingContracts {
  market: string;
  dao: string;
  upvote: string;
  aquaToken: string;
}

export type MarketLane = "Own" | "Incoming";
export type ProposalType = 0 | 1 | 2;
export interface MarketAllocation { assets: readonly string[]; bps: number }
export interface AssetAction { asset: string; allowed: boolean }
export interface Ballot { votesFor: bigint; votesAgainst: bigint; votesAbstain: bigint }
export interface BallotLimit { base: bigint; added: bigint }
export interface BallotRecord extends Ballot, BallotLimit {}
export interface ProposalTally extends Ballot { addedSupply: bigint }
export interface DaoEpoch { generation: bigint; proposalId: number; startsAt: bigint; commitment: Uint8Array }
export interface DaoProposal {
  creator: string;
  proposalType: ProposalType;
  contentHash: Uint8Array;
  contentVersion: number;
  lastContentUpdateAt: bigint;
  status: number;
  createdAt: bigint;
  votingStarts: bigint;
  votingEnds: bigint;
  quorumBps: bigint | null;
  epoch: DaoEpoch | null;
  supplyAtT: { epoch: DaoEpoch; value: bigint } | null;
}

interface VotingContext {
  owner(): string;
  read(contract: string, method: string, args: xdr.ScVal[]): Promise<xdr.ScVal>;
  build(contract: string, method: string, args: xdr.ScVal[], auth: xdr.SorobanAuthorizationEntry[]): Promise<string>;
}

const address = (value: string) => new Address(value).toScVal();
const sym = (value: string) => nativeToScVal(value, { type: "symbol" });

function u32(value: number): xdr.ScVal {
  if (!Number.isInteger(value) || value < 0 || value > 0xffff_ffff) {
    throw new AquariusError("Expected an unsigned 32-bit integer");
  }
  return xdr.ScVal.scvU32(value);
}

function uint(value: bigint, type: "u64" | "u128"): xdr.ScVal {
  if (typeof value !== "bigint" || value < 0n || value >= (1n << (type === "u64" ? 64n : 128n))) {
    throw new AquariusError(`Expected an unsigned ${type} bigint`);
  }
  return nativeToScVal(value, { type });
}

function bytes32(value: Uint8Array): xdr.ScVal {
  if (!(value instanceof Uint8Array) || value.length !== 32) throw new AquariusError("Expected exactly 32 bytes");
  return xdr.ScVal.scvBytes(value);
}

function lane(value: MarketLane): xdr.ScVal {
  if (value !== "Own" && value !== "Incoming") throw new AquariusError("Market lane must be Own or Incoming");
  return xdr.ScVal.scvVec([sym(value)]);
}

function structure(fields: Record<string, xdr.ScVal>): xdr.ScVal {
  return scvSortedMap(Object.entries(fields).map(([key, val]) => new xdr.ScMapEntry({ key: sym(key), val })));
}

function hint(value?: bigint | null): xdr.ScVal {
  return value == null ? xdr.ScVal.scvVoid() : uint(value, "u64");
}

function amounts(raw: { votes_for: bigint; votes_against: bigint; votes_abstain: bigint }): Ballot {
  return { votesFor: raw.votes_for, votesAgainst: raw.votes_against, votesAbstain: raw.votes_abstain };
}

function epoch(raw: { generation: bigint; proposal_id: number; starts_at: bigint; commitment: Uint8Array }): DaoEpoch {
  return { generation: raw.generation, proposalId: raw.proposal_id, startsAt: raw.starts_at, commitment: raw.commitment };
}

/** Contract reads and unsigned transaction builders for market allocations and DAO ballots. */
export class VotingClient {
  private readonly contracts: Readonly<VotingContracts>;

  constructor(contracts: VotingContracts, private readonly ctx: VotingContext) {
    if (![contracts.market, contracts.dao, contracts.upvote, contracts.aquaToken].every(id => StrKey.isValidContract(id))) {
      throw new AquariusError("Voting contracts must be Stellar contract addresses");
    }
    this.contracts = { ...contracts };
  }

  private build(contract: string, method: string, args: xdr.ScVal[], expectedDeposit: bigint): Promise<string> {
    if (typeof expectedDeposit !== "bigint" || expectedDeposit < 0n || expectedDeposit >= (1n << 127n)) {
      throw new AquariusError("Expected deposit must be a nonnegative i128 bigint in token base units");
    }
    const children = expectedDeposit === 0n ? [] : [
      authorizedInvocation(this.contracts.aquaToken, "burn", [args[0], nativeToScVal(expectedDeposit, { type: "i128" })]),
    ];
    const auth = sourceAccountEntry(authorizedInvocation(contract, method, args, children));
    return this.ctx.build(contract, method, args, [auth]);
  }

  /** Replace the allocation of one lane. 10,000 basis points is 100%. */
  buildMarketVote(selected: MarketLane, allocations: readonly MarketAllocation[]): Promise<string> {
    if (!Array.isArray(allocations) || allocations.length === 0 || allocations.length > 8) {
      throw new AquariusError("Allocate between one and eight markets");
    }
    let sum = 0;
    const seen = new Set<string>();
    const items = allocations.map(({ assets, bps }: MarketAllocation) => {
      if (!Number.isInteger(bps) || bps < 0 || sum + bps > 10_000) {
        throw new AquariusError("Allocation basis points must sum to at most 10,000");
      }
      if (bps === 0) return xdr.ScVal.scvVec([xdr.ScVal.scvVec([]), u32(0)]);
      if (assets.length < 2 || new Set(assets).size !== assets.length) {
        throw new AquariusError("A market requires distinct assets");
      }
      const key = [...assets].sort().join(",");
      if (seen.has(key)) throw new AquariusError("Each market can occur only once");
      seen.add(key);
      sum += bps;
      return xdr.ScVal.scvVec([xdr.ScVal.scvVec(assets.map(address)), u32(bps)]);
    });
    return this.build(this.contracts.market, "vote_lane", [address(this.ctx.owner()), lane(selected), xdr.ScVal.scvVec(items)], 0n);
  }

  buildMarketUnvote(selected: MarketLane): Promise<string> {
    return this.build(this.contracts.market, "unvote_lane", [address(this.ctx.owner()), lane(selected)], 0n);
  }

  async allocations(owner: string, selected: MarketLane): Promise<Array<{ marketHash: Uint8Array; bps: number }>> {
    const value = await this.ctx.read(this.contracts.market, "get_lane_allocations", [address(owner), lane(selected)]);
    if (value.type !== "scvMap") throw new AquariusError("Expected a map of market allocations");
    return (value.map ?? []).map(({ key, val }) => {
      if (key.type !== "scvBytes" || val.type !== "scvU32") throw new AquariusError("Invalid market allocation");
      return { marketHash: key.bytes.toBytes(), bps: val.u32 };
    });
  }

  async marketAssets(marketHash: Uint8Array): Promise<string[]> {
    const value = await this.ctx.read(this.contracts.market, "get_pair_assets", [bytes32(marketHash)]);
    if (value.type !== "scvVec") throw new AquariusError("Expected a vector of market assets");
    return (value.vec ?? []).map(asset => Address.fromScVal(asset).toString());
  }

  buildProposal(type: ProposalType, contentHash: Uint8Array, actions: readonly AssetAction[], expectedDeposit: bigint): Promise<string> {
    if (![0, 1, 2].includes(type) || actions.length !== (type === 0 ? 0 : 1)
      || (actions.length === 1 && actions[0].allowed !== (type === 1))) {
      throw new AquariusError("A general proposal has no actions; an asset proposal requires one matching action");
    }
    const encoded = actions.map(action => structure({ asset: address(action.asset), allowed: xdr.ScVal.scvBool(action.allowed) }));
    return this.build(this.contracts.dao, "create_proposal", [
      address(this.ctx.owner()), u32(type), bytes32(contentHash), xdr.ScVal.scvVec(encoded),
    ], expectedDeposit);
  }

  buildProposalUpdate(id: number, version: number, contentHash: Uint8Array, expectedDeposit: bigint): Promise<string> {
    return this.build(this.contracts.dao, "update_proposal_content", [
      address(this.ctx.owner()), u32(id), u32(version), bytes32(contentHash),
    ], expectedDeposit);
  }

  buildBooking(id: number, version: number, contentHash: Uint8Array, votingStarts: bigint, expectedDeposit: bigint): Promise<string> {
    return this.build(this.contracts.dao, "activate_proposal", [
      address(this.ctx.owner()), u32(id), u32(version), bytes32(contentHash), uint(votingStarts, "u64"),
    ], expectedDeposit);
  }

  /** Cast or replace all three amounts, in token base units. Omit the hint to use epoch power alone. */
  buildBallot(id: number, ballot: Ballot, sourceHint?: bigint | null): Promise<string> {
    const value = structure({
      votes_for: uint(ballot.votesFor, "u128"), votes_against: uint(ballot.votesAgainst, "u128"),
      votes_abstain: uint(ballot.votesAbstain, "u128"),
    });
    return this.build(this.contracts.dao, "vote", [address(this.ctx.owner()), u32(id), value, hint(sourceHint)], 0n);
  }

  buildBallotRemoval(id: number): Promise<string> {
    return this.build(this.contracts.dao, "unvote", [address(this.ctx.owner()), u32(id)], 0n);
  }

  /** The source signer must be the beneficiary recorded by finalization. */
  buildRewardClaim(id: number): Promise<string> {
    return this.build(this.contracts.dao, "claim_proposal_reward", [u32(id)], 0n);
  }

  async proposal(id: number): Promise<DaoProposal> {
    const v = scValToNative(await this.ctx.read(this.contracts.dao, "get_proposal", [u32(id)]));
    return {
      creator: v.creator, proposalType: v.proposal_type, contentHash: v.content_hash, contentVersion: v.content_version,
      lastContentUpdateAt: v.last_content_update_at, status: v.status, createdAt: v.created_at,
      votingStarts: v.voting_starts, votingEnds: v.voting_ends, quorumBps: v.quorum_pct ?? null,
      epoch: v.epoch ? epoch(v.epoch) : null,
      supplyAtT: v.supply_at_t ? { epoch: epoch(v.supply_at_t.epoch), value: v.supply_at_t.value } : null,
    };
  }

  async rewardEntitlement(id: number): Promise<{ beneficiary: string; claimed: boolean } | null> {
    const value = scValToNative(await this.ctx.read(this.contracts.dao, "get_reward_entitlement", [u32(id)]));
    return value == null ? null : { beneficiary: value.beneficiary, claimed: value.claimed };
  }

  async ballot(owner: string, id: number): Promise<BallotRecord | null> {
    const value = scValToNative(await this.ctx.read(this.contracts.dao, "get_vote", [address(owner), u32(id)]));
    return value == null ? null : { ...amounts(value), base: value.base, added: value.added };
  }

  async ballotLimit(owner: string, id: number, sourceHint?: bigint | null): Promise<BallotLimit> {
    const v = scValToNative(await this.ctx.read(this.contracts.dao, "get_ballot_limit", [address(owner), u32(id), hint(sourceHint)]));
    return { base: v.base, added: v.added };
  }

  async tally(id: number): Promise<ProposalTally> {
    const v = scValToNative(await this.ctx.read(this.contracts.dao, "get_proposal_result", [u32(id)]));
    return { ...amounts(v), addedSupply: v.added_supply };
  }

  /** Last source version strictly before the epoch starts, including an explicit empty genesis witness. */
  async findSourceHint(owner: string, votingStarts: bigint): Promise<bigint | null> {
    uint(votingStarts, "u64");
    const account = address(owner);
    const latest = scValToNative(await this.ctx.read(this.contracts.upvote, "source_ordinal", [account]));
    if (latest == null) return null;
    const versionAt = async (ordinal: bigint) => {
      const value = scValToNative(await this.ctx.read(this.contracts.upvote, "get_source_version", [account, uint(ordinal, "u64")]));
      if (value == null) throw new AquariusError("The Upvote source history is incomplete");
      return value;
    };
    let low = 0n;
    let high = BigInt(latest) + 1n;
    while (low < high) {
      const mid = (low + high) / 2n;
      const version = await versionAt(mid);
      if (version.mutation_ts < votingStarts) low = mid + 1n;
      else high = mid;
    }
    if (low > 0n) return low - 1n;
    return (await versionAt(0n)).source_revision === 0n ? 0n : null;
  }
}
