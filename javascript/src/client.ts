import { Buffer } from "buffer";

import { Address, Asset as StellarAsset, FeeBumpTransaction, Keypair, Operation, Transaction, hash, nativeToScVal, scValToNative, rpc, xdr } from "@stellar/stellar-sdk";

import { ApiClient, FindPathResponse, HTTP_TIMEOUT_MS, parseFindPathResponse, ParsedRoute, SplitEndpointUnavailableError } from "./api.js";
import { Asset } from "./assets.js";
import { buildSwapSplitOperation, getSwapSplitResult, normalizeSwapSplitPlan, type SwapSplitPlan } from "./split-swap.js";
import { authorizedInvocation, sourceAccountEntry } from "./authorization.js";
import { BatchCall, batchArgs, batchOperation, batchResults, isBudgetExceeded } from "./batch.js";
import { snapTick, tickFromPrice, tickSpacingForFee } from "./concentrated.js";
import {
  DelegateParams,
  IceProxy,
  UndelegateParams,
  delegateCalls,
  delegationError,
  undelegateCalls,
} from "./delegation.js";
import { AquariusError, SlippageError, classifyContractError } from "./errors.js";
import { CollectorContext, FeeCollector } from "./collector.js";
import {
  LimitOrderConfig,
  LimitOrderConfigInput,
  LimitOrderPage,
  LimitOrderRecord,
  OnchainLimitOrderReceipt,
  OnchainLimitOrder,
  OnchainLimitOrderActions,
  OnchainLimitOrderDraftPayload,
  PreparedLimitOrderFill,
  buildOnchainPlacementArgs,
  fillParameters,
  parseLimitOrderRecord,
  validateFillReceipt,
  validateOnchainLimitOrderDraft,
  validateExecutorReward,
  validateLimitOrderLifetime,
} from "./limit-orders.js";
import { assertLimitOrderSignatures, assertLimitOrderTransaction } from "./limit-order-transaction.js";
import type { LimitOrderTransactionResult, PreparedLimitOrderActions } from "./limit-order-prepared.js";
import { LimitOrderManager, type LimitOrderAccount } from "./limit-order-manager.js";
import { CreateLockParams, createLockError, createLockPlan, positionIdArg, withdrawCalls } from "./locker.js";
import { NETWORKS, NetworkConfig } from "./networks.js";
import {
  DepositAmounts,
  Pool,
  PoolType,
  Position,
  parsePoolMeta,
  parsePoolsMap,
  resolveAmounts,
  sortTokenIds,
} from "./pool.js";
import { Signer } from "./signer.js";
import { ConfirmedTx, FeeBump, SubmitEngine, feeSignerAccount } from "./submit.js";

export interface AquariusConfig {
  network: "mainnet" | "testnet";
  signer?: Signer;
  /** Overrides for self-hosted infrastructure. */
  rpcUrl?: string;
  horizonUrl?: string;
  apiUrl?: string;
  /**
   * Contract address overrides — a staging deployment on the same network,
   * for instance, is the network's preset with another router (and usually
   * another `apiUrl`). Unspecified addresses keep the preset's values.
   */
  contracts?: Partial<
    Pick<
      NetworkConfig,
      "router" | "batch" | "collectorFactory" | "locker" | "iceProxy" | "upvoteIceProxy" | "governIceProxy"
    >
  >;
  /** Inclusion fee bid in stroops. Default 100000 (0.01 XLM). */
  baseFee?: string;
  /**
   * Transaction time bound in seconds, or "infinite". Default: 300 when the
   * signer is a local keypair (a stale bot transaction should expire, not
   * execute later at a worse price); "infinite" when signing goes through a
   * wallet (humans take their time).
   */
  timeoutSeconds?: number | "infinite";
  /**
   * Fraction of the simulated Soroban resource fee added on top of it before
   * signing. Default 0.5 (50%); 0 disables. The declared resource fee is a
   * cap and unused fee is refunded, so headroom costs nothing unless the
   * transaction needs it at apply time. The fee payer must still hold
   * the full declared fee (inclusion + resource + headroom): it is debited
   * before execution and the unused part is refunded after apply.
   */
  resourceFeeHeadroom?: number;
  /**
   * Wrap every SDK submission in a fee bump, including automatic restores.
   * Each envelope has its own fee cap. Disabled by default.
   */
  feeBump?: FeeBump;
  /**
   * Fraction of the simulated CPU instructions added on top of them before
   * signing, capped at the network's per-transaction limit. Default 0.25
   * (25%); 0 disables. The resource fee is raised by the compute fee of the
   * added instructions, which is charged whether or not they are used.
   */
  instructionHeadroom?: number;
  /** Trusted coordinates for wallet and programmatic limit-order operations. */
  limitOrders?: LimitOrderConfigInput;
}

export interface Receipt {
  txHash: string;
  /** Base units actually spent. */
  amountIn: bigint;
  /** Base units actually received. */
  amountOut: bigint;
}

export interface ProviderFeeConfig {
  /** Deployed provider-fee collector contract. */
  readonly contractId: string;
  /** Raw u32 fee_fraction passed to the collector. */
  readonly feeFraction: number;
  /** Denominator configured when the collector was deployed. */
  readonly feeDenominator: number;
  /** Output recipient. Omit to send output back to the signer. */
  readonly recipient?: string;
}

export type QuoteParams = {
  from: Asset;
  to: Asset;
  /** Fraction, default 0.01 (1%). */
  slippage?: number;
  /** Route and execute the swap through a provider-fee collector. */
  providerFee?: ProviderFeeConfig;
} & ({ amountIn: bigint; amountOut?: never } | { amountOut: bigint; amountIn?: never });

function swapSlippageBps(value?: number): number {
  const slippage = value ?? 0.01;
  if (!Number.isFinite(slippage) || slippage < 0 || slippage >= 1) {
    throw new AquariusError("slippage must be a finite fraction in [0, 1)");
  }
  return Math.round(slippage * 10_000);
}

export interface SwapOptions {
  /**
   * Has no effect on swaps. A swap that pays the signer a classic asset
   * other than XLM, passed as `Asset.classic(code, issuer)`, which the signer
   * does not issue, always authorizes the swap contract to open the signer's
   * output trustline in the same transaction. An output passed only by
   * contract ID gets no authorization and needs an existing trustline.
   */
  addTrustline?: boolean;
}

export interface OnchainLimitOrderParams {
  from: Asset;
  to: Asset;
  sellAmount: bigint;
  minBuyAmount: bigint;
  validAfterLedger: number;
  expiresAtLedger: number;
  /** Fee approved by the caller, independently of the registry response. */
  expectedExecutorRewardXlm: bigint;
  /** Per-token total allowance ceilings; omitted tokens default to the order's requirement. */
  maxAllowances?: ReadonlyMap<string, bigint>;
  /**
   * SEP-41 allowance horizon. Must cover this order and should be no earlier
   * than any other order sharing the same settlement allowance.
   */
  allowanceExpirationLedger: number;
}

export interface Quote {
  amountIn: bigint;
  amountOut: bigint;
  /** minOut (exact-input) or maxIn (exact-output). */
  guard: bigint;
  /** Pool contract addresses along the path. */
  route: string[];
  isExactInput: boolean;
  /** Build, sign, submit, confirm, and parse the swap this quote describes. */
  execute(options?: SwapOptions): Promise<Receipt>;
  /** Escape hatch: the simulated, unsigned transaction envelope XDR — sign it anywhere. */
  buildTransaction(options?: SwapOptions): Promise<string>;
}

/** What creating a pool costs: paid in `token` to `destination`, per pool type. */
export interface PoolCreationFee {
  token: string;
  destination: string;
  volatile: bigint;
  stable: bigint;
  concentrated: bigint;
}

export type CreatePoolParams = {
  tokens: Asset[];
  /** Pool fee in basis points (10 = 0.1%). */
  feeBps: number;
  /** The first deposit — a pool is never created empty. */
  amounts: DepositAmounts;
  /** Refuse a creation fee that differs from the one the user reviewed. */
  expectedCreationFee?: { token: string; destination: string; amount: bigint };
  /** Fraction of the simulated shares/liquidity to tolerate losing. Default 0.01 (1%). */
  slippage?: number;
} & (
  | { type: "volatile" | "stable" }
  | {
      type: "concentrated";
      tickRange?: [number, number];
      priceRange?: [number | string, number | string];
    }
);

export interface CreatePoolResult {
  txHash: string;
  pool: Pool;
}

export type ClaimKind = "rewards" | "incentives" | "positionFees";

export interface IncentivesConfig {
  minDurationSeconds: bigint;
  /** Minimum reward per day, in the reward token's base units. */
  minDailyAmount: bigint;
}

const FRIENDBOT_URL = "https://friendbot.stellar.org";
const U32_MAX = 2 ** 32 - 1;

/** @internal Shared validation for chained and split swaps. */
export function validateProviderFee(config: ProviderFeeConfig): void {
  if (typeof config.contractId !== "string" || config.contractId.length === 0) {
    throw new AquariusError("provider fee contractId must be a non-empty address");
  }
  if (config.recipient !== undefined && config.recipient.length === 0) {
    throw new AquariusError("provider fee recipient must be a non-empty address");
  }
  if (!Number.isInteger(config.feeFraction) || config.feeFraction < 0 || config.feeFraction > U32_MAX) {
    throw new AquariusError("provider feeFraction must be a u32");
  }
  if (
    !Number.isInteger(config.feeDenominator)
    || config.feeDenominator < 1
    || config.feeDenominator > U32_MAX
  ) {
    throw new AquariusError("provider feeDenominator must be a positive u32");
  }
  if (config.feeFraction >= config.feeDenominator) {
    throw new AquariusError("provider feeFraction must be smaller than feeDenominator");
  }
}

