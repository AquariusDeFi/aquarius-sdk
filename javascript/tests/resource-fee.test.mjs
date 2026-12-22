// Resource-fee and instruction headroom tests on a fake RPC server — no network.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  Account,
  FeeBumpTransaction,
  Keypair,
  Networks,
  Operation,
  SorobanDataBuilder,
  StrKey,
  TransactionBuilder,
  rpc,
  xdr,
} from "@stellar/stellar-sdk";

import { AquariusClient } from "../dist/index.js";
import { authorizedInvocation, sourceAccountEntry } from "../dist/authorization.js";
import { AquariusError, RestoreRequiredError, TxTimeoutError, UserRejectedError } from "../dist/errors.js";
import { SubmitEngine, withResourceFeeHeadroom } from "../dist/submit.js";

const PASSPHRASE = Networks.TESTNET;
const KEYPAIR = Keypair.random();
const CONTRACT = StrKey.encodeContract(Buffer.alloc(32, 1));
const BASE_FEE = 100;
const RESOURCE_FEE = 105_273; // a production swap's declared fee (with 15% headroom), 2026-09-25
// A production swap that failed on-chain with RESOURCE_LIMIT_EXCEEDED, 2026-09-25:
// 5_546_000 instructions declared from simulation, 5_546_342 used.
const INSTRUCTIONS = 5_546_000;
// Mainnet CONFIG_SETTING_CONTRACT_COMPUTE_V0, 2026-09-25.
const TX_MAX_INSTRUCTIONS = 400_000_000;
const FEE_RATE_PER_INSTRUCTIONS_INCREMENT = 7;

const transactionData = (resourceFee, instructions = 0) =>
  new SorobanDataBuilder()
    .setResourceFee(resourceFee)
    .setResources(instructions, 0, 0)
    .build()
    .toXDR("base64");

/** The network's non-refundable fee for declared instructions. */
const computeFee = instructions =>
  Math.ceil((instructions * FEE_RATE_PER_INSTRUCTIONS_INCREMENT) / 10_000);

const success = {
  id: "1",
  latestLedger: 1,
  transactionData: transactionData(RESOURCE_FEE),
  minResourceFee: String(RESOURCE_FEE),
  results: [{ auth: [], xdr: xdr.ScVal.scvVoid().toXDR("base64") }],
};

const simulatedWith = (instructions, resourceFee = RESOURCE_FEE) => ({
  ...success,
  transactionData: transactionData(resourceFee, instructions),
});

const restoreNeeded = restoreFee => ({
  ...success,
  restorePreamble: {
    transactionData: transactionData(1), // differs: minResourceFee must win
    minResourceFee: String(restoreFee),
  },
});

/** Scripted simulations; submissions are recorded and confirm at once. */
class FakeServer {
  constructor(simulations, txMaxInstructions = TX_MAX_INSTRUCTIONS) {
    this.simulations = [...simulations];
    this.submitted = [];
    this.txMaxInstructions = txMaxInstructions;
    this.configReads = 0;
  }

  async getAccount(accountId) {
    return new Account(accountId, "100");
  }

  async getLedgerEntries() {
    this.configReads += 1;
    const compute = new xdr.ConfigSettingContractComputeV0({
      ledgerMaxInstructions: xdr.Int64.fromString("580000000"),
      txMaxInstructions: xdr.Int64.fromString(String(this.txMaxInstructions)),
      feeRatePerInstructionsIncrement: xdr.Int64.fromString(
        String(FEE_RATE_PER_INSTRUCTIONS_INCREMENT),
      ),
      txMemoryLimit: 41_943_040,
    });
    const val = xdr.LedgerEntryData.configSetting(
      xdr.ConfigSettingEntry.configSettingContractComputeV0(compute),
    );
    return { entries: [{ val }], latestLedger: 1 };
  }

  async simulateTransaction() {
    return rpc.parseRawSimulation(this.simulations.shift());
  }

