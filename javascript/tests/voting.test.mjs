import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";

import { Account, Address, Keypair, SorobanDataBuilder, TransactionBuilder, rpc, scValToNative, xdr } from "@stellar/stellar-sdk";

import { AquariusClient, StaleSimulationError, VotingClient } from "../dist/index.js";

const address = byte => Address.contract(Buffer.alloc(32, byte)).toString();
const owner = Keypair.fromRawEd25519Seed(Buffer.alloc(32, 1));
const contracts = { market: address(1), dao: address(2), upvote: address(3), aquaToken: address(4) };
const hash = new Uint8Array(32).fill(5);

function fixture() {
  const client = new AquariusClient({ network: "testnet", signer: owner });
  const calls = [];
  client.buildContract = async (contract, fn, args, auth) => {
    calls.push({ contract, fn, args, root: auth[0].rootInvocation });
    return "unsigned envelope";
  };
  return { client, voting: client.voting(contracts), calls };
}

test("paid proposal authorizes exactly the specified burn; a zero fee has no child", async () => {
  const { voting, calls } = fixture();
  await voting.buildProposal(0, hash, [], 125n);
  await voting.buildProposalUpdate(3, 1, hash, 0n);
  await voting.buildBooking(3, 2, hash, 345600n, 83n);
  assert.deepEqual(calls.map(x => x.root.subInvocations.length), [1, 0, 1]);
  for (const [i, expected] of [[0, 125n], [2, 83n]]) {
    const burn = calls[i].root.subInvocations[0].function.contractFn;
    assert.equal(Address.fromScAddress(burn.contractAddress).toString(), contracts.aquaToken);
    assert.equal(burn.functionName.toString(), "burn");
    assert.deepEqual(burn.args.map(scValToNative), [owner.publicKey(), expected]);
  }
});

test("split ballot and removal have source-account-only authorization", async () => {
  const { voting, calls } = fixture();
  await voting.buildBallot(4, { votesFor: 12n, votesAgainst: 2n, votesAbstain: 1n }, 0n);
  await voting.buildBallotRemoval(4);
  await voting.buildRewardClaim(4);
  assert.deepEqual(calls.map(x => x.fn), ["vote", "unvote", "claim_proposal_reward"]);
  assert.deepEqual(scValToNative(calls[0].args[2]), { votes_abstain: 1n, votes_against: 2n, votes_for: 12n });
  assert.equal(scValToNative(calls[0].args[3]), 0n);
  assert.ok(calls.every(x => x.root.subInvocations.length === 0));
});

test("allocations enforce the lane budget and canonical market identity", async () => {
  const { client, calls } = fixture();
  const voting = new VotingClient(contracts, {
    owner: () => owner.publicKey(),
    build: (...args) => client.buildContract(...args),
  });
  const assets = [address(8), address(9)];
  await voting.buildMarketVote("Incoming", [{ assets, bps: 10000 }, { assets: [], bps: 0 }]);
  assert.deepEqual(scValToNative(calls[0].args[1]), ["Incoming"]);
  assert.throws(() => voting.buildMarketVote("Own", [
    { assets, bps: 1 }, { assets: [...assets].reverse(), bps: 1 },
  ]), /only once/);
  assert.throws(() => voting.buildMarketVote("Own", [{ assets, bps: 10001 }]), /10,000/);
});

test("source hint excludes changes at the exact epoch boundary and preserves ordinal zero", async () => {
  const { client, voting } = fixture();
  const { nativeToScVal, xdr } = await import("@stellar/stellar-sdk");
  const history = [
    { mutation_ts: 50n, source_revision: 0n },
    { mutation_ts: 70n, source_revision: 1n },
    { mutation_ts: 70n, source_revision: 2n },
    { mutation_ts: 90n, source_revision: 3n },
  ];
  client.readContract = async (_id, fn, args) => {
    if (fn === "source_ordinal") return nativeToScVal(3n, { type: "u64" });
    const row = history[Number(scValToNative(args[1]))];
    return row == null ? xdr.ScVal.scvVoid() : nativeToScVal(row, {
      type: { mutation_ts: ["symbol", "u64"], source_revision: ["symbol", "u64"] },
    });
  };
  assert.equal(await voting.findSourceHint(owner.publicKey(), 70n), 0n);
  assert.equal(await voting.findSourceHint(owner.publicKey(), 90n), 2n);
  assert.equal(await voting.findSourceHint(owner.publicKey(), 45n), 0n);
  history[0].source_revision = 1n;
  assert.equal(await voting.findSourceHint(owner.publicKey(), 45n), null);
  history[2] = null;
  await assert.rejects(() => voting.findSourceHint(owner.publicKey(), 90n), /incomplete/);
});

test("invalid hash, fee and negative ballot amounts fail before building", () => {
  const { voting } = fixture();
  assert.throws(() => voting.buildProposal(0, new Uint8Array(31), [], 0n), /32 bytes/);
  assert.throws(() => voting.buildBooking(0, 1, hash, 345600n, -1n), /deposit/);
  assert.throws(() => voting.buildBallot(0, { votesFor: 0n, votesAgainst: -1n, votesAbstain: 0n }), /u128/);
});