function netAfterProviderFee(gross: bigint, config: ProviderFeeConfig): bigint {
  const fraction = BigInt(config.feeFraction);
  const denominator = BigInt(config.feeDenominator);
  const fee = (gross * fraction + denominator - 1n) / denominator;
  return gross - fee;
}

function grossBeforeProviderFee(net: bigint, config: ProviderFeeConfig): bigint {
  const denominator = BigInt(config.feeDenominator);
  const divisor = denominator - BigInt(config.feeFraction);
  return (net * denominator + divisor - 1n) / divisor;
}

const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

export class AquariusClient {
  /**
   * Pauses before re-quotes in swap(), indexed by retry attempt (the last
   * entry repeats). The find-path API prices from an indexer that can lag the
   * chain — after your own swap moves a pool, a too-early re-quote reprices
   * from pre-swap reserves and breaches the guard again. The first retry is
   * immediate (an on-chain guard breach already burned enough wall-clock for
   * the indexer to catch up); later ones wait for the lag window to close.
   * Static so tests can shrink it.
   */
  static _requoteDelaysMs = [0, 1_500, 3_000];

  readonly network: NetworkConfig;
  /** Typed client for the public backend API — the raw escape hatch. */
  readonly api: ApiClient;

  private limitOrderManager?: LimitOrderManager;

  /** Wallet draft preparation, guarded placement, registry pages and cancellation. */
  get limitOrders(): LimitOrderManager {
    if (!this.limitOrderManager) {
      const config = this.requireLimitOrderConfig();
      this.limitOrderManager = new LimitOrderManager({
        passphrase: this.network.passphrase,
        settlement: config.settlement,
        batcher: config.batcher ?? this.network.batch,
        guard: config.guard,
        apiUrl: this.limitOrderApiUrl(),
        api: this.api,
        server: this.server,
        signer: this.signer,
        loadAccount: maker => this.fetchHorizonAccount(maker),
        recordActions: this.limitOrderRecordActions(),
        createSubmitter: () => this.limitOrderSubmitter(),
        readBatch: calls => this.readBatch(calls, config.batcher ?? this.network.batch),
        readContract: (contract, method, args) => this.readContract(contract, method, args),
        feeBump: this.engine.usesFeeBump,
        prepare: (maker, operation, feeBump) => {
          if (this.requireSigner().publicKey() !== maker) {
            throw new AquariusError("The signer is not the limit-order maker.");
          }
          return this.engine.prepare(maker, () => operation, feeBump ? this.signer : undefined);
        },
      });
    }
    return this.limitOrderManager;
  }

  private readonly server: rpc.Server;
  private readonly engine: SubmitEngine;
  private readonly signer?: Signer;
  private readonly limitOrderConfig?: LimitOrderConfig;

  constructor(config: AquariusConfig) {
    const preset = NETWORKS[config.network];
    if (!preset) throw new AquariusError(`Unknown network: ${config.network}`);
    this.network = {
      ...preset,
      rpcUrl: config.rpcUrl ?? preset.rpcUrl,
      horizonUrl: config.horizonUrl ?? preset.horizonUrl,
      apiUrl: config.apiUrl ?? preset.apiUrl,
      router: config.contracts?.router ?? preset.router,
      batch: config.contracts?.batch ?? preset.batch,
      collectorFactory: config.contracts?.collectorFactory ?? preset.collectorFactory,
      locker: config.contracts?.locker ?? preset.locker,
      iceProxy: config.contracts?.iceProxy ?? preset.iceProxy,
      upvoteIceProxy: config.contracts?.upvoteIceProxy ?? preset.upvoteIceProxy,
      governIceProxy: config.contracts?.governIceProxy ?? preset.governIceProxy,
    };
    this.api = new ApiClient(this.network.apiUrl);
    if (config.feeBump !== undefined && config.signer !== undefined) {
      feeSignerAccount(config.signer);
    }
    this.server = new rpc.Server(this.network.rpcUrl);
    let timeout: number | null;
    if (config.timeoutSeconds === undefined) {
      timeout = config.signer && "secret" in config.signer ? 300 : null;
    } else {
      timeout = config.timeoutSeconds === "infinite" ? null : config.timeoutSeconds;
    }
    this.engine = new SubmitEngine(
      this.server,
      this.network.passphrase,
      config.baseFee ?? "100000",
      timeout,
      config.resourceFeeHeadroom,
      config.instructionHeadroom,
      config.feeBump,
    );
    this.signer = config.signer;
    this.limitOrderConfig = config.limitOrders
      ? new LimitOrderConfig(config.limitOrders)
      : undefined;
  }

  // -- reads (no signer required) --------------------------------------------

  /** Current Soroban RPC ledger sequence. */
  async latestLedger(): Promise<number> {
    return (await this.server.getLatestLedger()).sequence;
  }

  /** @deprecated Use limitOrders.list(). Retained for existing SDK consumers. */
  listLimitOrders(params: {
    maker?: string;
    status?: string;
    cursor?: string;
    limit?: number;
  } = {}): Promise<LimitOrderPage> {
    return this.limitOrders.list(params);
  }

  /** @deprecated Use limitOrders.open(). Retained for existing SDK consumers. */
  openLimitOrders(maker?: string): Promise<LimitOrderRecord[]> {
    return this.limitOrders.open(maker);
  }

  /** @deprecated Use limitOrders.get(). Retained for existing SDK consumers. */
  getLimitOrder(orderId: string): Promise<LimitOrderRecord> {
    return this.limitOrders.get(orderId);
  }

  /** Best route for a swap. Pass amountIn (exact input) or amountOut (exact output). */
  async quote(params: QuoteParams): Promise<Quote> {
    const providerFee = params.providerFee
      ? Object.freeze({ ...params.providerFee })
      : undefined;
    params = { ...params, providerFee } as QuoteParams;
    if ((params.amountIn === undefined) === (params.amountOut === undefined)) {
      throw new AquariusError("Pass exactly one of amountIn / amountOut");
    }
    const exactInput = params.amountIn !== undefined;
    if (params.providerFee) validateProviderFee(params.providerFee);
    const tokenIn = params.from.contractId(this.network.passphrase);
    const tokenOut = params.to.contractId(this.network.passphrase);
    const requestedAmount = exactInput ? params.amountIn! : params.amountOut!;
    const routeAmount = params.providerFee && !exactInput
      ? grossBeforeProviderFee(requestedAmount, params.providerFee)
      : requestedAmount;

    const response = await this.api.findPath(
      {
        token_in_address: tokenIn,
        token_out_address: tokenOut,
        amount: routeAmount.toString(),
      },
      exactInput,
    );
    return this.quoteFromPath(params, response);
  }

  /** Build a quote from a previously fetched find-path response, preserving the reviewed route. */
  quoteFromPath(params: QuoteParams, response: FindPathResponse): Quote {
    params = {
      ...params,
      providerFee: params.providerFee ? Object.freeze({ ...params.providerFee }) : undefined,
    } as QuoteParams;
    if ((params.amountIn === undefined) === (params.amountOut === undefined)) {
      throw new AquariusError("Pass exactly one of amountIn / amountOut");
    }
    if (params.providerFee) validateProviderFee(params.providerFee);
    const slippageBps = swapSlippageBps(params.slippage);
    const exactInput = params.amountIn !== undefined;
    const tokenIn = params.from.contractId(this.network.passphrase);
    const requestedAmount = exactInput ? params.amountIn! : params.amountOut!;
    const routeAmount = params.providerFee && !exactInput
      ? grossBeforeProviderFee(requestedAmount, params.providerFee)
      : requestedAmount;
    const parsed = parseFindPathResponse(response, {
      amountIn: params.amountIn,
      amountOut: exactInput ? undefined : routeAmount,
      slippageBps,
      pairLabel: `${params.from} -> ${params.to}`,
    });
    if (params.providerFee) {
      if (exactInput) {
        parsed.amountOut = netAfterProviderFee(parsed.amountOut, params.providerFee);
        parsed.guard = netAfterProviderFee(parsed.guard, params.providerFee);
      } else {
        parsed.amountOut = params.amountOut!;
      }
    }

    return this.makeQuote(parsed, exactInput, tokenIn, params);
  }

  // -- writes ------------------------------------------------------------------

  /**
   * Execute a swap. Exact-input swaps without a provider fee use smart routing.
   *
   * retries: how many times to re-quote and retry after a SlippageError.
   * Each attempt starts from a fresh quote; the first retry is immediate and
   * later ones back off briefly so the pricing indexer can catch up with the
   * chain. Default 0 — fail on the first guard breach.
   */
  async swap(params: QuoteParams & { retries?: number }): Promise<Receipt> {
    const { retries = 0, ...quoteParams } = params;
    if (retries < 0) throw new AquariusError("retries must be >= 0");
    for (let attempt = 0; ; attempt++) {
      try {
        if (quoteParams.amountIn !== undefined && quoteParams.amountOut === undefined && !quoteParams.providerFee) {
          return await this.sell(quoteParams);
        }
        return await (await this.quote(quoteParams as QuoteParams)).execute();
      } catch (error) {
        if (!(error instanceof SlippageError) || attempt >= retries) throw error;
        const delays = AquariusClient._requoteDelaysMs;
        const delay = delays[Math.min(attempt, delays.length - 1)];
        if (delay) await sleep(delay);
      }
    }
  }

