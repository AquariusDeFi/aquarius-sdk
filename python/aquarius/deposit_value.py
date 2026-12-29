"""The value guard of a deposit into a volatile or stable pool.

Pool shares are whole numbers: a pool charges the full amounts and rounds the
minted shares down, so the part of a deposit below one share goes to the shares
that already exist. With ``supply`` existing shares, a deposit worth
``minted + f`` shares (``0 <= f < 1``) loses the fraction
``f * supply / ((supply + minted) * (minted + f))`` of what it pays, which is
always below ``supply / ((supply + minted) * (minted + 1))``.
"""

from __future__ import annotations

from fractions import Fraction

from .errors import AquariusError

# The largest part of a deposit that may be lost to share rounding.
_MAX_LOSS = Fraction(1, 100)

# From this many minted shares up, the rounding loss is within the limit for
# any share supply: it is below 1 / (minted + 1).
SAFE_MINTED_SHARES = int(1 / _MAX_LOSS) - 1


def check_deposit_value(
    *, pool_type: str, amounts: list[int], minted: int, supply: int, reserves: list[int],
) -> None:
    """Refuse a deposit that would lose more than the limit to share rounding.

    ``amounts`` is what the pool would charge, in sorted-token order, ``minted``
    the shares it would mint; ``supply`` and ``reserves`` are the pool's before
    the deposit.
    """
    if supply == 0:
        return  # the first deposit owns the whole pool

    def largest_loss(shares: int) -> Fraction:
        return Fraction(supply, (supply + shares) * (shares + 1))

    loss = largest_loss(minted)
    if loss <= _MAX_LOSS:
        return
    if pool_type == "volatile":
        # Both tokens are charged in the pool ratio, so what the minted shares
        # redeem is comparable with the payment token by token. A stable pool
        # takes any ratio and charges an imbalance fee, so there the bound decides.
        loss = max((
            Fraction(paid * supply - minted * reserve, paid * (supply + minted))
            for paid, reserve in zip(amounts, reserves) if paid > 0
        ), default=Fraction(0))
        if loss <= _MAX_LOSS:
            return

    advice = "Deposit a larger amount"
    if minted > 0:
        enough = minted
        while largest_loss(enough) > _MAX_LOSS:
            enough += 1
        times = (enough + minted - 1) // minted
        advice = f"Depositing about {times} times these amounts should be enough"
    hundredths = int(loss * 10_000)
    raise AquariusError(
        "This deposit is too small for the pool's share price: shares are whole numbers, so it "
        f"would mint {minted} and lose {'' if pool_type == 'volatile' else 'up to '}"
        f"{hundredths // 100}.{hundredths % 100:02d}% of the amount paid to rounding "
        f"(the limit is {int(_MAX_LOSS * 100)}%). {advice}, or use another pool."
    )


def minimum_shares(estimated: int, slippage: float) -> int:
    """The minimum shares a deposit accepts: the estimate reduced by ``slippage``,
    but never below the count that keeps the rounding loss within the limit.
    An estimate under that count is accepted only in full.
    """
    reduced = estimated * round((1 - slippage) * 10_000) // 10_000
    return max(reduced, min(estimated, SAFE_MINTED_SHARES))
