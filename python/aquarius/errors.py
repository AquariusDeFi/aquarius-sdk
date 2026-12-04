from __future__ import annotations

import base64
import re


class AquariusError(Exception):
    """Base class for every error this SDK raises."""

    def __init__(self, message: str, tx_hash: str | None = None):
        super().__init__(message)
        self.tx_hash = tx_hash


class APIHTTPError(AquariusError):
    """A public API HTTP failure; retry_after is seconds, or None when unavailable.

    The SDK does not retry the request. Response bodies and headers are not retained.
    """

    def __init__(self, message: str, *, status_code: int, retry_after: float | None = None):
        super().__init__(message)
        self.status_code = status_code
        self.retry_after = retry_after


class NoRouteError(AquariusError):
    """The find-path API found no route for the requested pair and amount."""


class SlippageError(AquariusError):
    """The pool moved past your guard (contract errors 2005 / 2006 / 2020). Re-quote and retry."""

    _requote_thunk = None

    def requote(self):
        """A fresh quote for the same parameters."""
        if self._requote_thunk is None:
            raise AquariusError("requote() is only available on errors raised by execute()")
        return self._requote_thunk()

    def attach_requote(self, thunk) -> "SlippageError":
        self._requote_thunk = thunk
        return self


class PausedError(AquariusError):
    """Operations paused by an emergency kill switch (contract errors 205-207, 2139). Not your bug."""


class UserRejectedError(AquariusError):
    """The signer (wallet) rejected the transaction."""


class TxTimeoutError(AquariusError):
    """The transaction was not confirmed within the polling window. Safe to retry."""


class NoTrustlineError(AquariusError):
    """The receiving account holds no trustline for the output asset."""


class ResourceLimitError(AquariusError):
    """Simulation or declared transaction resources exceed a network limit."""

    def __init__(self, message, tx_hash=None, *, resource=None, used=None, limit=None):
        super().__init__(message, tx_hash)
        self.resource, self.used, self.limit = resource, used, limit


class StaleSimulationError(AquariusError):
    """The ledger footprint changed between simulation and execution.

    Safe to retry: rebuilding the transaction re-simulates against current state.
    """


# Wallet-rejection messages across signers: Freighter, WalletConnect, Ledger.
_USER_REJECTED_MESSAGES = (
    "the user rejected this request.",
    "cancelled_by_user",
    "transaction cancelled by the user",
)

_CONTRACT_ERROR_RE = re.compile(r"Error\(Contract, #(\d+)\)")
_PAUSED_CODES = {205, 206, 207, 2139}
_SLIPPAGE_CODES = {2005, 2006, 2020}

# Known contract error codes without a dedicated error class — the code alone
# is opaque, so attach what it means (concentrated position management).
_CONTRACT_MESSAGES = {
    3001: "market allocations exceed 100%",
    3005: "no pairs provided",
    3006: "no active votes",
    3007: "pair not found",
    3008: "invalid pair",
    3009: "calculation not started",
    3011: "page already processed",
    3012: "invalid page",
    3013: "not all pages processed",
    3018: "more than eight markets in this lane",
    3021: "duplicate pair",
    3026: "unauthorized",
    3027: "calculation expired",
    3028: "invalid voting change",
    3029: "invalid voting revision",
    3030: "no voting power source for this lane",
    3031: "funded voting history requires adapter hints",
    3034: "invalid claim input",
    3035: "invalid claim state",
    3036: "claim overflow",
    3038: "invalid history context",
    3039: "invalid finalized generation",
    4001: "invalid proposal type",
    4002: "too many actions",
    4003: "no actions for asset proposal",
    4004: "too many active proposals",
    4005: "proposal not found",
    4006: "invalid status",
    4007: "discussion too short",
    4008: "invalid amount",
    4009: "not proposal creator",
    4010: "proposal expired",
    4011: "voting not ended",
    4012: "voting not started",
    4013: "unauthorized",
    4014: "no voting power",
    4015: "reward not found",
    4016: "reward already claimed",
    4018: "no active vote",
    4019: "arithmetic error",
    4020: "invalid quorum",
    4021: "the proposal content hash or version has changed",
    4022: "invalid proposal action",
    4023: "invalid legacy id",
    4024: "invalid content version",
    4025: "invalid source version for the proposal start",
    4026: "ballot exceeds available voting power",
    212: "position not found",
    213: "insufficient liquidity",
    2107: "tick out of bounds",
    2109: "tick not aligned to the pool's tick spacing",
    2110: "tick_lower must be below tick_upper",
    2114: "amount must be greater than zero",
    2119: "too many positions for this account",
    2120: "liquidity amount too large",
}


