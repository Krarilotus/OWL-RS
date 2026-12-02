"""The release gate's inference (benches/PROTOCOL.md §5; research round 8, 19 Oct 2026).

One question per hypothesis, declared before any result (the family): does the candidate lose
on this dimension (a case's series, metric, against one baseline)? The unit is a block: each
case runs base, main, cand, cand, main, base back to back, so every side's runs are centred on
the same instant whatever their durations (a palindrome of whole passes isn't: passes of
different lengths shift a case's time on each side). A block's contrast is the log ratio of the
candidate's median to the baseline's in that block. With builds in several code layouts each
block runs one layout on every side, and the blocks of a layout are averaged first: the layout is
the outer unit, so its variance (tau^2 / K) stays in the error however many blocks repeat it.

- The test is one-sided for a loss, a t-test on the units' mean log contrast (the model of the
  power table: independent, roughly normal log contrasts). Its calibration is checked on A/A data
  (benches/probes/gate-power.py); an exact sign-flip p-value is reported beside it where the
  units are few enough to enumerate, as a check on the t-test's tails, not used to decide.
- Rounds are prespecified: a loss counts when two consecutive rounds show it, round 1 and 2, or 2
  and 3 for one first seen while confirming another; their p-value is the larger of the two, the
  two pairs weighted 0.9 and 0.1 (a Bonferroni split, so either path stays valid).
- Holm over the whole family at alpha 0.05 decides: what it rejects is a confirmed loss, what it
  doesn't passes at the end of the budget. No interim look, no relative tolerance.
- A difference within the counter's own resolution (whole MiB, whole microseconds) that the test
  doesn't reject is `unresolved`, reported, never `neutral`.
"""
from __future__ import annotations

import itertools
import math
import statistics
from functools import lru_cache

ALPHA = 0.05
PAIR_WEIGHTS = (0.9, 0.1)  # rounds (1, 2), then (2, 3)
EXACT_SIGN_FLIP = 16       # units up to which the sign-flip p-value is enumerated exactly


# --- Student's t, without SciPy ----------------------------------------------------------------

def _betacf(a: float, b: float, x: float) -> float:
    """The continued fraction of the regularized incomplete beta function (Numerical Recipes)."""
    qab, qap, qam = a + b, a + 1, a - 1
    c, d = 1.0, 1.0 - qab * x / qap
    d = 1.0 / (d if abs(d) > 1e-300 else 1e-300)
    h = d
    for m in range(1, 400):
        m2 = 2 * m
        aa = m * (b - m) * x / ((qam + m2) * (a + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > 1e-300 else 1e-300)
        c = 1.0 + aa / c if abs(1.0 + aa / c) > 1e-300 else 1e-300
        h *= d * c
        aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > 1e-300 else 1e-300)
        c = 1.0 + aa / c if abs(1.0 + aa / c) > 1e-300 else 1e-300
        delta = d * c
        h *= delta
        if abs(delta - 1.0) < 1e-15:
            break
    return h


def betainc(a: float, b: float, x: float) -> float:
    """I_x(a, b), the regularized incomplete beta function."""
    if x <= 0:
        return 0.0
    if x >= 1:
        return 1.0
    front = math.exp(math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b) + a * math.log(x) + b * math.log1p(-x))
    if x < (a + 1) / (a + b + 2):
        return front * _betacf(a, b, x) / a
    return 1.0 - front * _betacf(b, a, 1 - x) / b


def t_sf(t: float, df: float) -> float:
    """P(T > t) for Student's t with `df` degrees of freedom."""
    if math.isinf(t):
        return 0.0 if t > 0 else 1.0
    tail = 0.5 * betainc(df / 2, 0.5, df / (df + t * t))
    return tail if t > 0 else 1.0 - tail


@lru_cache(maxsize=256)
def t_ppf(q: float, df: float) -> float:
    """The `q` quantile of Student's t (bisection on t_sf; for intervals, not decisions)."""
    lo, hi = -1e3, 1e3
    for _ in range(200):
        mid = (lo + hi) / 2
        if 1.0 - t_sf(mid, df) < q:
            lo = mid
        else:
            hi = mid
    return (lo + hi) / 2


# --- one hypothesis ----------------------------------------------------------------------------