  async sendTransaction(tx) {
    this.submitted.push(tx);
    return { status: "PENDING", hash: Buffer.from(tx.hash()).toString("hex") };
  }

  async pollTransaction() {
    return { status: rpc.Api.GetTransactionStatus.SUCCESS, returnValue: undefined };
  }
}

const invoke = () =>
  Operation.invokeContractFunction({ contract: CONTRACT, function: "swap", args: [] });

async function prepareWith(headroom, simulations = [success], instructionHeadroom = undefined) {
  const server = new FakeServer(simulations);
  const engine = new SubmitEngine(
    server,
    PASSPHRASE,
    String(BASE_FEE),
    null,
    headroom,
    instructionHeadroom,
  );
  const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
  return { tx, server };
}

const resourceFeeOf = tx =>
  Number(tx.toEnvelope().v1.tx.ext.sorobanData.resourceFee);

const instructionsOf = tx =>
  tx.toEnvelope().v1.tx.ext.sorobanData.resources.instructions;

test("default headroom raises the resource fee and the total fee by 50%", async () => {
  const { tx } = await prepareWith(undefined);
  const extra = Math.ceil(RESOURCE_FEE * 0.5); // 52_637
  assert.equal(resourceFeeOf(tx), RESOURCE_FEE + extra);
  assert.equal(Number(tx.fee), BASE_FEE + RESOURCE_FEE + extra); // inclusion fee unchanged
});

test("custom headroom is applied", async () => {
  const { tx } = await prepareWith(0.3);
  const extra = Math.ceil(RESOURCE_FEE * 0.3); // 31_582
  assert.equal(resourceFeeOf(tx), RESOURCE_FEE + extra);
  assert.equal(Number(tx.fee), BASE_FEE + RESOURCE_FEE + extra);
});

test("zero headroom keeps the simulated resource fee", async () => {
  const { tx } = await prepareWith(0);
  assert.equal(resourceFeeOf(tx), RESOURCE_FEE);
  assert.equal(Number(tx.fee), BASE_FEE + RESOURCE_FEE);
});

test("the client passes resourceFeeHeadroom to the engine", () => {
  const client = new AquariusClient({ network: "testnet", resourceFeeHeadroom: 0.25 });
  assert.equal(client.engine.resourceFeeHeadroom, 0.25);
  assert.equal(new AquariusClient({ network: "testnet" }).engine.resourceFeeHeadroom, 0.5);
  assert.equal(
    new AquariusClient({ network: "testnet", resourceFeeHeadroom: undefined }).engine.resourceFeeHeadroom,
    0.5,
  );
});

for (const invalid of [-0.1, Number.NaN, Number.POSITIVE_INFINITY, "0.5", null]) {
  test(`invalid headroom is rejected: ${String(invalid)}`, () => {
    const expected = error =>
      error instanceof AquariusError && /resourceFeeHeadroom/.test(error.message);
    assert.throws(() => new SubmitEngine(new FakeServer([]), PASSPHRASE, "100", null, invalid), expected);
    assert.throws(
      () => new AquariusClient({ network: "testnet", resourceFeeHeadroom: invalid }),
      expected,
    );
  });
}

test("the restore transaction gets the same headroom on its minimum resource fee", async () => {
  const restoreFee = 20_001;
  const { tx, server } = await prepareWith(undefined, [restoreNeeded(restoreFee), success]);

  assert.equal(server.submitted.length, 1);
  const restore = server.submitted[0];
  assert.equal(restore.operations[0].type, "restoreFootprint");
  const extra = Math.ceil(restoreFee * 0.5); // 10_001
  assert.equal(resourceFeeOf(restore), restoreFee + extra);
  assert.equal(Number(restore.fee), BASE_FEE + restoreFee + extra);
  assert.ok(KEYPAIR.verify(restore.hash(), restore.signatures[0].signature)); // signed final fee

  assert.equal(resourceFeeOf(tx), RESOURCE_FEE + Math.ceil(RESOURCE_FEE * 0.5));
});

