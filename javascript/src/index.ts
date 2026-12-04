/**
 * @aquariusdefi/sdk — the TypeScript SDK for the Aquarius protocol on Stellar.
 *
 * Swaps (quote/execute in both modes), pools, liquidity, and rewards,
 * with trustline and friendbot helpers, typed errors, and escape hatches.
 */

export { Asset, XLM } from "./assets.js";
export { authorizedInvocation, sourceAccountEntry } from "./authorization.js";
export {
  AquariusClient,
  type AquariusConfig,
  type ClaimKind,
  type CreatePoolParams,
  type CreatePoolResult,
  type IncentivesConfig,
  type PoolCreationFee,
  type ProviderFeeConfig,
  type OnchainLimitOrderParams,
  type Quote,
  type QuoteParams,
  type Receipt,
  type SwapOptions,
} from "./client.js";
export { batchCallScVal, type BatchCall } from "./batch.js";
export type { Signer } from "./signer.js";
export { FeeCollector, type ClaimedFees } from "./collector.js";
export {
  VotingClient,
  type VotingContracts,
  type MarketLane,
  type MarketAllocation,
  type ProposalType,
  type AssetAction,
  type Ballot,
  type BallotLimit,
  type BallotRecord,
  type ProposalTally,
  type DaoEpoch,
  type DaoProposal,
} from "./voting.js";
export type { CreateLockParams } from "./locker.js";
export {
  DELEGATION_FRACTION_DENOMINATOR,
  type DelegateParams,
  type IceProxy,
  type UndelegateParams,
} from "./delegation.js";
export { ApiClient, parseFindPathResponse } from "./api.js";
export type {
  FindPathRequest,
  FindPathResponse,
  FindPathSplitPart,
  FindPathSplitRequest,
  FindPathSplitResponse,
  ParsedRoute,
} from "./api.js";
export { NETWORKS, type NetworkConfig } from "./networks.js";
export {
  LimitOrder,
  LimitOrderConfig,
  LimitOrderRecord,
  OnchainLimitOrder,
  PreparedLimitOrderFill,
  buildOnchainPlacementArgs,
  fillParameters,
  parseLimitOrderRecord,
  routeScValFromSwapChain,
  validateAuthorizationTree,
  validateFillReceipt,
  validateOnchainLimitOrderDraft,
  type LimitOrderConfigInput,
  type SettlementRouteFormat,
  type LimitOrderFillReceipt,
  type LimitOrderFillResult,
  type LimitOrderPage,
  type LimitOrderStatus,
  type OnchainLimitOrderActions,
  type OnchainLimitOrderDraftPayload,
  type OnchainLimitOrderReceipt,
  type ValidateOnchainDraftContext,
} from "./limit-orders.js";
export {
  ConcentratedDepositEstimate,
  Pool,
  PoolQuote,
  sortTokenIds,
  type ClaimResult,
  type DepositAmounts,
  type DepositResult,
  type Incentive,
  type PoolType,
  type Position,
  type RewardsInfo,
  type ScheduleIncentiveParams,
  type WithdrawClaims,
  type WithdrawResult,
  type WorkingBalance,
} from "./pool.js";
export {
  MAX_TICK,
  MIN_TICK,
  priceAtTick,
  rangeStatus,
  snapTick,
  tickFromPrice,
  tickSpacingForFee,
  type ClaimFeesResult,
  type ConcentratedDepositResult,
  type ConcentratedPosition,
  type ConcentratedWithdrawResult,
  type PositionRangeStatus,
  type PositionValue,
  type RangeStatus,
  type Slot0,
} from "./concentrated.js";
export {
  AquariusError,
  NoRouteError,
  NoTrustlineError,
  PausedError,
  RestoreRequiredError,
  ResourceLimitError,
  SlippageError,
  StaleSimulationError,
  TxTimeoutError,
  UserRejectedError,
} from "./errors.js";

export {
  normalizeSwapSplitPlan,
  sellAmountToRaw,
  getSwapMinimum,
  buildSwapSplitOperation,
  getSwapSplitResult,
  type SwapSplitPart,
  type SwapSplitPlan,
  type BuildSwapSplitOptions,
} from "./split-swap.js";
export {
  loadSwapResourceLimits,
  assertSwapResources,
  assertSwapAuthorization,
  type SwapResourceLimits,
} from "./swap-resources.js";

export { prepareSwapWithResourceRetry, type SwapResourceRetryEvent } from "./resource-retry.js";

export { classifyContractError } from "./errors.js";