def units(contrasts: list[float], layouts: list) -> list[float]:
    """The outer units: the mean contrast of each layout's blocks (each block its own unit when
    every block has its own layout, or none is recorded). With one layout the blocks are the
    units: one build per side has no layout variance to show, its layout is part of the binaries
    as built (the gate with GATE_LAYOUT_SEEDS = 1)."""
    if not layouts or len(set(layouts)) in (1, len(layouts)):
        return list(contrasts)
    by: dict = {}
    for c, layout in zip(contrasts, layouts):
        by.setdefault(layout, []).append(c)
    return [statistics.fmean(v) for _, v in sorted(by.items(), key=lambda kv: str(kv[0]))]


def sign_flip_p(values: list[float]) -> float | None:
    """The exact one-sided sign-flip p-value of a mean above zero (None beyond EXACT_SIGN_FLIP)."""
    n = len(values)
    if n == 0 or n > EXACT_SIGN_FLIP:
        return None
    observed = sum(values)
    hits = sum(1 for signs in itertools.product((1, -1), repeat=n)
               if sum(s * v for s, v in zip(signs, values)) >= observed - 1e-12)
    return hits / 2 ** n


def _log_counter_step(step: float, scale: float) -> float:
    return math.log1p(step / scale) if step and scale > 0 else 0.0


def loss_test(contrasts: list[float], layouts: list | None = None, higher_is_better: bool = False,
              resolution: float = 0.0, scale: float = 1.0, floor: float = 0.0) -> dict:
    """The one-sided test of a loss over block contrasts (log new/base, one per block), the units
    being layouts where several blocks share one. `resolution`: the counter's step, in the
    measurement's unit, and `scale` the base level it is relative to (a log difference below
    resolution / scale that the test doesn't reject is `unresolved`). `floor`: the sd of one
    block's contrast between two copies of one build on this host (its A-A' run, noise_floor());
    the units' spread is taken as at least that (a unit of k blocks: floor / sqrt(k)), so a loss is
    clear against the noise measured between instances and sessions, not only against the few
    units' own spread (lks, 20 Oct 2026: two rounds of the same two files, x1.032 and x0.951, both
    at p = 0.001)."""
    signed = [(-c if higher_is_better else c) for c in contrasts]  # positive: worse
    u = units(signed, list(layouts or []))
    out = {"blocks": len(contrasts), "units": len(u), "mean_log": None, "p": 1.0, "p_sign_flip": None,
           "ci": None, "verdict": "incomplete"}
    if len(u) < 2:
        return out
    mean = statistics.fmean(u)
    sd = statistics.stdev(u)
    out["sample_sd"] = sd
    out["distinct_units"] = len(set(u))
    if floor > 0:
        least = floor / math.sqrt(len(contrasts) / len(u))
        out["floor"] = least
        if sd < least:
            sd, out["floored"] = least, True
    out["mean_log"] = mean
    out["p_sign_flip"] = sign_flip_p(u)
    if sd == 0:
        # Every unit alike (counters in whole steps tie often): no t, the exact sign-flip p of n
        # equal units, 2^-n, never 0 (A/A, 19 Oct 2026: ties gave p = 0 in both rounds).
        out["p"] = 0.5 ** len(u) if mean > 0 else 1.0
        out["ci"] = [mean, mean]
    else:
        t = mean / (sd / math.sqrt(len(u)))
        out["p"] = t_sf(t, len(u) - 1)
        half = t_ppf(0.975, len(u) - 1) * sd / math.sqrt(len(u))
        out["ci"] = [mean - half, mean + half]
    out["verdict"] = "measured"
    out["log_step"] = _log_counter_step(resolution, scale)
    if abs(mean) < out["log_step"]:
        out["below_resolution"] = True
    return out


# --- rounds and the family ---------------------------------------------------------------------

def combine_rounds(ps: list[float | None]) -> float:
    """A hypothesis's p-value over the prespecified rounds (p of rounds 1, 2, 3; None or missing:
    not run, 1): min(max(p1, p2) / 0.9, max(p2, p3) / 0.1), capped at 1."""
    p = [1.0 if x is None else x for x in (list(ps) + [None, None, None])[:3]]
    first = max(p[0], p[1]) / PAIR_WEIGHTS[0]
    second = max(p[1], p[2]) / PAIR_WEIGHTS[1]
    return min(1.0, first, second)