test("the signed envelope carries the raised fee", async () => {
  const { tx } = await prepareWith(undefined);
  const server = new FakeServer([]);
  const engine = new SubmitEngine(server, PASSPHRASE, String(BASE_FEE));
  await engine.signAndSubmit(tx, KEYPAIR);
  const signed = server.submitted[0];
  assert.equal(signed.fee, tx.fee);
  assert.equal(resourceFeeOf(signed), resourceFeeOf(tx));
  assert.ok(KEYPAIR.verify(signed.hash(), signed.signatures[0].signature));
});

test("headroom is capped so the total fee fits in uint32", async () => {
  const { tx: bare } = await prepareWith(0);
  const raised = withResourceFeeHeadroom(bare, 1e12, PASSPHRASE);
  assert.equal(Number(raised.fee), 4_294_967_295);
  assert.equal(resourceFeeOf(raised), 4_294_967_295 - BASE_FEE);
});

const UINT32_MAX = 4_294_967_295n;
const LARGE_FEE = 6_113_727_371n;
const LIMIT = 50_000_000_000n;
const highFee = (fee = LARGE_FEE, instructions = 0) => ({
  ...simulatedWith(instructions, fee),
  minResourceFee: String(fee),
});
const limitedEngine = (server, limit = LIMIT, headroom = 0.5) =>
  new SubmitEngine(server, PASSPHRASE, String(BASE_FEE), null, headroom, undefined, { maxFee: limit });

const wallet = (key, passphrase = PASSPHRASE) => ({
  publicKey: () => key.publicKey(),
  sign(raw) {
    const tx = TransactionBuilder.fromXDR(raw, passphrase);
    tx.sign(key);
    return tx.toXDR();
  },
});

test("fee bumps validate a positive cap, inclusion fee and signing accounts", () => {
  const config = { network: "testnet", signer: KEYPAIR, feeBump: { maxFee: LIMIT } };
  assert.equal(new AquariusClient(config).engine.feeBump.maxFee, LIMIT);
  assert.ok(new AquariusClient({ ...config, network: "mainnet" }).engine.usesFeeBump);
  assert.equal(new AquariusClient({ network: "testnet" }).engine.usesFeeBump, false);
  assert.ok(new AquariusClient({ ...config, signer: undefined }).engine.usesFeeBump);
  for (const maxFee of [undefined, 0n, -1n, (1n << 50n) + 1n, 100, "100"]) {
    assert.throws(() => new AquariusClient({ ...config, feeBump: { maxFee } }), AquariusError);
  }
  for (const baseFee of ["0", "99", "4294967296", "1.5", 100]) {
    assert.throws(() => new AquariusClient({ ...config, baseFee }), AquariusError);
  }
  for (const signer of [null, {}, "bad", Keypair.fromPublicKey(KEYPAIR.publicKey())]) {
    assert.throws(() => new AquariusClient({ ...config, signer }), AquariusError);
    assert.throws(() => new AquariusClient({
      ...config, feeBump: { maxFee: LIMIT, feeSource: signer },
    }), AquariusError);
  }
});

test("unsigned builds stay ordinary and never prompt a sponsor or submit a restore", async () => {
  const feeSource = { publicKey: () => KEYPAIR.publicKey(), sign: () => assert.fail() };
  const server = new FakeServer([highFee(), restoreNeeded(50_000), success]);
  const engine = new SubmitEngine(server, PASSPHRASE, "100", null, 0, 0, { maxFee: LIMIT, feeSource });
  const build = () => engine.prepare(KEYPAIR.publicKey(), invoke);
  await assert.rejects(build(), /uint32/);
  await assert.rejects(build(), error =>
    error instanceof RestoreRequiredError &&
    TransactionBuilder.fromXDR(error.restoreTransactionXdr, PASSPHRASE).signatures.length === 0);
  const ordinary = await build();
  assert.equal(ordinary.signatures.length, 0);
  assert.equal(Number(ordinary.fee), RESOURCE_FEE + BASE_FEE);
  assert.equal(server.submitted.length, 0);
});