  private async sell(params: Extract<QuoteParams, { amountIn: bigint }>): Promise<Receipt> {
    const bps = swapSlippageBps(params.slippage);
    const tokenIn = params.from.contractId(this.network.passphrase);
    const tokenOut = params.to.contractId(this.network.passphrase);
    const amount = params.amountIn.toString();
    let response;
    try {
      response = await this.api.findPathSplit({ token_in_address: tokenIn, token_out_address: tokenOut, amount });
    } catch (error) {
      if (!(error instanceof SplitEndpointUnavailableError)) throw error;
      return (await this.quote(params)).execute();
    }
    const plan = normalizeSwapSplitPlan(response, tokenIn, tokenOut, amount);
    const minimum = (BigInt(plan.amountOut) * BigInt(10_000 - bps) / 10_000n).toString();
    const signer = this.requireSigner();
    const source = signer.publicKey();
    const trustline = this.authorizesReceiveTrustline(params.to, source)
      ? { assetCode: params.to.code!, issuer: params.to.issuer!, networkPassphrase: this.network.passphrase }
      : undefined;
    const operation = buildSwapSplitOperation({ source, router: this.network.router, tokenIn, tokenOut, plan, minimum, trustline });
    try {
      const tx = await this.engine.prepare(source, () => operation, signer);
      const result = await this.engine.signAndSubmit(tx, signer);
      if (result.returnValue?.type !== "scvU128") {
        throw new AquariusError("Unexpected swap return value", result.txHash);
      }
      return { txHash: result.txHash, amountIn: params.amountIn, amountOut: getSwapSplitResult(result.returnValue) };
    } catch (error) {
      if (error instanceof SlippageError) error.attachRequote(() => this.quote(params));
      throw error;
    }
  }

  // -- provider-fee collectors ---------------------------------------------------

  /** Attach to a deployed provider-fee collector contract. */
  feeCollector(address: string): FeeCollector {
    return new FeeCollector(address, this.collectorContext());
  }

  /**
   * Deploy a new provider-fee collector through the factory. The signer
   * becomes the collector's operator; `feeDestination` defaults to the
   * operator. `factory` overrides the network's known factory — required on
   * networks without one.
   */
  async deployFeeCollector(params: {
    maxFeeFraction: number;
    feeDenominator?: number;
    feeDestination?: string;
    factory?: string;
  }): Promise<FeeCollector> {
    const factory = params.factory ?? this.network.collectorFactory;
    if (!factory) {
      throw new AquariusError("No collector factory known for this network — pass factory");
    }
    const operator = this.readSource(true);
    const args = [
      new Address(operator).toScVal(),
      new Address(params.feeDestination ?? operator).toScVal(),
      nativeToScVal(params.maxFeeFraction, { type: "u32" }),
      nativeToScVal(params.feeDenominator ?? 10_000, { type: "u32" }),
    ];
    const confirmed = await this.submitContract(factory, "deploy_swap_fee_contract", args, [
      sourceAccountEntry(authorizedInvocation(factory, "deploy_swap_fee_contract", args)),
    ]);
    const address = Address.fromScVal(confirmed.returnValue!).toString();
    return new FeeCollector(address, this.collectorContext());
  }

  private collectorContext(): CollectorContext {
    return {
      passphrase: this.network.passphrase,
      readSource: (requireSigner?: boolean) => this.readSource(requireSigner),
      readContract: (contractId, fn, args) => this.readContract(contractId, fn, args),
      submitContract: (contractId, fn, args, auth) =>
        this.submitContract(contractId, fn, args, auth),
      quoteSwapChain: async (from, to, amountIn, slippage) => {
        const response = await this.api.findPath(
          {
            token_in_address: from.contractId(this.network.passphrase),
            token_out_address: to.contractId(this.network.passphrase),
            amount: amountIn.toString(),
          },
          true,
        );
        const parsed = parseFindPathResponse(response, {
          amountIn,
          slippageBps: Math.round(slippage * 10_000),
          pairLabel: `${from} -> ${to}`,
        });
        return { swapChainXdr: parsed.swapChainXdr, guard: parsed.guard };
      },
    };
  }

  /** Read the configured settlement fee without signing or restoring. */
  async getLimitOrderExecutorReward(): Promise<bigint> {
    const config = this.requireLimitOrderConfig();
    const value = await this.readContract(config.settlement, "get_executor_reward", []);
    if (value.type !== "scvU128") throw new AquariusError("settlement returned an invalid executor reward");
    return validateExecutorReward(scValToNative(value) as bigint);
  }

  /** @deprecated Use limitOrders.prepare(). The explicit-ceiling API remains supported for existing programmatic integrations. */
  async createOnchainLimitOrder(
    params: OnchainLimitOrderParams,
  ): Promise<OnchainLimitOrder> {
    validateExecutorReward(params.expectedExecutorRewardXlm);
    const signer = this.requireSigner();
    const maker = signer.publicKey();
    if (!maker.startsWith("G")) {
      throw new AquariusError("generic SDK on-chain placement requires a G-account signer");
    }
    const i128Max = (1n << 127n) - 1n;
    if (
      params.sellAmount <= 0n ||
      params.minBuyAmount <= 0n ||
      params.sellAmount > i128Max ||
      params.minBuyAmount > i128Max ||
      !Number.isInteger(params.validAfterLedger) ||
      !Number.isInteger(params.expiresAtLedger) ||
      params.validAfterLedger < 0 ||
      params.validAfterLedger > 0xffffffff ||
      params.expiresAtLedger < 0 ||
      params.expiresAtLedger > 0xffffffff ||
      params.validAfterLedger > params.expiresAtLedger
    ) {
      throw new AquariusError(
        "on-chain limit-order amounts must fit positive i128 values and ledgers must fit u32",
      );
    }
    validateLimitOrderLifetime(params.validAfterLedger, params.expiresAtLedger);
    if (
      !Number.isInteger(params.allowanceExpirationLedger) ||
      params.allowanceExpirationLedger < params.expiresAtLedger ||
      params.allowanceExpirationLedger > 0xffffffff
    ) {
      throw new AquariusError(
        "allowance expiration must be a u32 ledger at or after order expiration",
      );
    }
    const sellToken = params.from.contractId(this.network.passphrase);
    const buyToken = params.to.contractId(this.network.passphrase);
    if (sellToken === buyToken) {
      throw new AquariusError("limit-order sell and buy tokens must differ");
    }
    const config = this.requireLimitOrderConfig(true);
    if (await this.getLimitOrderExecutorReward() !== params.expectedExecutorRewardXlm) {
      throw new AquariusError("settlement executor reward changed; review the order again");
    }
    const payload = await this.api.createLimitOrderDraft(
      this.limitOrderApiUrl(),
      {
        placement_mode: "CONTRACT_ONCHAIN",
        maker,
        sell_token: sellToken,
        sell_amount: params.sellAmount.toString(),
        buy_token: buyToken,
        min_buy_amount: params.minBuyAmount.toString(),
        valid_after_ledger: params.validAfterLedger,
        expires_at_ledger: params.expiresAtLedger,
      },
    );
    return validateOnchainLimitOrderDraft(
      payload as OnchainLimitOrderDraftPayload,
      {
        expectedNetworkPassphrase: this.network.passphrase,
        expectedSettlement: config.settlement,
        expectedMaker: maker,
        expectedExecutorRewardXlm: params.expectedExecutorRewardXlm,
        expectedOrder: {
          sellToken,
          sellAmount: params.sellAmount,
          buyToken,
          minBuyAmount: params.minBuyAmount,
          validAfterLedger: params.validAfterLedger,
          expiresAtLedger: params.expiresAtLedger,
        },
        allowanceExpirationLedger: params.allowanceExpirationLedger,
        maxAllowances: params.maxAllowances,
        actions: this.onchainLimitOrderActions(),
        buyAsset: params.to,
      },
    );
  }

  // -- Stellar quirks, absorbed --------------------------------------------------

  /** Create the trustline if the signer's account doesn't hold one. No-op for native. */
  async ensureTrustline(asset: Asset): Promise<void> {
    if (asset.isNative) return;
    const signer = this.requireSigner();
    const account = await this.fetchHorizonAccount(signer.publicKey());
    const holds = account.balances.some(
      b => b.asset_code === asset.code && b.asset_issuer === asset.issuer,
    );
    if (holds) return;
    const tx = await this.engine.buildTransaction(
      signer.publicKey(),
      Operation.changeTrust({ asset: asset.toClassic() as StellarAsset }),
    );
    await this.engine.signAndSubmit(tx, signer);
  }

  /**
   * Fund with 10,000 test XLM, then wait up to 30s for Horizon and RPC visibility.
   * Testnet only. A readiness timeout does not mean funding failed.
   */
  async fundWithFriendbot(): Promise<void> {
    if (this.network.passphrase !== NETWORKS.testnet.passphrase) {
      throw new AquariusError("Friendbot funds testnet accounts only");
    }
    const signer = this.requireSigner();
    const source = signer.publicKey();
    const response = await fetch(`${FRIENDBOT_URL}?addr=${source}`, {
      signal: AbortSignal.timeout(HTTP_TIMEOUT_MS),
    });
    if (!response.ok) {
      throw new AquariusError(`Friendbot funding failed: HTTP ${response.status}`);
    }
    await this.waitForAccountReady(source);
  }

  /**
   * Wait until the RPC's latest ledger is greater than `ledger`; resolves to
   * the latest ledger observed.
   *
   * Call it before a follow-up call whose simulation depends on ledger-time
   * state changed by a previous transaction — e.g. a withdraw or claim right
   * after a deposit into a pool with rewards. Simulation runs on the latest
   * ledger's state, but the transaction applies in a later one. The rewards
   * contract rewrites the user's reward entry only when rewards accrued since
   * the user's last checkpoint, so a withdraw simulated on the deposit's own
   * ledger declares that entry read-only, and the transaction fails on-chain
   * once time has advanced.
   *
   * `ledger` defaults to the ledger of this client's last on-chain transaction
   * (confirmed or failed); if there is none, to the RPC's current latest
   * ledger, i.e. simply wait for the next ledger. Rejects with AquariusError
   * when the RPC has not moved past it within `timeoutMs` (default 30 000).
   * Polls `getHealth` about once a second.
   */
  async waitForNextLedger(options?: { ledger?: number; timeoutMs?: number }): Promise<number> {
    return this.engine.waitForNextLedger(options?.ledger, options?.timeoutMs);
  }

