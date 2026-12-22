"""aquarius-sdk — the Python SDK for the Aquarius protocol on Stellar.

Swaps (quote/execute in both modes), pools, liquidity, and rewards,
with trustline and friendbot helpers, typed errors, and escape hatches.
"""

from .api import ApiClient, ParsedRoute, parse_find_path_response
from .assets import XLM, Asset
from .fee_bump import build_fee_bump
from .client import AquariusClient, ProviderFeeConfig, Quote, Receipt
from .collector import ClaimedFees, FeeCollector
from .concentrated import (
    MAX_TICK,
    MIN_TICK,
    ClaimFeesResult,
    ConcentratedDepositResult,
    ConcentratedPosition,
    ConcentratedWithdrawResult,
    PositionRangeStatus,
    PositionValue,
    Slot0,
    price_at_tick,
    range_status,
    snap_tick,
    tick_from_price,
)
from .errors import (
    APIHTTPError,
    AquariusError,
    NoRouteError,
    NoTrustlineError,
    PausedError,
    SlippageError,
    StaleSimulationError,
    ResourceLimitError,
    TxTimeoutError,
    UserRejectedError,
)
from .networks import NETWORKS, NetworkConfig
from .limit_orders import (
    LimitOrder,
    LimitOrderConfig,
    LimitOrderFillReceipt,
    LimitOrderFillResult,
    LimitOrderPage,
    LimitOrderRecord,
    OnchainLimitOrder,
    OnchainLimitOrderReceipt,
    PreparedLimitOrderFill,
    build_onchain_placement_args,
    fill_parameters,
    parse_limit_order_record,
    route_scval_from_swap_chain,
    validate_authorization_tree,
    validate_fill_receipt,
    validate_onchain_limit_order_draft,
)
from .pool import ClaimResult, DepositResult, Pool, PoolQuote, Position, WithdrawResult

from .split_swap import (
    SwapSplitPart,
    SwapSplitPlan,
    normalize_swap_split_plan,
    get_swap_minimum,
    get_swap_split_result,
    build_swap_split_operation,
    sell_amount_to_raw,
)
from .swap_resources import (
    SwapResourceLimits,
    SwapInvocation,
    load_swap_resource_limits,
    assert_swap_resources,
    assert_swap_authorization,
)

from .ice import IceContracts
from .submit import FeeBump
from .resource_retry import PreparedSwapWithBudget, SwapResourceRetryEvent, prepare_swap_with_resource_retry

__version__ = "0.8.3"

__all__ = [
    "build_fee_bump",
    "IceContracts",
    "sell_amount_to_raw",
    "SwapResourceLimits",
    "SwapInvocation",
    "load_swap_resource_limits",
    "assert_swap_resources",
    "assert_swap_authorization",
    "SwapSplitPart",
    "SwapSplitPlan",
    "normalize_swap_split_plan",
    "get_swap_minimum",
    "get_swap_split_result",
    "build_swap_split_operation",
    "APIHTTPError",
    "ApiClient",
    "AquariusClient",
    "AquariusError",
    "Asset",
    "NETWORKS",
    "NetworkConfig",
    "ClaimFeesResult",
    "ClaimedFees",
    "LimitOrder",
    "LimitOrderConfig",
    "LimitOrderFillReceipt",
    "LimitOrderFillResult",
    "LimitOrderPage",
    "LimitOrderRecord",
    "OnchainLimitOrder",
    "OnchainLimitOrderReceipt",
    "PreparedLimitOrderFill",
    "build_onchain_placement_args",
    "fill_parameters",
    "parse_limit_order_record",
    "route_scval_from_swap_chain",
    "validate_authorization_tree",
    "validate_fill_receipt",
    "validate_onchain_limit_order_draft",
    "ClaimResult",
    "ConcentratedDepositResult",
    "ConcentratedPosition",
    "ConcentratedWithdrawResult",
    "DepositResult",
    "FeeCollector",
    "FeeBump",
    "MAX_TICK",
    "MIN_TICK",
    "PositionRangeStatus",
    "PositionValue",
    "Slot0",
    "price_at_tick",
    "range_status",
    "snap_tick",
    "tick_from_price",
    "NoRouteError",
    "NoTrustlineError",
    "ParsedRoute",
    "Pool",
    "PoolQuote",
    "Position",
    "ProviderFeeConfig",
    "WithdrawResult",
    "PausedError",
    "Quote",
    "Receipt",
    "SlippageError",
    "StaleSimulationError",
    "ResourceLimitError",
    "PreparedSwapWithBudget",
    "SwapResourceRetryEvent",
    "prepare_swap_with_resource_retry",
    "TxTimeoutError",
    "UserRejectedError",
    "XLM",
    "parse_find_path_response",
]
