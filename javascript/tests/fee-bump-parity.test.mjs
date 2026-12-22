import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { Transaction, xdr } from "@stellar/stellar-sdk";

import { AquariusError, buildFeeBump } from "../dist/index.js";

const cases = JSON.parse(readFileSync(new URL("../../testdata/fee-bump.json", import.meta.url), "utf8"));

for (const row of cases) {
  test(`offline fee bump: ${row.name}`, () => {
    const inner = new Transaction(row.signed_inner, row.passphrase);
    const payer = row.fee_source, bid = String(row.base_fee), total = BigInt(row.total);
    const outer = buildFeeBump(inner, payer, bid, total);
    assert.equal(inner.toXDR(), row.signed_inner);
    assert.equal(Buffer.from(inner.hash()).toString("hex"), row.inner_hash);
    assert.equal(outer.toXDR(), row.unsigned_outer);
    assert.equal(Buffer.from(outer.hash()).toString("hex"), row.outer_hash);
    assert.equal(BigInt(outer.fee), total);
    assert.throws(() => buildFeeBump(inner, payer, bid, total - 1n), /maxFee/);
    assert.throws(() => buildFeeBump(outer, payer, bid, total), /v1/);
    inner.signatures.length = 0;
    assert.equal(outer.toXDR(), row.unsigned_outer);
    assert.throws(() => buildFeeBump(inner, payer, bid, total), /signed/);
  });
}

test("fee bump rejects invalid amounts, addresses and a rounded-down per-operation bid", () => {
  const row = cases[0], payer = row.fee_source;
  const inner = new Transaction(row.signed_inner, row.passphrase);
  for (const [bid, cap] of [
    ["99", 5000n], ["1e2", 5000n], ["4294967296", 5000n], [100, 5000n],
    ["100", 0n], ["100", 300], ["100", (1n << 50n) + 1n],
  ]) {
    assert.throws(() => buildFeeBump(inner, payer, bid, cap), AquariusError);
  }
  assert.throws(() => buildFeeBump(inner, "invalid", "100", 300n), /G-address/);
  const wire = inner.toEnvelope().toXdrObject();
  wire.v1.tx.fee = 201;
  const changed = new Transaction(xdr.TransactionEnvelope.fromXdrObject(wire), row.passphrase);
  assert.throws(() => buildFeeBump(changed, payer, "100", 1000n), /inclusion/);
  assert.equal(buildFeeBump(changed, payer, "101", 1000n).fee, "303");
});
