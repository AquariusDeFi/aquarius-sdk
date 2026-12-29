/**
 * The value guard of a deposit into a volatile or stable pool.
 *
 * Pool shares are whole numbers: a pool charges the full amounts and rounds
 * the minted shares down, so the part of a deposit below one share stays in
 * the pool. With `supply` existing shares, a deposit worth `minted + f` shares
 * (`0 <= f < 1`) loses the fraction
 * `f * supply / ((supply + minted) * (minted + f))` of what it pays, which is
 * always below `supply / ((supply + minted) * (minted + 1))`.
 */

import { AquariusError } from "./errors.js";

/** The largest part of a deposit that may be lost to share rounding, in basis points. */
const MAX_LOSS_BPS = 100n;

/**
 * @internal From this many minted shares up, the rounding loss is within the
 * limit for any share supply: it is below `1 / (minted + 1)`.
 */
export const SAFE_MINTED_SHARES = 10_000n / MAX_LOSS_BPS - 1n;

/** Whether `lost` is more than the limit allows for a payment of `paid`. */
const exceedsLimit = (lost: bigint, paid: bigint) => lost * 10_000n > paid * MAX_LOSS_BPS;

/**
 * @internal Refuse a deposit that would lose more than the limit to share
 * rounding. `supply` and `reserves` are the pool's before the deposit.
 */
export function checkDepositValue(deposit: {
  type: string;
  /** Amounts the pool would charge, in sorted-token order. */
  amounts: bigint[];
  /** Shares the pool would mint. */
  minted: bigint;
  supply: bigint;
  reserves: bigint[];
}): void {
  const { type, amounts, minted, supply, reserves } = deposit;
  if (supply === 0n) return; // the first deposit owns the whole pool
  const mayExceedLimit = (shares: bigint) =>
    exceedsLimit(supply, (supply + shares) * (shares + 1n));

  if (!mayExceedLimit(minted)) return;
  // A volatile pool charges both tokens in the pool ratio, so what the minted
  // shares redeem is comparable with the payment token by token. A stable pool
  // takes any ratio and charges an imbalance fee, so there the bound decides.
  if (type === "volatile" && !amounts.some((paid, i) =>
    exceedsLimit(paid * supply - minted * reserves[i], paid * (supply + minted)))) return;

  let advice = "";
  if (minted > 0n) {
    let enough = minted;
    while (mayExceedLimit(enough)) enough++;
    advice = `; try about ${(enough + minted - 1n) / minted} times as much`;
  }
  throw new AquariusError(`Deposit too small for this pool${advice}.`);
}

/**
 * @internal The minimum shares a deposit accepts: the estimate reduced by
 * `slippage`, but never below the count that keeps the rounding loss within
 * the limit. An estimate under that count is accepted only in full.
 */
export function minimumShares(estimated: bigint, slippage: number): bigint {
  const reduced = (estimated * BigInt(Math.round((1 - slippage) * 10_000))) / 10_000n;
  const floor = estimated < SAFE_MINTED_SHARES ? estimated : SAFE_MINTED_SHARES;
  return reduced > floor ? reduced : floor;
}