def holm(pvalues: dict, alpha: float = ALPHA) -> set:
    """The hypotheses Holm's step-down procedure rejects (family-wise error at most `alpha`,
    whatever the dependence)."""
    ordered = sorted(pvalues.items(), key=lambda kv: kv[1])
    m = len(ordered)
    rejected = set()
    for i, (key, p) in enumerate(ordered):
        if p > alpha / (m - i):
            break
        rejected.add(key)
    return rejected


SCREEN = ALPHA * PAIR_WEIGHTS[0]  # a round's p at most this screens a hypothesis for the next round


def split_rule(family: list[str], rounds_p: dict, rounds_run: dict) -> dict:
    """The rounds decided by sample splitting (Cox 1975; Wasserman and Roeder 2009; the gate's method note of
    2 Dec 2026): round 1 screens, S1 the hypotheses with p1 <= SCREEN; round 2, on layouts and blocks of its own,
    decides alone, Holm over S1 on p2 at 0.9 alpha; S2 the hypotheses round 2 tested, not rejected, with
    p2 <= SCREEN; round 3, fresh again, Holm over S2 on p3 at 0.1 alpha. Given the rounds before it a round's
    p-values of true nulls are uniform or larger, so the family-wise error stays at most alpha. `rounds_p`: a
    hypothesis's p of rounds 1 to 3 (None: not tested); `rounds_run`: the rounds its part ran. `pending`: a round
    that could reject it hasn't run; `level`: a pending hypothesis's first Holm step in that round, over the whole
    family's S1 or S2 (what its confirmation is sized for); `deciding`: the p its outcome rests on."""
    def p(h: str, k: int) -> float | None:
        return (list(rounds_p.get(h) or []) + [None] * 3)[k]
    s1 = [h for h in family if p(h, 0) is not None and p(h, 0) <= SCREEN]
    rejected = holm({h: 1.0 if p(h, 1) is None else p(h, 1) for h in s1}, ALPHA * PAIR_WEIGHTS[0])
    s2 = [h for h in family if h not in rejected and p(h, 1) is not None and p(h, 1) <= SCREEN]
    rejected |= holm({h: 1.0 if p(h, 2) is None else p(h, 2) for h in s2}, ALPHA * PAIR_WEIGHTS[1])
    level = {h: ALPHA * PAIR_WEIGHTS[0] / len(s1) for h in s1 if rounds_run.get(h, 1) < 2}
    level.update({h: ALPHA * PAIR_WEIGHTS[1] / len(s2) for h in s2 if h not in rejected and rounds_run.get(h, 1) < 3})
    deciding = {h: (p(h, 2) if h in s2 else p(h, 1) if h in s1 else p(h, 0)) for h in family}
    return {"rejected": rejected, "pending": list(level), "level": level, "s1": s1, "s2": s2,
            "deciding": {h: 1.0 if v is None else v for h, v in deciding.items()}}


def upper_percent(reading: dict, within_step: bool = False, steps: bool = True) -> float | None:
    """A reading's one-sided 95 % upper bound of its loss, in percent, its spread raised to its floor (loss_test
    has scaled the floor to the units); None where it bounds nothing: under two units, below the counter's step
    unless WITHIN_STEP. A reading on a counter with a step is bounded a step further up, on top of its sampling
    bound: each unit's truth lies within a step of its reading, and a base read at a step's bottom shifts every
    unit alike, which their spread doesn't show; two steps under five units, where every unit falling on the wrong
    side is likelier than 5 % (2^-n). Without a known step, a reading within it (WITHIN_STEP) or of a discrete
    counter (under four distinct units: its ties hide its spread) bounds nothing. STEPS false: the sampling bound
    alone (the after-landing timing's own rule, landing_lines, which reaches here only above the step)."""
    n = reading.get("units") or 0
    mean = reading.get("mean_log")
    if n < 2 or mean is None or not within_step and reading.get("below_resolution"):
        return None
    sd = max(reading["sample_sd"], reading.get("floor", 0.0))
    bound = mean + t_ppf(0.95, n - 1) * sd / math.sqrt(n)
    if reading.get("log_step") and steps:
        bound += (1 if n >= 5 else 2) * reading["log_step"]
    elif within_step or reading.get("distinct_units", n) < 4:
        return None
    return _ceil_percent(bound)