test("classifies market allocation and stale governance state errors", async () => {
  const { classifyContractCode } = await import("../dist/errors.js");
  assert.match(classifyContractCode(3001).message, /market allocations/);
  assert.match(classifyContractCode(4025).message, /source version/);
});

function marketFixture(snapshots, simulationLedgers, timeoutSeconds = "infinite") {
  const client = new AquariusClient({
    network: "testnet", signer: owner, timeoutSeconds, resourceFeeHeadroom: 0, instructionHeadroom: 0,
  });
  const seen = { maxTimes: [], waits: [], watched: [] };
  const makeKey = (contract, name) => xdr.LedgerKey.contractData(new xdr.LedgerKeyContractData({
    contract: new Address(contract).toScAddress(),
    key: xdr.ScVal.scvVec([xdr.ScVal.scvSymbol(name)]),
    durability: xdr.ContractDataDurability.persistent,
  }));
  const laneKey = makeKey(contracts.market, "Lane");
  const pairKey = makeKey(contracts.market, "PairHead");
  const data = new SorobanDataBuilder().setResources(1000, 0, 0).setResourceFee(100)
    .setReadOnly([makeKey(contracts.market, "Revision"), pairKey])
    .setReadWrite([makeKey(contracts.upvote, "PairHead"), laneKey]).build();

  client.server.getAccount = async source => new Account(source, "100");
  client.server.simulateTransaction = async (tx, _, mode) => {
    assert.equal(mode, "enforce");
    assert.equal(tx.operations[0].auth.length, 1);
    seen.maxTimes.push(Number(tx.timeBounds.maxTime));
    return rpc.parseRawSimulation({
      id: "1", latestLedger: simulationLedgers.shift(), transactionData: data.toXDR("base64"),
      minResourceFee: "100", results: [{ auth: [], xdr: xdr.ScVal.scvVoid().toXDR("base64") }],
    });
  };
  client.server.getLedgerEntries = async (...keys) => {
    assert.deepEqual(keys.map(k => k.toXDR("base64")).sort(), [laneKey, pairKey].map(k => k.toXDR("base64")).sort());
    seen.watched.push(keys.length);
    return snapshots.shift();
  };
  client.engine.waitForNextLedger = async seq => { seen.waits.push(seq); return seq + 1; };
  return { client, voting: client.voting(contracts), seen };
}

test("market builds re-simulate a shared head changed at the same close and discard a drifting snapshot", async () => {
  const { client, voting, seen } = marketFixture(
    [{ latestLedger: 20, entries: [{ lastModifiedLedgerSeq: 20 }] }, { latestLedger: 22, entries: [] },
      { latestLedger: 22, entries: [{ lastModifiedLedgerSeq: 21 }] }],
    [20, 21, 22], 90,
  );
  const raw = await voting.buildMarketUnvote("Incoming");
  const tx = TransactionBuilder.fromXDR(raw, client.network.passphrase);
  assert.deepEqual(seen.waits, [20]);
  assert.deepEqual(seen.watched, [2, 2, 2]);
  assert.ok(seen.maxTimes.every(max => Math.abs(max - Date.now() / 1000 - 90) < 3));
  assert.equal(tx.signatures.length, 0);
});

test("market voting preserves an unbounded wallet signing period", async () => {
  const f = marketFixture([{ latestLedger: 10, entries: [] }], [10]);
  await f.voting.buildMarketUnvote("Own");
  assert.deepEqual(f.seen.maxTimes, [0]);
  assert.deepEqual(f.seen.waits, []);
});

test("market preparation refuses a ledger entry without a modification ledger", async () => {
  const f = marketFixture([{ latestLedger: 1, entries: [{}] }], [1]);
  await assert.rejects(() => f.voting.buildMarketUnvote("Own"), /modification ledger/);
});

test("market builds stop after repeated drift without returning an unsigned stale envelope", async () => {
  const tips = Array.from({ length: 25 }, (_, i) => ({ sequence: i + 1, closeTime: String(1800000000 + i) }));
  const snapshots = tips.map(t => ({ latestLedger: t.sequence + 1, entries: [] }));
  const f = marketFixture(snapshots, tips.map(t => t.sequence));
  await assert.rejects(() => f.voting.buildMarketUnvote("Own"), /kept changing/);
  assert.equal(f.seen.watched.length, 25);
});

test("signed submission reports a stale footprint without replaying the wallet signature", async () => {
  const { client, voting } = marketFixture([{ latestLedger: 10, entries: [] }], [10], 0);
  const tx = TransactionBuilder.fromXDR(await voting.buildMarketUnvote("Own"), client.network.passphrase);
  assert.equal(Number(tx.timeBounds.maxTime), 0);
  tx.sign(owner);
  const signed = tx.toXDR();
  const { events_xdr } = JSON.parse(readFileSync(new URL("../../testdata/diagnostic_events_footprint_withdraw.json", import.meta.url)));
  let submissions = 0;
  client.server.sendTransaction = async envelope => {
    submissions++;
    assert.equal(envelope.toXDR(), signed);
    return { status: "PENDING", hash: "abc" };
  };
  client.server.pollTransaction = async () => ({ status: "FAILED", ledger: 11, diagnosticEventsXdr: events_xdr });
  await assert.rejects(() => client.submitSignedTransaction(signed), err => err instanceof StaleSimulationError && err.txHash === "abc");
  assert.equal(submissions, 1);
});
