import { FeeBumpTransaction, StrKey, Transaction, TransactionBuilder } from "@stellar/stellar-sdk";

import { AquariusError } from "./errors.js";

/** @internal Validate client configuration and offline bids identically. */
export function validateFeeBumpFees(baseFee: string, maxFee: bigint): void {
  if (typeof maxFee !== "bigint" || maxFee <= 0n || maxFee > 1n << 50n) {
    throw new AquariusError("maxFee must be a positive bigint of at most 2^50 stroops");
  }
  if (typeof baseFee !== "string" || !/^[1-9][0-9]{2,9}$/.test(baseFee) || BigInt(baseFee) > 0xffff_ffffn) {
    throw new AquariusError("baseFee must be a decimal string from 100 to 4294967295 stroops");
  }
}

/** @internal Check the fee before asking either signer for a signature. */
export function feeBumpBid(inner: Transaction, baseFee: string, maxFee: bigint): bigint {
  validateFeeBumpFees(baseFee, maxFee);
  const envelope = inner?.toEnvelope();
  if (envelope?.type !== "envelopeTypeTx") {
    throw new AquariusError("Fee bumps require a Stellar v1 inner transaction");
  }
  const { operations, ext, fee } = envelope.v1.tx;
  const count = BigInt(operations.length);
  if (!count) throw new AquariusError("The inner transaction has no operations");
  const resource = ext.type === "sorobanData" ? ext.sorobanData.resourceFee : 0n;
  if (resource < 0n) throw new AquariusError("Invalid Soroban resource fee");
  const bid = BigInt(baseFee);
  if (bid * count < BigInt(fee) - resource) {
    throw new AquariusError("baseFee is below the inner inclusion fee per operation");
  }
  const total = bid * (count + 1n) + resource;
  if (total > maxFee) {
    throw new AquariusError(`Fee bump requires ${total} stroops, above maxFee of ${maxFee}`);
  }
  return total;
}

/**
 * Build an unsigned outer envelope on the signed inner transaction's network.
 * Review the inner transaction first. Supply a G-address, an inclusion bid
 * per operation and a total ceiling, both in stroops. Stellar checks signer
 * thresholds. This function never signs, submits or modifies the input.
 */
export function buildFeeBump(
  signedInner: Transaction, feeSource: string, baseFee: string, maxFee: bigint,
): FeeBumpTransaction {
  const bid = feeBumpBid(signedInner, baseFee, maxFee);
  if (!signedInner.signatures.length || signedInner.signatures.some(s => !s.signature.toBytes().length)) {
    throw new AquariusError("The inner transaction must be signed");
  }
  if (typeof feeSource !== "string" || !StrKey.isValidEd25519PublicKey(feeSource)) {
    throw new AquariusError("feeSource must be a Stellar G-address");
  }
  const outer = TransactionBuilder.buildFeeBumpTransaction(
    feeSource, baseFee, signedInner, signedInner.networkPassphrase,
  );
  if (BigInt(outer.fee) !== bid) throw new AquariusError("Unexpected fee bump bid");
  return outer;
}