def detectable_percent(reading: dict, alpha: float, power: float = 0.90) -> float | None:
    """The loss a reading's units and spread would show at one-sided `alpha` with `power` (the normal-t
    approximation (t_{1-alpha} + t_power) sd / sqrt(n)), in percent; None with under two units or no spread."""
    n = reading.get("units") or 0
    sd = max(reading.get("sample_sd") or 0.0, reading.get("floor", 0.0))
    if n < 2 or sd <= 0:
        return None
    return _ceil_percent((t_ppf(1 - alpha, n - 1) + t_ppf(power, n - 1)) * sd / math.sqrt(n))


def units_needed(sd: float, alpha: float, loss: float, power: float, cap: int) -> int:
    """The fewest units (at least 2, at most `cap`) at which a unit spread `sd` shows a `loss` at one-sided
    `alpha` with `power` (the same approximation as detectable_percent)."""
    target = math.log1p(loss)
    for n in range(2, cap + 1):
        if (t_ppf(1 - alpha, n - 1) + t_ppf(power, n - 1)) * sd / math.sqrt(n) <= target:
            return n
    return cap


def rejectable(p: float, m: int, alpha: float = ALPHA) -> bool:
    """Whether a hypothesis with this p-value could still be rejected by Holm in a family of m
    (the most lenient threshold is alpha itself, the last step)."""
    return p <= alpha


# --- after-landing timing ----------------------------------------------------------------------

LANDING_SCREEN = 0.10
CLEARANCE_PERCENT = 3.0
ROUND_POWER = 0.90
# Positive nodes and paired weights of the eight-point Gauss–Legendre rule.
GAUSS_LEGENDRE_8 = ((0.1834346424956498, 0.3626837833783620), (0.5255324099163290, 0.3137066458778873),
                    (0.7966664774136267, 0.2223810344533745), (0.9602898564975363, 0.1012285362903763))


def landing_words(family: list[str], first: dict[str, float], second: dict[str, float] | None = None) -> dict:
    """Screen the frozen family, then apply Holm to the first two rounds only."""
    cutoff = LANDING_SCREEN / len(family) if family else 0
    screened = [h for h in family if first.get(h, 1.0) <= cutoff]
    # Nothing screened says nothing of a loss's size: each dimension's own line bounds it (landing_lines).
    result = {"word": "undecided: nothing passed the screen", "screened": screened, "confirmed": []}
    if not screened:
        return result
    if second is None:
        return {**result, "word": "needs a second round"}
    eligible = set(screened)
    adjusted = {h: combine_rounds([first.get(h, 1.0), second.get(h, 1.0) if h in eligible else 1.0])
                for h in family}
    rejected = holm(adjusted)
    if rejected:
        result.update(word="confirmed loss", confirmed=[h for h in screened if h in rejected])
    return result


@lru_cache(maxsize=256)
def _sensitivity_shift(n: int, m: int, relative_floor: float, step_in_mean_se: float) -> float:
    """Find the shift reaching 90 % power by integrating over the sample sd."""
    df = n - 1
    critical = t_ppf(1 - ALPHA * PAIR_WEIGHTS[0] / m, df)
    root_df, mode = math.sqrt(df), math.sqrt(df - 1)
    # sqrt(df) * sample_sd / true_sd follows chi(df) and is independent of the mean.
    # Integrate in x = chi - mode. The chi log-density has curvature at most -1,
    # so its mass beyond 12 from the mode is below floating-point precision.
    low, high = max(-mode, -12.0), 12.0
    # Clearing the step and the clamped t cutoff requires exceeding their maximum.
    min_sd = max(relative_floor, step_in_mean_se / critical)
    clamp = min(high, max(low, root_df * min_sd - mode))
    # Split at the clamp's kink. Limit each interval's change in the normal CDF
    # argument to two, even for a large family or few units.
    width = min(1.0, 2 * root_df / critical)
    terms = []
    for a, b in ((low, clamp), (clamp, high)):
        count = math.ceil((b - a) / width)
        if not count:
            continue
        half = (b - a) / (2 * count)
        for i in range(count):
            centre = a + (2 * i + 1) * half
            for node, weight in GAUSS_LEGENDRE_8:
                for x in (centre - half * node, centre + half * node):
                    log_density = (df - 1) * math.log1p(x / mode) - mode * x - x * x / 2
                    sd = (mode + x) / root_df
                    terms.append((critical * max(sd, min_sd), half * weight * math.exp(log_density)))
    # The chi density's normalization cancels. Conditional rejection probability
    # is half erfc((threshold - shift) / sqrt(2)).
    target = 2 * ROUND_POWER * math.fsum(w for _, w in terms)
    lo, hi = 0.0, max(t for t, _ in terms) + 2.0
    inv_sqrt_two = math.sqrt(0.5)
    for _ in range(40):
        mid = (lo + hi) / 2
        mass = math.fsum(w * math.erfc((t - mid) * inv_sqrt_two) for t, w in terms)
        if mass >= target:
            hi = mid
        else:
            lo = mid
    return hi