  private async waitForAccountReady(publicKey: string): Promise<void> {
    const deadline = performance.now() + 30_000;
    const remaining = () => {
      const ms = deadline - performance.now();
      if (ms <= 0) {
        throw new AquariusError(
          "Timed out waiting for funded account visibility on Horizon and RPC",
        );
      }
      return Math.ceil(ms);
    };
    // A separate transport bounds readiness requests without changing the
    // transaction client. getAccount masks RPC errors as account absence.
    const server = new rpc.Server(this.network.rpcUrl);
    const key = xdr.LedgerKey.account(new xdr.LedgerKeyAccount({
      accountId: Keypair.fromPublicKey(publicKey).xdrPublicKey(),
    }));
    while (true) {
      const response = await fetch(`${this.network.horizonUrl}/accounts/${publicKey}`, {
        signal: AbortSignal.timeout(remaining()),
      });
      if (!response.ok && response.status !== 404) {
        throw new AquariusError(`Account lookup failed: HTTP ${response.status}`);
      }
      if (response.ok) {
        server.httpClient.defaults.timeout = remaining();
        const result = await server.getLedgerEntries(key);
        if (result.entries.length > 0) {
          remaining();
          return;
        }
      }
      await sleep(Math.min(1_000, remaining()));
    }
  }

  // -- escape hatches ---------------------------------------------------------------

  /** Raw router invocations with caller-defined authorization; results are decoded. */
  readonly contract = {
    /** Authorize only this router call. Use callWithAuth for nested authorization. */
    call: async (fn: string, ...args: xdr.ScVal[]): Promise<unknown> => {
      return this.contract.callWithAuth(fn, args, [
        sourceAccountEntry(authorizedInvocation(this.network.router, fn, args)),
      ]);
    },
    /** Supply the complete auth tree, or [] for a call requiring no authorization. */
    callWithAuth: async (
      fn: string,
      args: xdr.ScVal[],
      auth: xdr.SorobanAuthorizationEntry[],
    ): Promise<unknown> => {
      const result = await this.submitRouter(fn, args, auth);
      return result.returnValue ? scValToNative(result.returnValue) : undefined;
    },
  };

  // -- pools & positions ---------------------------------------------------------------

  readonly pools = {
    /** Every pool for the token pair, discovered on-chain, labeled via the API. */
    forPair: async (a: Asset, b: Asset): Promise<Pool[]> => {
      const tokens = sortTokenIds([
        a.contractId(this.network.passphrase),
        b.contractId(this.network.passphrase),
      ]);
      const value = await this.readRouter("get_pools", [
        xdr.ScVal.scvVec(tokens.map(t => new Address(t).toScVal())),
      ]);
      const byHash = parsePoolsMap(value);
      if (byHash.length === 0) return [];
      const meta = new Map(
        (await this.api.poolsByAddresses(byHash.map(([, address]) => address))).map(m => [
          m.address,
          m,
        ]),
      );
      const pools = await Promise.all(
        byHash.map(([hash, address]) => this.makePool(hash, address, tokens, meta.get(address))),
      );
      const order: Record<string, number> = { volatile: 0, stable: 1, concentrated: 2 };
      return pools.sort(
        (x, y) => (order[x.type] ?? 3) - (order[y.type] ?? 3) || x.feeBps - y.feeBps,
      );
    },

    /**
     * One pool by its contract address — for callers that hold an address and
     * not a pair (a pool page, a stored position). Resolved through the
     * indexer, which supplies the tokens, hash, type and fee in one request.
     *
     * A pool the indexer has not picked up yet is not resolvable from an
     * address alone: pass `tokens` (the pair, in any order) and it is
     * discovered on-chain via get_pools instead.
     */
    byAddress: async (address: string, options?: { tokens: [Asset, Asset] }): Promise<Pool> => {
      if (options) {
        const pools = await this.pools.forPair(options.tokens[0], options.tokens[1]);
        const pool = pools.find(p => p.address === address);
        if (!pool) {
          throw new AquariusError(`Pool ${address} is not one of the pools for this pair`);
        }
        return pool;
      }
      const [meta] = await this.api.poolsByAddresses([address]);
      if (!meta) {
        throw new AquariusError(
          `Pool ${address} was not found. A pool that is not indexed yet needs its token pair — pass { tokens }.`,
        );
      }
      return this.makePool(
        Uint8Array.from(Buffer.from(meta.index, "hex")),
        meta.address,
        sortTokenIds(meta.tokens_addresses),
        meta,
      );
    },

    /**
     * Create a pool and make its first deposit in one transaction. There is
     * deliberately no way to create an empty pool: the creation fee, the
     * pool init and the deposit are one atomic batch under one signature.
     *
     * Volatile and stable pools take `amounts` in sorted-token order (or as
     * [asset, amount] pairs). A concentrated pool also needs the range —
     * `tickRange` or `priceRange` — snapped to the fee tier's tick spacing.
     * The minimum shares/liquidity comes from simulating the entire batch,
     * reduced by slippage, including when init resolves an existing pool.
     */
    create: async (params: CreatePoolParams): Promise<CreatePoolResult> => {
      const plan = await this.createPoolPlan(params);
      const confirmed = await this.submitBatch(plan.calls, plan.auth, true);
      return { txHash: confirmed.txHash, pool: plan.pool };
    },

    /** The same creation, prepared but not signed: envelope XDR plus the pool it will create. */
    buildCreate: async (
      params: CreatePoolParams,
    ): Promise<{ xdr: string; pool: Pool }> => {
      const plan = await this.createPoolPlan(params);
      return { xdr: await this.buildBatch(plan.calls, plan.auth, true), pool: plan.pool };
    },
  };

  /** What creating a pool costs right now — one simulation for all five values. */
  async poolCreationFee(): Promise<PoolCreationFee> {
    const router = this.network.router;
    const [token, volatile, stable, concentrated, destination] = await this.readBatch([
      { contractId: router, fn: "get_init_pool_payment_token", args: [] },
      { contractId: router, fn: "get_standard_pool_payment_amount", args: [] },
      { contractId: router, fn: "get_stable_pool_payment_amount", args: [] },
      { contractId: router, fn: "get_conc_pool_payment_amount", args: [] },
      { contractId: router, fn: "get_init_pool_payment_address", args: [] },
    ]);
    const stableFee = BigInt(scValToNative(stable) as bigint);
    return {
      token: scValToNative(token) as string,
      destination: scValToNative(destination) as string,
      volatile: BigInt(scValToNative(volatile) as bigint),
      stable: stableFee,
      concentrated: BigInt(scValToNative(concentrated) as bigint),
    };
  }