def is_user_rejection(error: object) -> bool:
    message = str(error).lower()
    return any(m in message for m in _USER_REJECTED_MESSAGES)


# The token contract reports a missing trustline in its diagnostic output.
# Checked before contract codes: the same situation surfaces under different
# codes depending on where in the chain the payout fails.
_TRUSTLINE_MARKER = "trustline entry is missing"
_NO_TRUSTLINE_MESSAGE = (
    "The output recipient holds no trustline for the output asset — "
    "create the trustline on that recipient before retrying"
)


def classify_contract_code(code: int, tx_hash: str | None = None) -> AquariusError:
    """Map a numeric contract error code to a typed error."""
    if code in _SLIPPAGE_CODES:
        return SlippageError(
            f"Price moved past your guard (contract error #{code}) — re-quote and retry",
            tx_hash,
        )
    if code in _PAUSED_CODES:
        return PausedError(
            f"Operations are paused for this pool (contract error #{code}) — not an integration bug",
            tx_hash,
        )
    detail = _CONTRACT_MESSAGES.get(code)
    if detail:
        return AquariusError(f"Contract error #{code}: {detail}", tx_hash)
    return AquariusError(f"Contract error #{code}", tx_hash)


def classify_contract_error(
    message: str, tx_hash: str | None = None, *, events_xdr: list[str] | None = None
) -> AquariusError | None:
    """Map a simulation/prepare failure string to a typed error.

    Contract failures surface as substrings like ``Error(Contract, #2006)``.
    """
    cause = error_from_diagnostics(events_xdr, tx_hash)
    if cause is not None:
        return cause
    # RPC's text log is newest first. Preserve a genuine trustline failure
    # when XDR events are unavailable, without diagnosing earlier caught probes.
    failure = message.split("\n", 1)[0]
    error_lines: list[str] = []
    if "Event log (newest first):" in message:
        for line in message.splitlines():
            if not re.match(r"\s*\d+:", line):
                continue
            if re.search(r"topics:\s*\[\s*error\b", line):
                error_lines.append(line)
            elif error_lines:
                break
    message = failure
    if _TRUSTLINE_MARKER in failure or any(_TRUSTLINE_MARKER in line for line in error_lines):
        return NoTrustlineError(_NO_TRUSTLINE_MESSAGE, tx_hash)
    match = _CONTRACT_ERROR_RE.search(message)
    if match:
        return classify_contract_code(int(match.group(1)), tx_hash)
    if "Error(Budget, ExceededLimit)" in message:
        return ResourceLimitError(
            "The call exceeded Soroban resource limits — for swaps this usually means too many hops",
            tx_hash,
        )
    return None


def error_from_diagnostics(
    events_xdr: list[str] | None, tx_hash: str | None = None
) -> AquariusError | None:
    """Typed error from a failed transaction's diagnostic events, if determinable.

    Only the trailing cascade of error events is diagnosed — that is the
    failure that actually took the transaction down. Earlier error events can
    be handled probes inside try_call (a reward-boost balance check on an
    account without that trustline is routine) and must not drive the
    diagnosis.
    """
    from stellar_sdk.xdr import DiagnosticEvent, SCErrorType, SCValType

    decoded: list[tuple[str, object, bool]] = []
    for raw in events_xdr or []:
        try:
            event = DiagnosticEvent.from_xdr(raw)
            topics = event.event.body.v0.topics
            is_error = any(
                t.type == SCValType.SCV_SYMBOL and t.sym.sc_symbol == b"error" for t in topics
            )
            decoded.append((raw, event, is_error))
        except Exception:  # noqa: BLE001 — a single undecodable event never masks the rest
            continue

    cascade: list[tuple[str, object]] = []
    seen_error = False
    for raw, event, is_error in reversed(decoded):
        if is_error:
            seen_error = True
            cascade.append((raw, event))
        elif seen_error:
            break

    if not cascade:
        return None

    code: int | None = None
    storage = False
    for raw, event in cascade:
        if _TRUSTLINE_MARKER.encode() in base64.b64decode(raw):
            return NoTrustlineError(_NO_TRUSTLINE_MESSAGE, tx_hash)
        for topic in event.event.body.v0.topics:
            if topic.type != SCValType.SCV_ERROR:
                continue
            if topic.error.type == SCErrorType.SCE_CONTRACT and code is None:
                code = topic.error.contract_code.uint32
            elif topic.error.type == SCErrorType.SCE_STORAGE:
                storage = True
    if code is not None:
        return classify_contract_code(code, tx_hash)
    if storage:
        return StaleSimulationError(
            "The ledger footprint changed between simulation and execution — "
            "rebuild the transaction and retry",
            tx_hash,
        )
    return None
