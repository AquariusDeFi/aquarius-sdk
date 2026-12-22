import { Buffer } from "buffer";
import { FeeBumpTransaction, Keypair, Transaction, TransactionBuilder } from "@stellar/stellar-sdk";

import { AquariusError, UserRejectedError, isUserRejection } from "./errors.js";

/**
 * Anything that can identify an account and sign a transaction envelope.
 * A stellar-sdk Keypair satisfies this structurally; wallet adapters provide
 * the XDR-signing form. Raw secret strings are never accepted.
 */
export type Signer = {
  publicKey(): string;
  /** Optional detached Soroban authorization support. Omit for transaction-only wallets. */
  signAuthEntry?(entryXdr: string): Promise<string> | string;
} & ({ secret(): string } | { sign(txXdr: string): Promise<string> | string });

/** @internal */
export async function signTransaction<T extends Transaction | FeeBumpTransaction>(
  signer: Signer,
  tx: T,
  passphrase: string,
): Promise<T> {
  try {
    if ("secret" in signer && typeof signer.secret === "function") {
      tx.sign(Keypair.fromSecret(signer.secret()));
      return tx;
    }
    const signedXdr = await (signer as { sign(xdr: string): Promise<string> | string }).sign(
      tx.toXDR(),
    );
    let signed: Transaction | FeeBumpTransaction;
    try {
      if (typeof signedXdr !== "string") throw new TypeError();
      signed = TransactionBuilder.fromXDR(signedXdr, passphrase);
    } catch {
      throw new AquariusError("The wallet returned an invalid transaction envelope");
    }
    if (signed.toEnvelope().type !== tx.toEnvelope().type) {
      throw new AquariusError("The wallet changed the transaction envelope type");
    }
    return signed as T;
  } catch (error) {
    if (isUserRejection(error)) {
      throw new UserRejectedError("Transaction cancelled by the user");
    }
    throw error;
  }
}

/** @internal Check both sides of a fee bump before giving the envelope to
 * the next signer or to RPC. The outer hash binds all inner signatures too. */
export async function signChecked<T extends Transaction | FeeBumpTransaction>(
  signer: Signer,
  tx: T,
  passphrase: string,
): Promise<T> {
  const account = tx instanceof FeeBumpTransaction ? tx.feeSource : tx.source;
  if (signer.publicKey() !== account || tx.networkPassphrase !== passphrase) {
    throw new AquariusError("The signer or network does not match the transaction");
  }
  const expected = Buffer.from(tx.signatureBase());
  const signed = await signTransaction(signer, tx, passphrase);
  if (signer.publicKey() !== account || !expected.equals(Buffer.from(signed.signatureBase()))) {
    throw new AquariusError("The wallet changed the transaction or signing account");
  }
  if (!signed.signatures.length || signed.signatures.some(s => !s.signature.toBytes().length)) {
    throw new AquariusError("The wallet returned an unsigned transaction");
  }
  return signed;
}
