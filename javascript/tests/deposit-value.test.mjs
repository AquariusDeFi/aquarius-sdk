// The value guard of volatile and stable deposits. The pool states are shared with Python.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { Address, Keypair, nativeToScVal, scValToNative, xdr } from "@stellar/stellar-sdk";

import { AquariusClient, AquariusError, Asset, NETWORKS, Pool, SlippageError, XLM } from "../dist/index.js";

const CASES = JSON.parse(readFileSync(new URL("../../testdata/deposit-value.json", import.meta.url), "utf8"));
const TOKENS = [
  "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
  "CDNVQW44C3HALYNVQ4SOBXY5EWYTGVYXX6JPESOLQDABJI5FC5LTRRUE",
];
const POOL = "CCSXYUVLYALKJGIIYMGYLZI447VS6TDWFTVDL43B4IKK2WERHLWUVCRC";
const OWNER = "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER";
const AQUA = Asset.classic("AQUA", OWNER);
const u128 = value => nativeToScVal(BigInt(value), { type: "u128" });
const vector = values => xdr.ScVal.scvVec(values.map(u128));

/** The value each contract read returns in the state a case describes. */
const stateValue = (state, fn) => ({
  deposit: () => xdr.ScVal.scvVec([vector(state.charged), u128(state.minted)]),
  get_total_shares: () => u128(state.supply),
  get_reserves: () => vector(state.reserves),
})[fn]();

function poolIn(state) {
  const reads = [];
  const writes = [];
  const ctx = {
    passphrase: NETWORKS.testnet.passphrase,
    router: NETWORKS.testnet.router,
    readSource: () => OWNER,
    readRouter: async fn => {
      reads.push(fn);
      return stateValue(state, fn);
    },
    buildRouter: async (_fn, args) => writes.push(args),
    submitRouter: async (_fn, args) => {
      writes.push(args);
      return { txHash: "hash", returnValue: stateValue(state, "deposit") };
    },
  };
  return { pool: new Pool(POOL, new Uint8Array(32), state.type, 30, TOKENS, [], ctx), reads, writes };
}

const params = state => ({ amounts: state.charged.map(BigInt), slippage: state.slippage });

function assertRefused(state) {
  return error => {
    assert.ok(error instanceof AquariusError, error.stack);
    assert.ok(!(error instanceof SlippageError)); // retrying the same amounts does not help
    assert.match(error.message, /too small for the pool's share price/);
    assert.ok(error.message.includes(`${state.loss} of the amount paid`), error.message);
    assert.ok(error.message.includes(state.advice), error.message);
    return true;
  };
}

for (const state of CASES.accepted) {
  test(`deposit accepts ${state.name}`, async () => {
    const { pool, reads, writes } = poolIn(state);
    await pool.buildDeposit(params(state));
    assert.deepEqual(
      reads, state.reads_state ? ["deposit", "get_total_shares", "get_reserves"] : ["deposit"],
    );
    await pool.deposit(params(state));
    assert.deepEqual(writes.map(args => scValToNative(args.at(-1))), [BigInt(state.min_shares), BigInt(state.min_shares)]);
  });
}

for (const state of CASES.refused) {
  test(`deposit refuses ${state.name}`, async () => {
    const { pool, writes } = poolIn(state);
    await assert.rejects(pool.buildDeposit(params(state)), assertRefused(state));
    await assert.rejects(pool.deposit(params(state)), assertRefused(state));
    assert.equal(writes.length, 0);
  });
}

// --- pools.create: init can resolve an existing pool ---------------------------------

function creatingClient(state) {
  const client = new AquariusClient({ network: "testnet", signer: Keypair.random() });
  const batches = [];
  client.poolCreationFee = async () => ({
    token: TOKENS[0], destination: OWNER, volatile: 1n, stable: 1n, concentrated: 1n,
  });
  const initResult = xdr.ScVal.scvVec([xdr.ScVal.scvBytes(Buffer.alloc(32, 7)), new Address(POOL).toScVal()]);
  client.engine.read = async (_source, buildOp) => {
    const { functionName, args } = buildOp().body.invokeHostFunctionOp.hostFunction.invokeContract;
    if (functionName.toString() !== "batch") return initResult;
    const calls = scValToNative(args[1]).map(([, fn]) => fn);
    return xdr.ScVal.scvVec(calls.map(fn => fn.startsWith("init_") ? initResult : stateValue(state, fn)));
  };
  client.buildBatch = async calls => batches.push(calls);
  return { client, batches };
}

const creation = state => ({
  type: state.type, tokens: [XLM, AQUA], feeBps: 30,
  amounts: state.charged.map(BigInt),
});

for (const state of CASES.accepted.filter(s => s.slippage === undefined)) {
  test(`pools.create accepts ${state.name}`, async () => {
    const { client, batches } = creatingClient(state);
    await client.pools.buildCreate(creation(state));
    assert.equal(scValToNative(batches[0][1].args.at(-1)), BigInt(state.min_shares));
  });
}

for (const state of CASES.refused.filter(s => s.slippage === undefined && s.minted !== "0")) {
  test(`pools.create refuses ${state.name}`, async () => {
    const { client, batches } = creatingClient(state);
    await assert.rejects(client.pools.buildCreate(creation(state)), assertRefused(state));
    assert.equal(batches.length, 0);
  });
}