  private async createPoolPlan(params: CreatePoolParams): Promise<{
    calls: BatchCall[];
    auth: xdr.SorobanAuthorizedInvocation[];
    pool: Pool;
  }> {
    const user = this.requireSigner().publicKey();
    const passphrase = this.network.passphrase;
    const slippage = params.slippage ?? 0.01;
    if (!Number.isFinite(slippage) || slippage < 0 || slippage >= 1) {
      throw new AquariusError("slippage must be a finite fraction in [0, 1)");
    }
    if (params.type === "stable" ? params.tokens.length < 2 : params.tokens.length !== 2) {
      throw new AquariusError(
        params.type === "stable"
          ? "A stable pool needs at least two tokens"
          : `A ${params.type} pool takes exactly two tokens`,
      );
    }
    const tokens = sortTokenIds(params.tokens.map(t => t.contractId(passphrase)));
    const desired = resolveAmounts(params.amounts, tokens, passphrase);
    if (desired.every(a => a === 0n)) {
      throw new AquariusError("A pool is created with its first deposit — pass non-zero amounts");
    }

    // 1. the init call, paying the creation fee
    const fee = await this.poolCreationFee();
    const initFn = {
      volatile: "init_standard_pool",
      stable: "init_stableswap_pool",
      concentrated: "init_concentrated_pool",
    }[params.type];
    const feeAmount = fee[params.type];
    const expected = params.expectedCreationFee;
    if (expected && (expected.token !== fee.token || expected.destination !== fee.destination || expected.amount !== feeAmount)) {
      throw new AquariusError("Pool creation fee changed. Review the fee and try again.");
    }
    const initArgs = [
      new Address(user).toScVal(),
      xdr.ScVal.scvVec(tokens.map(t => new Address(t).toScVal())),
      nativeToScVal(params.feeBps, { type: "u32" }),
    ];
    const initRoot = authorizedInvocation(this.network.router, initFn, initArgs, [
      authorizedInvocation(fee.token, "transfer", [
        new Address(user).toScVal(),
        new Address(fee.destination).toScVal(),
        nativeToScVal(feeAmount, { type: "i128" }),
      ]),
    ]);

    // 2. the address the pool will get: simulate the init on its own
    const created = scValToNative(
      await this.engine.read(
        user,
        () =>
          Operation.invokeContractFunction({
            contract: this.network.router,
            function: initFn,
            args: initArgs,
            auth: [sourceAccountEntry(initRoot)],
          }),
      ),
    ) as [Uint8Array, string];
    if (!Array.isArray(created) || typeof created[1] !== "string") {
      throw new AquariusError("Could not resolve the address of the pool to be created");
    }
    const [poolHash, poolAddress] = created;

    // 3. the first deposit into that address. Stable and concentrated pools
    // skip zero transfers; constant-product pools call transfer even for zero.
    const transfers = tokens.flatMap((token, i) =>
      params.type !== "volatile" && desired[i] === 0n ? [] : [
        authorizedInvocation(token, "transfer", [
          new Address(user).toScVal(),
          new Address(poolAddress).toScVal(),
          nativeToScVal(desired[i], { type: "i128" }),
        ]),
      ],
    );
    let depositFn: string;
    let depositArgs: xdr.ScVal[];
    if (params.type === "concentrated") {
      const spacing = tickSpacingForFee(params.feeBps);
      let range = params.tickRange;
      if (!range) {
        if (!params.priceRange) {
          throw new AquariusError("A concentrated pool needs tickRange or priceRange");
        }
        range = [
          snapTick(tickFromPrice(params.priceRange[0]), spacing),
          snapTick(tickFromPrice(params.priceRange[1]), spacing, { up: true }),
        ];
      }
      if (range[0] >= range[1]) {
        throw new AquariusError("tickLower must be below tickUpper");
      }
      depositFn = "deposit_position";
      depositArgs = [
        new Address(user).toScVal(),
        xdr.ScVal.scvI32(range[0]),
        xdr.ScVal.scvI32(range[1]),
        xdr.ScVal.scvVec(desired.map(a => nativeToScVal(a, { type: "u128" }))),
        nativeToScVal(1n, { type: "u128" }),
      ];
    } else {
      depositFn = "deposit";
      depositArgs = [
        new Address(user).toScVal(),
        xdr.ScVal.scvVec(desired.map(a => nativeToScVal(a, { type: "u128" }))),
        nativeToScVal(1n, { type: "u128" }),
      ];
    }

    const pool = this.newPool(
      poolAddress,
      Uint8Array.from(poolHash),
      params.type,
      params.feeBps,
      tokens,
      [],
    );
    const planFor = (minimum: bigint) => {
      const args = [...depositArgs.slice(0, -1), nativeToScVal(minimum, { type: "u128" })];
      return {
        calls: [
          { contractId: this.network.router, fn: initFn, args: initArgs },
          { contractId: poolAddress, fn: depositFn, args },
        ],
        auth: [initRoot, authorizedInvocation(poolAddress, depositFn, args, transfers)],
        pool,
      };
    };

    // A standalone estimator cannot read a pool that init has not deployed
    // yet. Simulate both calls atomically, then bind the wallet's auth tree
    // to the guarded deposit. Init can also resolve an existing pool.
    const preview = planFor(1n);
    const result = await this.engine.read(user, () =>
      batchOperation(this.network.batch, user, preview.calls, preview.auth, true),
    );
    const deposit = scValToNative(batchResults(result, 2)[1]) as unknown;
    if (
      !Array.isArray(deposit) || deposit.length !== 2 ||
      typeof deposit[1] !== "bigint" || deposit[1] <= 0n
    ) {
      throw new AquariusError("Pool creation simulation returned no positive shares/liquidity");
    }
    const factor = BigInt(Math.round((1 - slippage) * 10_000));
    const minimum = (deposit[1] * factor) / 10_000n;
    return planFor(minimum > 0n ? minimum : 1n);
  }

  // -- claims across pools -------------------------------------------------------------

  /**
   * Claim from several pools under one signature: AQUA rewards, gauge
   * incentives and concentrated position fees, in any mix.
   */
  async claim(items: Array<{ pool: Pool; kind: ClaimKind }>): Promise<{ txHash: string }> {
    const { calls, auth } = this.claimPlan(items);
    const confirmed = await this.submitBatch(calls, auth, false);
    return { txHash: confirmed.txHash };
  }

  /** The same multi-pool claim, prepared but not signed. */
  buildClaim(items: Array<{ pool: Pool; kind: ClaimKind }>): Promise<string> {
    const { calls, auth } = this.claimPlan(items);
    return this.buildBatch(calls, auth, false);
  }

  private claimPlan(items: Array<{ pool: Pool; kind: ClaimKind }>): {
    calls: BatchCall[];
    auth: xdr.SorobanAuthorizedInvocation[];
  } {
    if (items.length === 0) throw new AquariusError("Nothing to claim");
    const user = new Address(this.requireSigner().publicKey()).toScVal();
    const fnFor: Record<ClaimKind, string> = {
      rewards: "claim",
      incentives: "gauges_claim",
      positionFees: "claim_all_position_fees",
    };
    const calls = items.map(({ pool, kind }) => ({
      contractId: pool.address,
      fn: fnFor[kind],
      args: [user],
    }));
    return { calls, auth: calls.map(c => authorizedInvocation(c.contractId, c.fn, c.args)) };
  }

  // -- incentives ------------------------------------------------------------------------

  readonly incentives = {
    /** Router-wide limits for scheduling a gauge incentive. */
    config: async (): Promise<IncentivesConfig> => {
      const router = this.network.router;
      const [duration, daily] = await this.readBatch([
        { contractId: router, fn: "pool_gauge_get_min_duration", args: [] },
        { contractId: router, fn: "pool_gauge_get_min_daily_amount", args: [] },
      ]);
      return {
        minDurationSeconds: BigInt(scValToNative(duration) as bigint),
        minDailyAmount: BigInt(scValToNative(daily) as bigint),
      };
    },
  };

  // -- ICE Locker and delegation ---------------------------------------------------------

  /**
   * ICE Locker writes, prepared but not signed: each returns the simulated,
   * unsigned envelope XDR. The signer's account is the owner and the source.
   */
  readonly locker = {
    /**
     * Lock `amount` AQUA until `unlockTime`. Authorizes `create_lock` and,
     * beneath it, the AQUA transfer from the owner to the Locker. A missing
     * AQUA trustline or a balance below `amount` fails with a message saying so.
     */
    buildCreateLock: (params: CreateLockParams): Promise<string> =>
      this.buildIceLock("create_lock", params),

    buildActiveLock: (amount: bigint, noticeSeconds: number | bigint): Promise<string> =>
      this.buildIceLock("create_shelf", { amount, unlockTime: noticeSeconds }),

    buildStartUnlock: (positionId: number): Promise<string> =>
      this.buildUnlockChange("commit_shelf", positionId),

    buildStopUnlock: (positionId: number): Promise<string> =>
      this.buildUnlockChange("rearm_shelf", positionId),

    /**
     * Withdraw unlocked positions. One position calls the Locker directly;
     * several are withdrawn in one transaction through the batch contract.
     */
    buildWithdraw: async (positionIds: readonly number[]): Promise<string> => {
      const locker = this.lockerContract();
      return this.buildCalls(withdrawCalls(locker, this.requireSigner().publicKey(), positionIds));
    },
  };

  /**
   * ICE delegation writes on the upvoteICE and governICE proxies, prepared
   * but not signed: each returns the simulated, unsigned envelope XDR. The
   * signer's account is the owner and the source. Changing both proxies is
   * one transaction through the batch contract. The proxy enforces the rules
   * that depend on its state, such as the number of delegates and the 100%
   * total; its errors state what they mean.
   */
  readonly delegation = {
    /** Current (delegate address, fraction, mature credit) tuples from the proxy. */
    list: async (owner: string, proxy: IceProxy): Promise<[string, number, bigint][]> => {
      const contract = proxy === "upvote" ? this.network.upvoteIceProxy :
        proxy === "govern" ? this.network.governIceProxy : undefined;
      if (!contract) throw new AquariusError("No configured delegation proxy for this read");
      const result = await this.readContract(contract, "delegations", [new Address(owner).toScVal()]);
      return scValToNative(result) as [string, number, bigint][];
    },

    /** Set the share of the owner's voting power delegated to `delegate`, per proxy. */
    buildDelegate: async (params: DelegateParams): Promise<string> => {
      const contracts = this.delegationProxies();
      const calls = delegateCalls(contracts, this.requireSigner().publicKey(), params);
      try {
        return await this.buildCalls(calls);
      } catch (error) {
        throw delegationError(error);
      }
    },

    /** Remove the delegation to `delegate` on the given proxies. */
    buildUndelegate: async (params: UndelegateParams): Promise<string> => {
      const contracts = this.delegationProxies();
      const calls = undelegateCalls(contracts, this.requireSigner().publicKey(), params);
      try {
        return await this.buildCalls(calls);
      } catch (error) {
        throw delegationError(error);
      }
    },
  };

  /** Read contract balances in raw token units, without a signer. */
  readonly ice = {
    balance: async (
      owner: string, proxy: "ice" | IceProxy, part: "total" | "retained" | "incoming" = "total",
    ): Promise<bigint> => {
      const contracts = {
        ice: this.network.iceProxy, upvote: this.network.upvoteIceProxy, govern: this.network.governIceProxy,
      };
      const contract = contracts[proxy];
      if (!contract) throw new AquariusError(`Missing ICE proxy for ${proxy}`);
      const method = { total: "balance", retained: "get_retained_balance", incoming: "get_incoming_balance" }[part];
      if (!method) throw new AquariusError("Unknown ICE balance component");
      const result = await this.readContract(contract, method, [new Address(owner).toScVal()]);
      if (result.type !== "scvI128") throw new AquariusError("Invalid ICE balance response");
      return scValToNative(result) as bigint;
    },
  };

  private async buildIceLock(method: "create_lock" | "create_shelf", params: CreateLockParams): Promise<string> {
    const locker = this.lockerContract();
    const owner = this.requireSigner().publicKey();
    const { code, issuer } = this.network.rewardToken;
    const token = Asset.classic(code, issuer).contractId(this.network.passphrase);
    const { args, auth } = createLockPlan(locker, token, owner, params, method);
    try {
      return await this.buildContract(locker, method, args, [sourceAccountEntry(auth)]);
    } catch (error) {
      throw createLockError(error);
    }
  }