for (const passphrase of [Networks.TESTNET, Networks.PUBLIC]) {
  for (const external of [false, true]) {
    test(`sponsored fee bumps on ${passphrase}, wallet=${external}`, async () => {
      const sponsor = Keypair.random();
      const signer = external ? wallet(KEYPAIR, passphrase) : KEYPAIR;
      const feeSource = external ? wallet(sponsor, passphrase) : sponsor;
      const server = new FakeServer([success]);
      const config = { maxFee: 200_000n, feeSource };
      const engine = new SubmitEngine(server, passphrase, "100", null, 0, 0, config);
      config.maxFee = 1n;
      config.feeSource = KEYPAIR;
      const inner = await engine.prepare(KEYPAIR.publicKey(), invoke, signer);
      const response = await engine.signAndSubmit(inner, signer);
      const [outer] = server.submitted;
      assert.equal(outer.feeSource, sponsor.publicKey());
      assert.equal(outer.innerTransaction.source, KEYPAIR.publicKey());
      assert.equal(outer.innerTransaction.fee, "0");
      assert.equal(Number(outer.fee), RESOURCE_FEE + 2 * BASE_FEE);
      assert.ok(sponsor.verify(outer.hash(), outer.signatures[0].signature));
      assert.ok(KEYPAIR.verify(inner.hash(), outer.innerTransaction.signatures[0].signature));
      assert.equal(inner.signatures.length, 0);
      assert.equal(response.txHash, Buffer.from(outer.hash()).toString("hex"));
    });
  }
}

test("the ordinary uint32 boundary encodes exactly and a higher minimum is refused", async () => {
  const maximum = UINT32_MAX - BigInt(BASE_FEE);
  const { tx } = await prepareWith(0, [highFee(maximum)]);
  assert.equal(BigInt(tx.fee), UINT32_MAX);
  assert.equal(resourceFeeOf(tx), Number(maximum));
  for (const headroom of [0, 0.5]) {
    await assert.rejects(prepareWith(headroom, [highFee(maximum + 1n)]), AquariusError);
    await assert.rejects(prepareWith(headroom, [restoreNeeded(maximum + 1n)]), AquariusError);
  }
});

test("fee bump preserves client authorization, instructions and both signatures", async () => {
  const sim = highFee(LARGE_FEE, INSTRUCTIONS);
  const auth = fn => sourceAccountEntry(authorizedInvocation(CONTRACT, fn, []));
  sim.results = [{ ...success.results[0], auth: [auth("other").toXDR("base64")] }];
  const op = Operation.invokeContractFunction({
    contract: CONTRACT, function: "swap", args: [], auth: [auth("swap")],
  });
  const server = new FakeServer([sim]);
  server.sendTransaction = async tx => {
    server.submitted.push(tx);
    return { status: "PENDING", hash: Buffer.from(tx.hash()).toString("hex") };
  };
  const engine = limitedEngine(server);
  const tx = await engine.prepare(KEYPAIR.publicKey(), () => op, KEYPAIR);
  const result = await engine.signAndSubmit(tx, KEYPAIR);
  const outer = TransactionBuilder.fromXDR(server.submitted[0].toXDR(), PASSPHRASE);
  assert.ok(outer instanceof FeeBumpTransaction);
  assert.equal(outer.feeSource, KEYPAIR.publicKey());
  const inner = outer.innerTransaction;
  assert.equal(inner.fee, "0");
  assert.deepEqual(inner.toEnvelope().v1.tx.operations[0].toXDR(), op.toXDR());
  const cpu = INSTRUCTIONS + Math.ceil(INSTRUCTIONS * 0.25);
  const required = Number(LARGE_FEE) + computeFee(cpu) - computeFee(INSTRUCTIONS);
  assert.equal(instructionsOf(inner), cpu);
  assert.equal(resourceFeeOf(inner), Math.ceil(required * 1.5));
  assert.equal(Number(outer.fee), resourceFeeOf(inner) + 2 * BASE_FEE);
  assert.equal(result.txHash, Buffer.from(outer.hash()).toString("hex"));
  for (const envelope of [inner, outer]) {
    assert.ok(KEYPAIR.verify(envelope.hash(), envelope.signatures[0].signature));
  }
});

