import { Address, Transaction, xdr } from "@stellar/stellar-sdk";

import { AquariusError, StaleSimulationError } from "./errors.js";

const WEEK = 604800;
const MONDAY = 345600;
const PREPARATION_TIMEOUT_MS = 30_000;

interface MarketPreparation {
  latest(): Promise<{ sequence: number; closeTime: string }>;
  prepare(close: number, maxTime: number): Promise<{ transaction: Transaction; ledger: number }>;
  entries(keys: xdr.LedgerKey[]): Promise<{
    latestLedger: number;
    entries: { lastModifiedLedgerSeq?: number }[];
  }>;
  wait(ledger: number, timeoutMs: number): Promise<number>;
}

function marketHeads(tx: Transaction, market: string): xdr.LedgerKey[] {
  const wire = tx.toEnvelope();
  if (wire.type !== "envelopeTypeTx" || wire.v1.tx.ext.type !== "sorobanData") {
    throw new AquariusError("Expected a Soroban market transaction");
  }
  const footprint = wire.v1.tx.ext.sorobanData.resources.footprint;
  return [...footprint.readOnly, ...footprint.readWrite].filter(key => {
    if (key.type !== "contractData" || Address.fromScAddress(key.contractData.contract).toString() !== market) return false;
    const value = key.contractData.key;
    if (value.type !== "scvVec") return false;
    const name = value.vec?.[0];
    return name?.type === "scvSymbol" && ["Lane", "PairHead"].includes(name.sym.toString());
  });
}

/** @internal A lane transaction can touch different storage after a head write or a funded week changes. */
export async function prepareMarketVote(market: string, context: MarketPreparation): Promise<string> {
  const deadline = Date.now() + PREPARATION_TIMEOUT_MS;
  for (let attempt = 0; attempt < 25 && Date.now() < deadline; attempt++) {
    const tip = await context.latest();
    const close = Number(tip.closeTime);
    if (!Number.isSafeInteger(close) || close < MONDAY) throw new AquariusError("Invalid market ledger close time");
    const start = MONDAY + Math.floor((close - MONDAY) / WEEK) * WEEK;
    const end = start + WEEK;
    if (close === start || end - close <= 5) {
      await context.wait(tip.sequence, Math.max(1, deadline - Date.now()));
      continue;
    }
    const { transaction, ledger } = await context.prepare(close, end - 1);
    if (ledger !== tip.sequence) continue;
    const keys = marketHeads(transaction, market);
    if (!keys.length) throw new AquariusError("Market simulation omitted its lane and pair heads");
    const snapshot = await context.entries(keys);
    let modified = 0;
    for (const entry of snapshot.entries) {
      if (entry.lastModifiedLedgerSeq === undefined) throw new AquariusError("Market RPC omitted the head modification ledger");
      modified = Math.max(modified, entry.lastModifiedLedgerSeq);
    }
    if (snapshot.latestLedger === ledger && modified < ledger) return transaction.toXDR();
    if (modified >= ledger) await context.wait(modified, Math.max(1, deadline - Date.now()));
  }
  throw new StaleSimulationError("Market voting state kept changing; rebuild the transaction at a later ledger");
}