  private async buildUnlockChange(method: "commit_shelf" | "rearm_shelf", positionId: number): Promise<string> {
    const args = [new Address(this.requireSigner().publicKey()).toScVal(), positionIdArg(positionId)];
    return this.buildCalls([{ contractId: this.lockerContract(), fn: method, args }]);
  }

  private lockerContract(): string {
    if (!this.network.locker) {
      throw new AquariusError("No ICE Locker known for this network — pass contracts.locker");
    }
    return this.network.locker;
  }

  private delegationProxies(): Record<IceProxy, string> {
    const { upvoteIceProxy, governIceProxy } = this.network;
    if (!upvoteIceProxy || !governIceProxy) {
      throw new AquariusError(
        "No ICE delegation proxies known for this network — pass contracts.upvoteIceProxy and contracts.governIceProxy",
      );
    }
    return { upvote: upvoteIceProxy, govern: governIceProxy };
  }

  /**
   * One call authorized on its own, directly; several through the batch
   * contract, each call authorized beneath `batch`.
   */
  private buildCalls(calls: BatchCall[]): Promise<string> {
    if (calls.length === 1) {
      const [{ contractId, fn, args }] = calls;
      return this.buildContract(contractId, fn, args, [
        sourceAccountEntry(authorizedInvocation(contractId, fn, args)),
      ]);
    }
    return this.buildBatch(
      calls,
      calls.map(call => authorizedInvocation(call.contractId, call.fn, call.args)),
      false,
    );
  }

  // -- batch reads ------------------------------------------------------------------------

  readonly batch = {
    /**
     * Many contract reads in one simulation, results in call order. A batch
     * that overflows the simulation budget is split in halves until it fits.
     */
    read: (calls: BatchCall[]): Promise<xdr.ScVal[]> => this.readBatch(calls),
  };

  /**
   * Every pool where the address holds shares (default: the signer's account).
   *
   * Backed by the indexer — a deposit that just confirmed can take a few
   * seconds to appear. Share amounts are read from the chain.
   */
  async positions(address?: string): Promise<Position[]> {
    const holder = address ?? this.readSource(true);
    const entries = await this.api.userPools(holder);
    // Each pool needs its own share_id -> balance read chain; the chains are
    // independent of each other, so they run concurrently.
    const held = await Promise.all(
      entries.map(async entry => {
        const pool = await this.makePool(
          Buffer.from(entry.index, "hex"),
          entry.address,
          entry.tokens_addresses,
          entry,
        );
        return { pool, shares: await pool.shareBalance(holder) };
      }),
    );
    return held.filter(p => p.shares > 0n);
  }

  private async makePool(
    poolHash: Uint8Array,
    address: string,
    tokens: string[],
    meta?: { pool_type: string; fee: string; tokens_str?: string[] },
  ): Promise<Pool> {
    let parsed;
    if (meta) {
      parsed = parsePoolMeta(meta);
    } else {
      // pool not indexed yet — read type and fee from the contract
      const info = scValToNative(
        await this.readRouter("get_info", [
          xdr.ScVal.scvVec(tokens.map(t => new Address(t).toScVal())),
          xdr.ScVal.scvBytes(Buffer.from(poolHash)),
        ]),
      ) as { pool_type: string; fee: number | bigint };
      parsed = parsePoolMeta({
        pool_type: info.pool_type,
        fee: (Number(info.fee) / 10_000).toString(),
        tokens_str: [],
      });
    }
    return this.newPool(address, poolHash, parsed.type, parsed.feeBps, tokens, parsed.labels);
  }

  private newPool(
    address: string,
    poolHash: Uint8Array,
    type: PoolType,
    feeBps: number,
    tokens: string[],
    labels: string[],
  ): Pool {
    const { code, issuer } = this.network.rewardToken;
    return new Pool(address, poolHash, type, feeBps, [...tokens], labels, {
      passphrase: this.network.passphrase,
      router: this.network.router,
      rewardToken: Asset.classic(code, issuer).contractId(this.network.passphrase),
      readSource: (requireSigner?: boolean) => this.readSource(requireSigner),
      readRouter: (fn, args) => this.readRouter(fn, args),
      readContract: (contractId, fn, args) => this.readContract(contractId, fn, args),
      readBatch: calls => this.readBatch(calls),
      submitRouter: (fn, args, auth) => this.submitRouter(fn, args, auth),
      submitContract: (contractId, fn, args, auth) =>
        this.submitContract(contractId, fn, args, auth),
      submitBatch: (calls, auth, returnResults) => this.submitBatch(calls, auth, returnResults),
      buildRouter: (fn, args, auth) => this.buildRouter(fn, args, auth),
      buildContract: (contractId, fn, args, auth) =>
        this.buildContract(contractId, fn, args, auth),
      buildBatch: (calls, auth, returnResults) => this.buildBatch(calls, auth, returnResults),
      authorizesReceiveTrustline: (asset, recipient) => this.authorizesReceiveTrustline(asset, recipient),
    });
  }

  // -- read/submit plumbing shared with Pool ---------------------------------------------

  private readSource(requireSigner = false): string {
    if (this.signer) return this.signer.publicKey();
    if (requireSigner) {
      throw new AquariusError("This operation requires a signer — pass one in the client config");
    }
    return this.network.readSource;
  }

  private readRouter(fn: string, args: xdr.ScVal[]): Promise<xdr.ScVal> {
    return this.readContract(this.network.router, fn, args);
  }

  private readContract(contractId: string, fn: string, args: xdr.ScVal[]): Promise<xdr.ScVal> {
    return this.engine.read(
      this.readSource(),
      () => Operation.invokeContractFunction({ contract: contractId, function: fn, args }),
    );
  }

  private submitRouter(
    fn: string,
    args: xdr.ScVal[],
    auth: xdr.SorobanAuthorizationEntry[],
  ): Promise<ConfirmedTx> {
    return this.submitContract(this.network.router, fn, args, auth);
  }

  private async submitContract(
    contractId: string,
    fn: string,
    args: xdr.ScVal[],
    auth: xdr.SorobanAuthorizationEntry[],
  ): Promise<ConfirmedTx> {
    const tx = await this.prepareContract(contractId, fn, args, auth, this.requireSigner());
    return this.engine.signAndSubmit(tx, this.requireSigner());
  }

  /**
   * Simulate and assemble a contract call without signing it. The seam the
   * build* escape hatches sit on. Only submitting paths pass a restore
   * signer; builds report RestoreRequiredError with an unsigned restore.
   */
  private async prepareContract(
    contractId: string,
    fn: string,
    args: xdr.ScVal[],
    auth: xdr.SorobanAuthorizationEntry[],
    restoreSigner?: Signer,
  ): Promise<Transaction> {
    if (!Array.isArray(auth)) {
      throw new AquariusError("An explicit auth array is required; use [] for a call without authorization");
    }
    const signer = this.requireSigner();
    return this.engine.prepare(
      signer.publicKey(),
      () => Operation.invokeContractFunction({ contract: contractId, function: fn, args, auth }),
      restoreSigner,
    );
  }

  private async buildContract(
    contractId: string,
    fn: string,
    args: xdr.ScVal[],
    auth: xdr.SorobanAuthorizationEntry[],
  ): Promise<string> {
    return (await this.prepareContract(contractId, fn, args, auth)).toXDR();
  }

  private buildRouter(
    fn: string,
    args: xdr.ScVal[],
    auth: xdr.SorobanAuthorizationEntry[],
  ): Promise<string> {
    return this.buildContract(this.network.router, fn, args, auth);
  }

  private prepareBatch(
    calls: BatchCall[],
    auth: xdr.SorobanAuthorizedInvocation[],
    returnResults: boolean,
    restoreSigner?: Signer,
  ): Promise<Transaction> {
    const signer = this.requireSigner();
    return this.engine.prepare(
      signer.publicKey(),
      () => batchOperation(this.network.batch, signer.publicKey(), calls, auth, returnResults),
      restoreSigner,
    );
  }

  private async submitBatch(
    calls: BatchCall[],
    auth: xdr.SorobanAuthorizedInvocation[],
    returnResults: boolean,
  ): Promise<ConfirmedTx> {
    const tx = await this.prepareBatch(calls, auth, returnResults, this.requireSigner());
    return this.engine.signAndSubmit(tx, this.requireSigner());
  }

  private async buildBatch(
    calls: BatchCall[],
    auth: xdr.SorobanAuthorizedInvocation[],
    returnResults: boolean,
  ): Promise<string> {
    return (await this.prepareBatch(calls, auth, returnResults)).toXDR();
  }

  private async readBatch(calls: BatchCall[], batcher = this.network.batch): Promise<xdr.ScVal[]> {
    if (calls.length === 0) return [];
    const source = this.readSource();
    try {
      const retval = await this.engine.read(
        source,
        () =>
          Operation.invokeContractFunction({
            contract: batcher,
            function: "batch",
            args: batchArgs(source, calls, true),
          }),
      );
      return batchResults(retval, calls.length);
    } catch (error) {
      if (!isBudgetExceeded(error) || calls.length < 2) throw error;
      const mid = Math.ceil(calls.length / 2);
      const [left, right] = await Promise.all([
        this.readBatch(calls.slice(0, mid), batcher),
        this.readBatch(calls.slice(mid), batcher),
      ]);
      return [...left, ...right];
    }
  }

  // -- internals ---------------------------------------------------------------------