test("only optional headroom can be reduced to fit the fee bump limit", async () => {
  const limit = LARGE_FEE + 2n * BigInt(BASE_FEE);
  const server = new FakeServer([highFee(LARGE_FEE, INSTRUCTIONS), highFee()]);
  const engine = limitedEngine(server, limit);
  const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
  assert.equal(instructionsOf(tx), INSTRUCTIONS);
  assert.equal(resourceFeeOf(tx), Number(LARGE_FEE));
  await assert.rejects(engine.signAndSubmit(tx, Keypair.random()), AquariusError);
  await assert.rejects(
    limitedEngine(server, limit - 1n).prepare(KEYPAIR.publicKey(), invoke, KEYPAIR),
    AquariusError,
  );
  assert.equal(server.submitted.length, 0);
  await engine.signAndSubmit(tx, KEYPAIR);
  assert.equal(BigInt(server.submitted[0].fee), limit);
});

test("both inclusion bids must fit before signing, even if an ordinary fee would fit", async () => {
  const source = { publicKey: () => KEYPAIR.publicKey(), sign: () => assert.fail() };
  const server = new FakeServer([highFee(UINT32_MAX - BigInt(BASE_FEE), INSTRUCTIONS)]);
  const engine = limitedEngine(server, UINT32_MAX + 1n);
  await assert.rejects(engine.prepare(KEYPAIR.publicKey(), invoke, source), /maxFee/);
  const classic = await engine.buildTransaction(KEYPAIR.publicKey(), Operation.manageData({ name: "test", value: "x" }));
  await assert.rejects(limitedEngine(server, 199n).signAndSubmit(classic, source), /maxFee/);
  await limitedEngine(server, 200n).signAndSubmit(classic, KEYPAIR);
  assert.equal(server.submitted.length, 1);
  assert.equal(server.submitted[0].fee, "200");
});

test("automatic restores and small calls each use their own fee bump", async () => {
  const server = new FakeServer([restoreNeeded(LARGE_FEE), highFee(3_000_000_000n), success]);
  const engine = limitedEngine(server);
  for (let i = 0; i < 2; i++) {
    await engine.signAndSubmit(await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR), KEYPAIR);
  }
  const [restore, bumped, small] = server.submitted;
  assert.equal(restore.innerTransaction.operations[0].type, "restoreFootprint");
  assert.equal(resourceFeeOf(restore.innerTransaction), Math.ceil(Number(LARGE_FEE) * 1.5));
  assert.equal(resourceFeeOf(bumped.innerTransaction), 4_500_000_000);
  assert.equal(small.innerTransaction.fee, "0");
  assert.equal(Number(small.fee), 2 * BASE_FEE + Math.ceil(RESOURCE_FEE * 1.5));
});

test("inner txBadSeq rebuilds and signs both envelopes at the new sequence", async () => {
  const server = new FakeServer([highFee()]);
  server.getAccount = async id => new Account(id, server.submitted.length ? "105" : "100");
  server.sendTransaction = async tx => {
    server.submitted.push(tx);
    return server.submitted.length === 1 ? {
      status: "ERROR", hash: Buffer.from(tx.hash()).toString("hex"),
      errorResult: { result: {
        type: "txFeeBumpInnerFailed",
        innerResultPair: {
          transactionHash: xdr.Hash.fromXdrObject(tx.innerTransaction.hash()),
          result: { result: { type: "txBadSeq" } },
        },
      } },
    } : { status: "PENDING", hash: Buffer.from(tx.hash()).toString("hex") };
  };
  const engine = limitedEngine(server);
  const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
  const result = await engine.signAndSubmit(tx, KEYPAIR);
  const [first, second] = server.submitted;
  assert.equal(first.innerTransaction.sequence, "101");
  assert.equal(second.innerTransaction.sequence, "106");
  assert.equal(second.fee, first.fee);
  assert.equal(result.txHash, Buffer.from(second.hash()).toString("hex"));
  for (const envelope of [second.innerTransaction, second]) {
    assert.equal(envelope.signatures.length, 1);
    assert.ok(KEYPAIR.verify(envelope.hash(), envelope.signatures[0].signature));
  }
});