def landing_lines(reading: dict | None, m: int, p: float | None, *, below_step: bool = False) -> dict:
    """The screen's p-value, clearance and sensitivity for one planned dimension."""
    out = {"p": 1.0, "clearance": "not resolved: not measured", "sensitivity": None}
    if reading is None or reading["units"] < 2:
        return out
    n = reading["units"]
    floor = reading.get("floor", 0.0)  # loss_test has already scaled it to the units.
    sd = max(reading["sample_sd"], floor)
    discrete = reading["distinct_units"] < 4
    below_step = below_step or reading.get("below_resolution", False)
    if below_step:
        out["clearance"] = "not resolved to 3 % (below the counter's step)"
    elif sd == 0:
        out["clearance"] = "not resolved: no spread"
    elif discrete:
        out["clearance"] = "not resolved to 3 % (discrete counter)"
    else:
        upper = upper_percent(reading, steps=False)
        out["clearance"] = (f"not resolved to 3 % ({upper:.2f} %)" if upper > CLEARANCE_PERCENT
                            else f"no loss above {upper:.2f} % shown")
    if p is not None and sd > 0 and not discrete and not below_step:
        # Use the effective spread as the true sd estimate, with the same floor in the test.
        mean_se = sd / math.sqrt(n)
        log_step = _log_counter_step(reading.get("step") or 0.0, reading.get("base") or 0.0)
        shift = _sensitivity_shift(n, m, floor / sd, log_step / mean_se) * mean_se
        percent = _ceil_percent(shift)
        two_round_power = 2 * ROUND_POWER - 1
        out.update(p=p, sensitivity=f"{percent:.2f} % loss at two-round power ≥ {two_round_power * 100:.0f} %")
    return out


def _ceil_percent(log_ratio: float) -> float:
    """Display at one basis point, rounding toward the more conservative loss."""
    return math.ceil(10_000 * math.expm1(log_ratio)) / 100


# --- power -------------------------------------------------------------------------------------

def power_at(n: int, sigma: float, m: int, loss: float = 0.02, alpha: float = ALPHA) -> float:
    """One round's power against a `loss` with n units of log-contrast sd `sigma`, one-sided at
    alpha / m (Holm's first threshold: the conservative end), by the noncentral t (SciPy)."""
    from scipy import stats
    if n < 2:
        return 0.0
    if sigma <= 0:
        return 1.0
    return float(stats.nct.sf(stats.t.ppf(1 - alpha / m, n - 1), n - 1, math.log1p(loss) * math.sqrt(n) / sigma))


def blocks_needed(sigma: float, m: int, loss: float = 0.02, power: float = 0.90 ** 0.5, alpha: float = ALPHA,
                  limit: int = 1000) -> int | None:
    """Blocks (independent units) a round needs for `power` against a `loss` at a log-contrast
    sd `sigma`, one-sided at alpha / m (Holm's first threshold), by the noncentral t (SciPy)."""
    from scipy import stats
    delta = math.log1p(loss)
    a = alpha / m
    for n in range(2, limit + 1):
        if stats.nct.sf(stats.t.ppf(1 - a, n - 1), n - 1, delta * math.sqrt(n) / sigma) >= power:
            return n
    return None