  private makeQuote(
    parsed: ParsedRoute,
    exactInput: boolean,
    tokenIn: string,
    originalParams: QuoteParams,
  ): Quote {
    // SwapOptions do not change the operation: the receive trustline is
    // authorized whenever the output allows it.
    const buildOperation = () => this.buildSwapOperation(
      parsed,
      exactInput,
      tokenIn,
      originalParams.providerFee,
      this.authorizesReceiveTrustline(
        originalParams.to,
        originalParams.providerFee?.recipient ?? this.requireSigner().publicKey(),
      ) ? originalParams.to : undefined,
    );

    const quote: Quote = {
      amountIn: parsed.amountIn,
      amountOut: parsed.amountOut,
      guard: parsed.guard,
      route: parsed.route,
      isExactInput: exactInput,

      buildTransaction: async () => {
        const source = this.requireSigner().publicKey();
        const tx = await this.engine.prepare(source, () => buildOperation());
        return tx.toXDR();
      },

      execute: async (): Promise<Receipt> => {
        const signer = this.requireSigner();
        try {
          const tx = await this.engine.prepare(
            signer.publicKey(),
            () => buildOperation(),
            signer,
          );
          const result = await this.engine.signAndSubmit(tx, signer);
          if (result.returnValue?.type !== "scvU128") {
            throw new AquariusError("Unexpected swap return value", result.txHash);
          }
          const returned = scValToNative(result.returnValue) as bigint;
          return exactInput
            ? { txHash: result.txHash, amountIn: parsed.amountIn, amountOut: returned }
            : { txHash: result.txHash, amountIn: returned, amountOut: parsed.amountOut };
        } catch (error) {
          if (error instanceof SlippageError) {
            error.attachRequote(() => this.quote(originalParams));
          }
          throw error;
        }
      },
    };
    return quote;
  }

  private async prepareLimitOrderFill(
    record: LimitOrderRecord,
    swapChainXdr: string | SwapSplitPlan,
    rewardTo?: string,
  ): Promise<PreparedLimitOrderFill> {
    this.validateLimitOrderContext(record);
    if (record.status !== "OPEN") {
      throw new AquariusError("only an open limit order can be filled");
    }
    const signer = this.requireSigner();
    const filler = signer.publicKey();
    const recipient = rewardTo ?? filler;
    if (recipient !== filler) {
      throw new AquariusError(
        "the SDK requires the execution fee to pay the transaction signer",
      );
    }
    const operation = Operation.invokeContractFunction({
      contract: record.settlementAddress,
      function: "fill",
      args: fillParameters(record, recipient, swapChainXdr, this.requireLimitOrderConfig().routeFormat),
      auth: record.authorization ? [record.authorization] : [],
    });
    const operationXdr = operation.toXDR();
    const fixedOperation = xdr.Operation.fromXDR(operationXdr);
    const transaction = await this.engine.buildTransaction(filler, fixedOperation);
    const simulation = await this.server.simulateTransaction(transaction, undefined, "enforce");
    if (rpc.Api.isSimulationError(simulation)) {
      throw classifyContractError(simulation.error, undefined, simulation.events) ?? new AquariusError(
        `limit-order fill simulation failed: ${simulation.error}`,
      );
    }
    const resultValue = simulation.result?.retval;
    if (!resultValue) {
      throw new AquariusError("limit-order fill simulation returned no receipt");
    }
    const receipt = validateFillReceipt(record, recipient, resultValue);
    const expectedAuth = fixedOperation.body.type === "invokeHostFunction"
      ? fixedOperation.body.invokeHostFunctionOp.auth : [];
    const rpcAuth = simulation.result?.auth ?? [];
    if (rpcAuth.length && (rpcAuth.length !== expectedAuth.length || rpcAuth.some(
      (entry, index) => !Buffer.from(entry.toXDR()).equals(Buffer.from(expectedAuth[index].toXDR())),
    ))) {
      throw new AquariusError("limit-order simulation changed authorization");
    }
    const prepared = await this.assembleLimitOrderFill(transaction, simulation, xdr.Operation.fromXDR(operationXdr));
    return new PreparedLimitOrderFill(
      record,
      receipt,
      this.engine.maximumFee(prepared),
      prepared.toXDR(),
      async () => {
        const result = await this.engine.signAndSubmit(prepared, signer);
        const confirmedReceipt = validateFillReceipt(record, recipient, result.returnValue!);
        return { txHash: result.txHash, order: record, receipt: confirmedReceipt };
      },
    );
  }

  /** Assemble an already simulated fixed operation with the configured CPU and fee
   * headroom. Does not simulate, sign, submit, or restore storage. */
  async assembleTransaction(
    transaction: Transaction,
    operation: xdr.Operation,
    simulation: rpc.Api.SimulateTransactionSuccessResponse,
  ): Promise<Transaction> {
    return this.engine.assemble(transaction, operation, simulation);
  }

  /** @internal Exposed for deterministic simulation/assembly tests. */
  async assembleLimitOrderFill(
    transaction: import("@stellar/stellar-sdk").Transaction,
    simulation: rpc.Api.SimulateTransactionSuccessResponse,
    operation: xdr.Operation,
  ): Promise<import("@stellar/stellar-sdk").Transaction> {
    return this.engine.assemble(transaction, operation, simulation, this.signer);
  }

  private limitOrderSubmitter(): PreparedLimitOrderActions["submitTransaction"] {
    let signed: Transaction | FeeBumpTransaction | undefined;
    let originalXdr: string | undefined;
    return async (transactionXdr, onFeeBump) => {
      if (originalXdr !== transactionXdr) {
        signed = undefined;
        originalXdr = transactionXdr;
      }
      const transaction = new Transaction(transactionXdr, this.network.passphrase);
      const confirmation = async (tx: Transaction | FeeBumpTransaction): Promise<LimitOrderTransactionResult | undefined> => {
        const hash = Buffer.from(tx.hash()).toString("hex");
        const result = await this.server.getTransaction(hash).catch(error => {
          if (!(tx instanceof FeeBumpTransaction)) throw error;
          const unknown = new AquariusError("Could not confirm the fee bump placement.", hash);
          unknown.cause = error;
          throw unknown;
        });
        this.engine.checkConfirmation(result, hash);
        if (result.status === rpc.Api.GetTransactionStatus.SUCCESS) {
          return {
            status: "confirmed",
            transactionHash: hash,
            ledger: result.ledger,
            createdAt: result.createdAt,
          };
        }
        if (result.status === rpc.Api.GetTransactionStatus.FAILED) {
          signed = undefined;
          return { status: "failed" };
        }
        return undefined;
      };
      // The outer hash binds the inner signatures, so it only exists after
      // signing. Retain the signed envelope across unknown submission results.
      if (signed || !this.engine.usesFeeBump) {
        const previous = await confirmation(signed ?? transaction);
        if (previous) {
          if (signed instanceof FeeBumpTransaction) onFeeBump(signed);
          return previous;
        }
      }
      const signer = this.requireSigner();
      const checkInner = async (inner: Transaction) => {
        const checked = assertLimitOrderTransaction(transaction, inner.toXDR());
        assertLimitOrderSignatures(checked, await this.fetchHorizonAccount(transaction.source));
      };
      if (signer.publicKey() !== transaction.source) {
        throw new AquariusError("The connected account changed. Review the order again.");
      }
      if (!signed) {
        signed = await this.engine.signForSubmission(transaction, signer, checkInner);
      } else {
        await checkInner(signed instanceof FeeBumpTransaction ? signed.innerTransaction : signed);
      }
      if (signer.publicKey() !== transaction.source) {
        throw new AquariusError("The connected account changed. Review the order again.");
      }
      if (signed instanceof FeeBumpTransaction) {
        this.engine.checkSigners(transaction.source, signer);
        onFeeBump(signed);
      }
      await this.engine.submitSignedTransaction(signed);
      const result = await confirmation(signed);
      if (!result) {
        throw new AquariusError(
          "The placement transaction is not confirmed yet.", Buffer.from(signed.hash()).toString("hex"),
        );
      }
      return result;
    };
  }

  private async buildLimitOrderCancel(record: LimitOrderRecord): Promise<string> {
    this.limitOrderMakerSigner(record);
    const operation = this.buildLimitOrderCancelOperation(record);
    return (
      await this.engine.prepare(record.order.maker, () => operation)
    ).toXDR();
  }

  private async cancelLimitOrder(
    record: LimitOrderRecord,
  ): Promise<OnchainLimitOrderReceipt> {
    const signer = this.limitOrderMakerSigner(record);
    const operation = this.buildLimitOrderCancelOperation(record);
    const transaction = await this.engine.prepare(
      record.order.maker,
      () => operation,
      signer,
    );
    const result = await this.engine.signAndSubmit(transaction, signer);
    return { orderId: record.orderId, txHash: result.txHash };
  }

  private limitOrderRecordActions() {
    return {
      prepareLimitOrderFill: (
        record: LimitOrderRecord,
        swapChainXdr: string | SwapSplitPlan,
        rewardTo?: string,
      ) => this.prepareLimitOrderFill(record, swapChainXdr, rewardTo),
      buildLimitOrderCancel: (record: LimitOrderRecord) =>
        this.buildLimitOrderCancel(record),
      cancelLimitOrder: (record: LimitOrderRecord) =>
        this.cancelLimitOrder(record),
    };
  }

  private buildLimitOrderCancelOperation(record: LimitOrderRecord): xdr.Operation {
    const args = [record.order.orderScVal];
    return Operation.invokeContractFunction({
      contract: record.settlementAddress,
      function: "cancel",
      args,
      auth: [sourceAccountEntry(authorizedInvocation(record.settlementAddress, "cancel", args))],
    });
  }