for (const mode of ["wrong hash", "missing hash", "ordinary envelope"]) {
  test(`unrelated inner txBadSeq never requests another signature: ${mode}`, async () => {
    const server = new FakeServer([success]);
    let expected;
    server.sendTransaction = async tx => {
      server.submitted.push(tx);
      expected = Buffer.from(tx.hash()).toString("hex");
      return {
        status: "ERROR", hash: expected,
        errorResult: { result: {
          type: "txFeeBumpInnerFailed",
          innerResultPair: {
            transactionHash: mode === "missing hash" ? undefined : xdr.Hash.fromXdrObject(tx.hash()),
            result: { result: { type: "txBadSeq" } },
          },
        } },
      };
    };
    const engine = mode === "ordinary envelope"
      ? new SubmitEngine(server, PASSPHRASE, "100")
      : limitedEngine(server);
    const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
    await assert.rejects(engine.signAndSubmit(tx, KEYPAIR), error =>
      error instanceof AquariusError && error.txHash === expected && /different inner/.test(error.message));
    assert.equal(server.submitted.length, 1);
  });
}

for (const change of ["inner", "outer", "inner signatures", "account", "empty", "declined", "malformed", "unwrapped"]) {
  test(`a fee bump rejects wallet changes before submission: ${change}`, async () => {
    const server = new FakeServer([success]);
    const signer = wallet(KEYPAIR);
    const payer = Keypair.random();
    const feeSource = wallet(payer);
    const engine = new SubmitEngine(server, PASSPHRASE, "100", null, 0, 0, { maxFee: LIMIT, feeSource });
    const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, signer);
    let sponsorPrompts = 0;
    if (change === "inner") signer.sign = raw => {
      const wire = xdr.TransactionEnvelope.fromXDR(raw, "base64").toXdrObject();
      wire.v1.tx.seqNum++;
      return wallet(KEYPAIR).sign(xdr.TransactionEnvelope.fromXdrObject(wire).toXDR("base64"));
    };
    feeSource.sign = raw => {
      sponsorPrompts++;
      if (change === "declined") throw new Error("cancelled_by_user");
      if (change === "account") signer.publicKey = () => payer.publicKey();
      if (change === "empty") return raw;
      if (change === "malformed") return "invalid";
      if (change === "unwrapped") return TransactionBuilder.fromXDR(raw, PASSPHRASE).innerTransaction.toXDR();
      const wire = xdr.TransactionEnvelope.fromXDR(raw, "base64").toXdrObject();
      if (change === "outer") wire.feeBump.tx.fee++;
      if (change === "inner signatures") wire.feeBump.tx.innerTx.v1.signatures = [];
      return wallet(payer).sign(xdr.TransactionEnvelope.fromXdrObject(wire).toXDR("base64"));
    };
    await assert.rejects(engine.signAndSubmit(tx, signer),
      change === "declined" ? UserRejectedError : AquariusError);
    assert.equal(sponsorPrompts, change === "inner" ? 0 : 1);
    assert.equal(server.submitted.length, 0);
  });
}