  private limitOrderMakerSigner(record: LimitOrderRecord): Signer {
    this.validateLimitOrderContext(record);
    const signer = this.requireSigner();
    if (signer.publicKey() !== record.order.maker) {
      throw new AquariusError("the signer is not the limit-order maker");
    }
    return signer;
  }

  private onchainLimitOrderActions(): OnchainLimitOrderActions {
    return {
      buildPlacement: async order => {
        const signer = this.requireSigner();
        const operation = await this.buildOnchainLimitOrderOperation(order);
        const tx = await this.engine.prepare(signer.publicKey(), () => operation);
        return tx.toXDR();
      },
      place: async order => {
        const signer = this.requireSigner();
        const operation = await this.buildOnchainLimitOrderOperation(order);
        const tx = await this.engine.prepare(signer.publicKey(), () => operation, signer);
        const result = await this.engine.signAndSubmit(tx, signer);
        return { orderId: order.orderId, txHash: result.txHash };
      },
      buildCancel: async order => {
        const signer = this.requireSigner();
        const operation = this.buildOnchainLimitOrderCancelOperation(order);
        const tx = await this.engine.prepare(signer.publicKey(), () => operation);
        return tx.toXDR();
      },
      cancel: async order => {
        const signer = this.requireSigner();
        const operation = this.buildOnchainLimitOrderCancelOperation(order);
        const tx = await this.engine.prepare(signer.publicKey(), () => operation, signer);
        const result = await this.engine.signAndSubmit(tx, signer);
        return { orderId: order.orderId, txHash: result.txHash };
      },
    };
  }

  private async buildOnchainLimitOrderOperation(
    order: OnchainLimitOrder,
  ): Promise<xdr.Operation> {
    const config = this.requireLimitOrderConfig(true);
    if (order.settlementAddress !== config.settlement ||
        order.networkPassphrase !== this.network.passphrase ||
        order.maker !== this.requireSigner().publicKey()) {
      throw new AquariusError("limit order does not match the client execution context");
    }
    if (await this.getLimitOrderExecutorReward() !== order.executorRewardXlm) {
      throw new AquariusError("settlement executor reward changed; review the order again");
    }
    const xlmToken = Asset.native().contractId(this.network.passphrase);
    const currentAllowances = new Map<string, bigint>();
    for (const token of order.requiredAllowances(xlmToken).keys()) {
      const value = await this.readContract(token, "allowance", [
        new Address(order.maker).toScVal(),
        new Address(order.settlementAddress).toScVal(),
      ]);
      currentAllowances.set(token, BigInt(scValToNative(value) as bigint));
    }
    const args = buildOnchainPlacementArgs(order, currentAllowances, xlmToken);
    const calls = args[1].type === "scvVec" ? args[1].vec! : [];
    const subInvocations = calls.map(call => {
      if (call.type !== "scvVec" || !call.vec) throw new AquariusError("Invalid placement batch");
      const [target, name, parameters] = call.vec;
      if (parameters.type !== "scvVec" || !parameters.vec) throw new AquariusError("Invalid placement arguments");
      const functionName = scValToNative(name) as string;
      // Settlement commits only (order_id, expires_at_ledger) in require_auth_for_args.
      const authArgs = functionName === "place_contract_order" ? parameters.vec.slice(1) : parameters.vec;
      return authorizedInvocation(scValToNative(target) as string, functionName, authArgs);
    });
    return Operation.invokeContractFunction({
      contract: config.batcher!,
      function: "batch",
      args,
      auth: [sourceAccountEntry(authorizedInvocation(config.batcher!, "batch", args, subInvocations))],
    });
  }

  private buildOnchainLimitOrderCancelOperation(order: OnchainLimitOrder): xdr.Operation {
    const args = [order.orderScVal];
    return Operation.invokeContractFunction({
      contract: order.settlementAddress,
      function: "cancel",
      args,
      auth: [sourceAccountEntry(authorizedInvocation(order.settlementAddress, "cancel", args))],
    });
  }

  /**
   * Whether a swap that pays `recipient` in `asset` authorizes the asset's
   * `trust(signer)`: a classic asset other than XLM, paid to the signer, who
   * does not issue it. The contract opens a missing trustline with it;
   * `trust` on an existing line needs no authorization.
   */
  private authorizesReceiveTrustline(asset: Asset | string, recipient: string): boolean {
    const user = this.requireSigner().publicKey();
    return asset instanceof Asset && asset.code !== undefined && asset.issuer !== undefined
      && recipient === user && asset.issuer !== user;
  }

  /**
   * Mirrors the transaction shape used by the Aquarius web app: explicit
   * authorization of the router call and its token-transfer sub-invocation
   * with exact amounts, so wallets present a bounded approval. For
   * strict-receive the authorized transfer is maxIn — the contract pulls the
   * maximum and refunds the difference. With `receiveTrustline`, the call
   * also authorizes that asset's `trust(user)` before the transfer, with
   * which the contract opens a missing trustline.
   */
  private buildSwapOperation(
    parsed: ParsedRoute,
    exactInput: boolean,
    tokenIn: string,
    providerFee?: ProviderFeeConfig,
    receiveTrustline?: Asset,
  ): xdr.Operation {
    const signer = this.requireSigner();
    const user = signer.publicKey();
    const contractId = providerFee?.contractId ?? this.network.router;
    let fn = exactInput ? "swap_chained" : "swap_chained_strict_receive";
    const amount = exactInput ? parsed.amountIn : parsed.amountOut;
    const transferAmount = exactInput ? parsed.amountIn : parsed.guard;

    const args: xdr.ScVal[] = [new Address(user).toScVal()];
    if (providerFee?.recipient !== undefined) {
      fn += "_to";
      args.push(new Address(providerFee.recipient).toScVal());
    }
    args.push(
      xdr.ScVal.fromXdr(parsed.swapChainXdr, "base64"),
      new Address(tokenIn).toScVal(),
      nativeToScVal(amount, { type: "u128" }),
      nativeToScVal(parsed.guard, { type: "u128" }),
    );
    if (providerFee) {
      args.push(nativeToScVal(providerFee.feeFraction, { type: "u32" }));
    }

    // With a provider fee the collector is the invoked contract: it pulls
    // the tokens from the user, takes its cut, and drives the router as
    // itself — so both the call and the bounded transfer target it.
    const transferInvocation = authorizedInvocation(tokenIn, "transfer", [
      new Address(user).toScVal(),
      new Address(contractId).toScVal(),
      nativeToScVal(transferAmount, { type: "i128" }),
    ]);

    const subInvocations = [transferInvocation];
    if (receiveTrustline) {
      subInvocations.unshift(authorizedInvocation(
        receiveTrustline.contractId(this.network.passphrase),
        "trust",
        [new Address(user).toScVal()],
      ));
    }
    return Operation.invokeContractFunction({
      contract: contractId,
      function: fn,
      args,
      auth: [sourceAccountEntry(authorizedInvocation(contractId, fn, args, subInvocations))],
    });
  }

  private async fetchHorizonAccount(
    publicKey: string,
  ): Promise<LimitOrderAccount> {
    const response = await fetch(`${this.network.horizonUrl}/accounts/${publicKey}`, {
      signal: AbortSignal.timeout(HTTP_TIMEOUT_MS),
    });
    if (!response.ok) {
      throw new AquariusError(`Account lookup failed: HTTP ${response.status}`);
    }
    return (await response.json()) as LimitOrderAccount;
  }

  private requireSigner(): Signer {
    if (!this.signer) {
      throw new AquariusError("This operation requires a signer — pass one in the client config");
    }
    return this.signer;
  }

  private limitOrderApiUrl(): string {
    const url = this.requireLimitOrderConfig().apiUrl ?? this.network.limitOrdersApiUrl;
    if (!url) throw new AquariusError("No limit-order API URL configured for this network");
    return url;
  }

  private parseLimitOrderRecord(payload: Record<string, unknown>): LimitOrderRecord {
    const config = this.requireLimitOrderConfig();
    return parseLimitOrderRecord(payload, {
      networkPassphrase: this.network.passphrase,
      settlementAddress: config.settlement,
      xlmToken: Asset.native().contractId(this.network.passphrase),
      actions: this.limitOrderRecordActions(),
    });
  }

  private validateLimitOrderContext(record: LimitOrderRecord): void {
    const config = this.requireLimitOrderConfig();
    if (record.settlementAddress !== config.settlement) {
      throw new AquariusError("limit order targets another settlement contract");
    }
    const expectedNetworkId = Buffer.from(hash(Buffer.from(this.network.passphrase))).toString("hex");
    if (record.networkId !== expectedNetworkId) {
      throw new AquariusError("limit order targets another network");
    }
    const validated = this.parseLimitOrderRecord(record.raw);
    if (
      validated.orderId !== record.orderId ||
      validated.status !== record.status ||
      !Buffer.from(validated.order.orderScVal.toXDR()).equals(Buffer.from(record.order.orderScVal.toXDR())) ||
      (validated.authorization ? Buffer.from(validated.authorization.toXDR()).toString("base64") : null) !==
        (record.authorization ? Buffer.from(record.authorization.toXDR()).toString("base64") : null)
    ) {
      throw new AquariusError(
        "limit-order record differs from its canonical payload",
      );
    }
  }

  private requireLimitOrderConfig(requireBatcher = false): LimitOrderConfig {
    if (!this.limitOrderConfig) {
      throw new AquariusError(
        "Limit orders require trusted settlement configuration",
      );
    }
    if (requireBatcher && !this.limitOrderConfig.batcher) {
      throw new AquariusError(
        "On-chain placement requires trusted batcher configuration",
      );
    }
    return this.limitOrderConfig;
  }
}