test("fee bump checks network, pinned sponsor and fee cap before either signature", async () => {
  const signer = { publicKey: () => KEYPAIR.publicKey(), sign: () => assert.fail() };
  const payer = Keypair.random();
  const feeSource = { publicKey: () => payer.publicKey(), sign: () => assert.fail() };
  const server = new FakeServer([success, highFee(200_000n)]);
  const config = { maxFee: 200_000n, feeSource };
  const engine = new SubmitEngine(server, PASSPHRASE, "100", null, 0, 0, config);
  const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, signer);
  config.maxFee = LIMIT;
  await assert.rejects(engine.prepare(KEYPAIR.publicKey(), invoke, signer), /maxFee/);
  const wrongNetwork = TransactionBuilder.fromXDR(tx.toXDR(), Networks.PUBLIC);
  await assert.rejects(engine.signAndSubmit(wrongNetwork, signer), /network/);
  feeSource.publicKey = () => KEYPAIR.publicKey();
  await assert.rejects(engine.signAndSubmit(tx, signer), /changed/);
  assert.equal(server.submitted.length, 0);
});

for (const problem of ["lost answer", "wrong hash", "wrong receipt", "wrong envelope", "timeout then bad sequence"]) {
  test(`fee bump preserves the outer hash after ${problem}`, async () => {
    const server = new FakeServer([success]);
    let expected;
    server.sendTransaction = async tx => {
      server.submitted.push(tx);
      expected ??= Buffer.from(tx.hash()).toString("hex");
      if (problem === "lost answer") throw new Error("not connected");
      if (problem === "wrong hash") {
        return { status: "PENDING", hash: Buffer.from(tx.innerTransaction.hash()).toString("hex") };
      }
      if (server.submitted.length > 1) {
        return { status: "ERROR", hash: expected, errorResult: { result: { type: "txBadSeq" } } };
      }
      return { status: "PENDING", hash: expected };
    };
    server.pollTransaction = async hash => {
      assert.equal(hash, expected);
      if (problem === "wrong envelope") {
        return { status: "SUCCESS", txHash: hash, envelopeXdr: server.submitted[0].innerTransaction.toEnvelope() };
      }
      return problem === "wrong receipt"
        ? { status: "SUCCESS", txHash: "another" }
        : { status: "NOT_FOUND" };
    };
    const engine = limitedEngine(server);
    const tx = await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
    const timedOut = problem === "timeout then bad sequence";
    await assert.rejects(engine.signAndSubmit(tx, KEYPAIR), error =>
      error instanceof (timedOut ? TxTimeoutError : AquariusError) && error.txHash === expected);
    assert.equal(server.submitted.length, timedOut ? 2 : 1);
    if (timedOut) assert.equal(server.submitted[0].toXDR(), server.submitted[1].toXDR());
  });
}

test("default instruction headroom raises the instructions by 25%", async () => {
  const { tx, server } = await prepareWith(0, [simulatedWith(INSTRUCTIONS)]);
  const declared = INSTRUCTIONS + Math.ceil(INSTRUCTIONS * 0.25); // 6_932_500
  const extraFee = computeFee(declared) - computeFee(INSTRUCTIONS); // 970
  assert.equal(instructionsOf(tx), declared);
  assert.equal(resourceFeeOf(tx), RESOURCE_FEE + extraFee);
  assert.equal(Number(tx.fee), BASE_FEE + RESOURCE_FEE + extraFee);
  assert.equal(server.configReads, 1);
});

test("custom instruction headroom is applied before the fee headroom", async () => {
  const { tx } = await prepareWith(undefined, [simulatedWith(INSTRUCTIONS)], 0.1);
  const declared = INSTRUCTIONS + Math.ceil(INSTRUCTIONS * 0.1);
  const raisedFee = RESOURCE_FEE + computeFee(declared) - computeFee(INSTRUCTIONS);
  assert.equal(instructionsOf(tx), declared);
  assert.equal(resourceFeeOf(tx), raisedFee + Math.ceil(raisedFee * 0.5));
});

test("zero instruction headroom keeps the simulated instructions", async () => {
  const { tx, server } = await prepareWith(0, [simulatedWith(INSTRUCTIONS)], 0);
  assert.equal(instructionsOf(tx), INSTRUCTIONS);
  assert.equal(resourceFeeOf(tx), RESOURCE_FEE);
  assert.equal(server.configReads, 0);
});

test("the client passes instructionHeadroom to the engine", () => {
  const client = new AquariusClient({ network: "testnet", instructionHeadroom: 0.5 });
  assert.equal(client.engine.instructionHeadroom, 0.5);
  assert.equal(new AquariusClient({ network: "testnet" }).engine.instructionHeadroom, 0.25);
});

for (const invalid of [-0.1, Number.NaN, Number.POSITIVE_INFINITY, "0.25", null]) {
  test(`invalid instruction headroom is rejected: ${String(invalid)}`, () => {
    const expected = error =>
      error instanceof AquariusError && /instructionHeadroom/.test(error.message);
    assert.throws(
      () => new SubmitEngine(new FakeServer([]), PASSPHRASE, "100", null, undefined, invalid),
      expected,
    );
    assert.throws(
      () => new AquariusClient({ network: "testnet", instructionHeadroom: invalid }),
      expected,
    );
  });
}

test("instruction headroom is capped at the network limit", async () => {
  const simulated = 350_000_000;
  const { tx } = await prepareWith(0, [simulatedWith(simulated)]);
  assert.equal(instructionsOf(tx), TX_MAX_INSTRUCTIONS);
  assert.equal(
    resourceFeeOf(tx),
    RESOURCE_FEE + computeFee(TX_MAX_INSTRUCTIONS) - computeFee(simulated),
  );
});

test("the raised resource fee covers the network fee for the raised instructions", async () => {
  // The simulated fee is the non-refundable part (compute plus everything
  // else) plus the refundable part; only compute depends on instructions.
  const otherNonRefundable = 40_000;
  const refundable = 60_000;
  for (const simulated of [1, 9_999, INSTRUCTIONS, 123_456_789]) {
    const simulatedFee = otherNonRefundable + computeFee(simulated) + refundable;
    const { tx } = await prepareWith(0, [simulatedWith(simulated, simulatedFee)]);
    const networkFee = otherNonRefundable + computeFee(instructionsOf(tx)) + refundable;
    assert.ok(instructionsOf(tx) > simulated);
    assert.ok(resourceFeeOf(tx) >= networkFee);
  }
});

test("the network compute settings are read once per engine", async () => {
  const server = new FakeServer([simulatedWith(INSTRUCTIONS), simulatedWith(INSTRUCTIONS)]);
  const engine = new SubmitEngine(server, PASSPHRASE, String(BASE_FEE));
  await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
  await engine.prepare(KEYPAIR.publicKey(), invoke, KEYPAIR);
  assert.equal(server.configReads, 1);
});

test("signed envelopes and unsigned XDR carry the raised instructions", async () => {
  const { tx } = await prepareWith(undefined, [simulatedWith(INSTRUCTIONS)]);
  const declared = instructionsOf(tx);
  assert.equal(declared, INSTRUCTIONS + Math.ceil(INSTRUCTIONS * 0.25));
  assert.equal(instructionsOf(TransactionBuilder.fromXDR(tx.toXDR(), PASSPHRASE)), declared);

  let seen;
  const wallet = {
    publicKey: () => KEYPAIR.publicKey(),
    sign: txXdr => {
      seen = TransactionBuilder.fromXDR(txXdr, PASSPHRASE);
      seen.sign(KEYPAIR);
      return seen.toXDR();
    },
  };
  for (const signer of [KEYPAIR, wallet]) {
    const server = new FakeServer([]);
    const engine = new SubmitEngine(server, PASSPHRASE, String(BASE_FEE));
    await engine.signAndSubmit(TransactionBuilder.fromXDR(tx.toXDR(), PASSPHRASE), signer);
    const signed = server.submitted[0];
    assert.equal(instructionsOf(signed), declared);
    assert.equal(resourceFeeOf(signed), resourceFeeOf(tx));
    assert.ok(KEYPAIR.verify(signed.hash(), signed.signatures[0].signature));
  }
  assert.equal(instructionsOf(seen), declared);
});
