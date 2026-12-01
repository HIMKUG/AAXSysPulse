"""用合成负载比较悬浮窗的采样策略。只依赖 Python 标准库。

50 ms 时间格用于生成负载和推进仿真。调度成本只计实际发生的采样、
结果通知、读数过期和时钟边界，不把仿真循环当作生产轮询。
计数器源按两次实际抓取之间的平均值报告，参考值统一为过去一秒的
平均值。内存按瞬时值比较。百分比、速率和功耗都归一化到各自的
0–100 尺度，误差是该尺度的点数。

成本单位为假设值，包含原生读取、调度唤醒、上屏和变化行的工作量。
时钟按模拟墙钟重对齐，可校时跳变。每帧统一假设经过一格才完成
上屏，独立统计时钟的提交延迟。Windows 实际延迟需要实测。
--sweep 扫描数据年龄预算，并用独立种子复核预先选出的方案。
"""

from __future__ import annotations

import argparse
import math
import random
from dataclasses import dataclass, field


TICKS_PER_SECOND = 20
DEFAULT_AGE_SECONDS = 5.0
SWEEP_AGES = (2, 3, 4, 5, 6, 8)
PRESENT_MARGIN = 1
WAKE_COST = 35
FRAME_COST = 135
ROW_COST = 16
ERROR_PRICE = 12
SQUARED_ERROR_PRICE = 0.20
PEAK_LEVEL = 60
WORKLOADS = ("idle", "mixed", "bursts", "fault-resume", "random-bursts", "drift")
POLICIES = (
    "periodic-1s", "deadline", "coalesced", "coalesced-batch", "adaptive",
    "recovery-slot", "harmonic", "uncertainty",
)


@dataclass(frozen=True)
class Source:
    name: str
    min_period: int
    latency_budget: int
    read_cost: int
    average: bool = True

    def max_period(self, age_limit: int) -> int:
        # Latest safe launch keeps time for the next result and presentation.
        # A source whose native minimum exceeds this budget is evaluated at
        # that minimum. Expiration/recovery counters expose infeasibility.
        return max(self.min_period, age_limit - self.latency_budget - PRESENT_MARGIN)


SOURCES = (
    Source("cpu", 10, 2, 40),
    Source("memory", 10, 2, 18, average=False),
    Source("gpu", 40, 9, 190),
    Source("network", 20, 3, 55),
    Source("disk", 20, 4, 80),
    Source("power", 20, 28, 360),
)


@dataclass
class Signal:
    values: list[float]
    prefix: list[float]
    reference: list[float]
    latency: list[int]
    healthy: list[bool]

    def read(self, tick: int, previous_tick: int | None, average: bool) -> float:
        if not average:
            return self.values[tick]
        assert previous_tick is not None and previous_tick < tick
        return (self.prefix[tick + 1] - self.prefix[previous_tick + 1]) / (tick - previous_tick)


@dataclass
class Trace:
    signals: list[Signal]
    wall_ticks: list[int]
    visible: list[bool]


def workload_values(workload: str, seconds: float) -> tuple[float, ...]:
    idle = (8, 38 + 2 * math.sin(seconds / 40), 5, 2, 3, 16)
    if workload == "idle":
        return idle
    if workload == "drift":
        return (
            43 + 32 * math.sin(seconds / 9), 45 + 10 * math.sin(seconds / 30),
            41 + 27 * math.sin(seconds / 12), 38 + 31 * math.sin(seconds / 5),
            37 + 28 * math.sin(seconds / 8), 47 + 16 * math.sin(seconds / 10),
        )
    if workload == "bursts":
        cpu = 86 if seconds % 11 < 1.3 else 11
        gpu = 91 if (seconds + 2) % 19 < 2.4 else 7
        net = 90 if (seconds + 5) % 13 < 1.0 else 3
        disk = 83 if seconds % 17 < 1.6 else 5
        return (cpu, idle[1], gpu, net, disk, 14 + cpu * 0.47 + gpu * 0.22)
    phase = seconds % 54
    if phase < 13:
        return idle
    if phase < 25:
        return (70, 57, 76, 13, 18, 73)
    if phase < 36:
        return (31, 59, 18, 88, 62, 43)
    return (22, 53, 12, 5, 11 + 7 * math.sin(seconds), 30)


def make_trace(workload: str, duration: int, seed: int) -> Trace:
    rng = random.Random(seed)
    ticks = duration * TICKS_PER_SECOND
    values = [[] for _ in SOURCES]
    latencies = [[] for _ in SOURCES]
    availability = [[] for _ in SOURCES]
    bursts = [0] * len(SOURCES)
    burst_rng = random.Random(seed ^ 0x892B)
    phase_offset = burst_rng.uniform(0, 10) if workload in {"bursts", "drift"} else 0
    for tick in range(ticks):
        base = workload_values(
            "idle" if workload == "random-bursts" else workload,
            tick / TICKS_PER_SECOND + phase_offset,
        )
        for i, source in enumerate(SOURCES):
            level = base[i]
            if workload == "random-bursts" and source.name != "memory":
                if bursts[i] == 0 and burst_rng.random() < 1 / (12 * TICKS_PER_SECOND):
                    bursts[i] = burst_rng.randint(TICKS_PER_SECOND // 3, 4 * TICKS_PER_SECOND)
                if bursts[i] > 0:
                    level = 87
                    bursts[i] -= 1
            noise = rng.uniform(-1.5, 1.5)
            values[i].append(min(100.0, max(0.0, level + noise)))
            # Keep normal reads within the budget, with uncommon slow completions.
            factor = rng.uniform(0.08, 0.32) if rng.random() > 0.07 else rng.uniform(0.32, 1.0)
            latency = max(1, math.ceil(source.latency_budget * factor))
            fault = (
                workload == "fault-resume"
                and source.name in {"gpu", "power"}
                and ticks * 0.18 <= tick < ticks * 0.31
            )
            # Stop waiting at the deadline. In production the native worker
            # may still be busy; simulate() accounts for the outstanding call.
            latencies[i].append(source.latency_budget * 2 if fault else latency)
            availability[i].append(not fault)

    signals = []
    for source, series, latency, healthy in zip(SOURCES, values, latencies, availability):
        prefix = [0.0]
        reference = []
        for index, value in enumerate(series):
            prefix.append(prefix[-1] + value)
            end = index + 1
            start = max(0, end - TICKS_PER_SECOND)
            average = (prefix[end] - prefix[start]) / (end - start)
            reference.append(average if source.average else value)
        signals.append(Signal(series, prefix, reference, latency, healthy))

    visible = [True] * ticks
    wall_ticks = list(range(ticks))
    if workload == "fault-resume":
        hide_start, hide_end = int(ticks * 0.42), int(ticks * 0.55)
        visible[hide_start:hide_end] = [False] * (hide_end - hide_start)
        # Correct the wall clock twice, including a backwards correction while visible.
        wall_ticks = [
            t + (137 if t >= hide_end else 0) - (73 if t >= ticks * 0.75 else 0)
            for t in range(ticks)
        ]
    return Trace(signals, wall_ticks, visible)


@dataclass
class SensorState:
    next_due: int = 0
    start: int | None = None
    completion: int | None = None
    worker_busy_until: int = 0
    baseline_tick: int | None = None
    last_read: int | None = None
    value: float | None = None
    velocity: float = 0.0
    diffusion: float = 0.0
    failures: int = 0
    healthy_since: int | None = None


@dataclass
class Result:
    visible: int = 0
    reads: int = 0
    read_work: int = 0
    wakes: int = 0
    frames: int = 0
    changed_rows: int = 0
    clock_updates: int = 0
    missed_clock: int = 0
    max_clock_lag: int = 0
    healthy_ticks: int = 0
    covered_ticks: int = 0
    late_ticks: int = 0
    over_age_ticks: int = 0
    max_age: int = 0
    abs_error: float = 0.0
    peak_ticks: int = 0
    missed_peak_ticks: int = 0
    source_reads: list[int] = field(default_factory=lambda: [0] * len(SOURCES))


def period_for(policy: str, source: Source, state: SensorState, age_limit: int) -> int:
    maximum = source.max_period(age_limit)
    if policy == "periodic-1s":
        return min(maximum, max(source.min_period, TICKS_PER_SECOND))
    if policy == "adaptive" and state.velocity > 0:
        # Compare linear slopes against the one-second reference. A held
        # interval average has an additional half-period of filter lag.
        error_slope = state.velocity if source.average else state.velocity / 2
        optimum = math.sqrt(source.read_cost / (ERROR_PRICE * error_slope))
        return min(maximum, max(source.min_period, math.floor(optimum * TICKS_PER_SECOND)))
    if policy == "uncertainty":
        # Cost per second for drift + diffusion under a held sample:
        # C/T + lambda * (q*T/2 + v^2*T^2/3).
        # The derivative is monotone, so find the integer optimum by bisection.
        lo, hi = source.min_period, maximum
        drift = state.velocity**2 * (2 if source.average else 2 / 3)
        while lo < hi:
            mid = (lo + hi) // 2
            seconds = mid / TICKS_PER_SECOND
            marginal_error = SQUARED_ERROR_PRICE * (state.diffusion / 2 + drift * seconds)
            if seconds**2 * marginal_error >= source.read_cost:
                hi = mid
            else:
                lo = mid + 1
        def work(ticks: int) -> float:
            seconds = ticks / TICKS_PER_SECOND
            return source.read_cost / seconds + SQUARED_ERROR_PRICE * (
                state.diffusion * seconds / 2 + drift * seconds**2 / 2
            )
        previous = max(source.min_period, lo - 1)
        return min((previous, lo), key=work)
    if policy == "harmonic":
        unit = TICKS_PER_SECOND // 2
        # Integer powers of two share tick phases and bound the wake rate.
        period = unit * (1 << max(0, (maximum // unit).bit_length() - 1))
        return max(source.min_period, period)
    if policy == "recovery-slot":
        # GPU and power have the longest completion budgets in this model.
        # Keep enough time for one retry and a fresh counter baseline.
        if source.name in {"gpu", "power"}:
            return max(source.min_period, maximum - source.min_period - source.latency_budget)
    return maximum


def finish_read(
    tick: int, state: SensorState, source: Source, signal: Signal, policy: str, age_limit: int,
) -> None:
    sampled_at = state.start
    if sampled_at is None:
        raise AssertionError("completion without an outstanding read")
    state.completion = None
    if not signal.healthy[sampled_at]:
        state.failures += 1
        state.baseline_tick = None
        state.last_read = None
        state.value = None
        state.velocity = 0.0
        state.diffusion = 0.0
        maximum = source.max_period(age_limit)
        retry = min(2 ** min(state.failures - 1, 2) * TICKS_PER_SECOND, maximum)
        # Recovery could have happened just after this failed capture. Include
        # time already spent in the read and time needed by the next one.
        latest_retry = sampled_at + maximum
        state.next_due = max(tick, sampled_at + source.min_period, min(tick + retry, latest_retry))
        return
    if source.average and state.baseline_tick is None:
        state.baseline_tick = sampled_at
        state.failures = 0
        state.next_due = sampled_at + source.min_period
        return
    value = signal.read(sampled_at, state.baseline_tick, source.average)
    state.baseline_tick = sampled_at
    if state.last_read is not None and state.value is not None:
        elapsed = (sampled_at - state.last_read) / TICKS_PER_SECOND
        slope = abs(value - state.value) / elapsed
        weight = -math.expm1(-elapsed / 3)
        if policy == "uncertainty":
            innovation = max(0.0, abs(value - state.value) - state.velocity * elapsed)
            state.diffusion += weight * (innovation**2 / elapsed - state.diffusion)
        state.velocity += weight * (slope - state.velocity)
    state.value = value
    state.last_read = sampled_at
    state.failures = 0
    period = period_for(policy, source, state, age_limit)
    state.next_due = sampled_at + period
    if policy == "harmonic":
        aligned = state.next_due - state.next_due % period
        state.next_due = max(sampled_at + source.min_period, aligned)


def can_coalesce(tick: int, state: SensorState, source: Source) -> bool:
    # Pull an upcoming read forward only if the estimated extra read work
    # (advance / period) * read_cost is smaller than a separate wake.
    if state.start is None or state.failures:
        return False
    period = state.next_due - state.start
    slack = min(TICKS_PER_SECOND - 1, WAKE_COST * period // source.read_cost)
    return tick >= state.start + source.min_period and 0 < state.next_due - tick <= slack


def assess(
    tick: int, state: SensorState, signal: Signal, number: int | None,
    sampled_at: int | None, result: Result, age_limit: int,
) -> None:
    if number is not None:
        assert sampled_at is not None
        age = tick - sampled_at
        result.max_age = max(result.max_age, age)
        result.over_age_ticks += age > age_limit
    if not signal.healthy[tick]:
        state.healthy_since = None
        return
    if state.healthy_since is None:
        state.healthy_since = tick
    result.healthy_ticks += 1
    if number is None:
        if tick - state.healthy_since >= age_limit:
            result.late_ticks += 1
    else:
        result.covered_ticks += 1
        result.abs_error += abs(number - signal.reference[tick])
    if signal.reference[tick] >= PEAK_LEVEL:
        result.peak_ticks += 1
        if number is None or number < PEAK_LEVEL:
            result.missed_peak_ticks += 1


def current_display(state: SensorState, tick: int, age_limit: int) -> tuple[int | None, int | None]:
    if state.value is None or state.last_read is None or tick - state.last_read > age_limit:
        return None, None
    return round(state.value), state.last_read


def simulate(trace: Trace, policy: str, with_clock: bool, age_limit: int) -> Result:
    result = Result()
    states = [SensorState() for _ in SOURCES]
    shown = [(None, None)] * len(SOURCES)
    shown_second = None
    wanted_second = None
    clock_boundary = 0
    clock_pending = False
    presentation = None
    was_visible = False
    for tick, visible in enumerate(trace.visible):
        if not visible:
            # A frame canceled by hiding the overlay had no visible deadline.
            result.clock_updates -= clock_pending
            clock_pending = False
            was_visible = False
            continue
        result.visible += 1
        resumed = not was_visible
        was_visible = True
        if resumed:
            states = [SensorState(next_due=tick) for _ in SOURCES]
            shown = [(None, None)] * len(SOURCES)
            shown_second = None
            wanted_second = None
            clock_pending = False
            presentation = None

        second = trace.wall_ticks[tick] // TICKS_PER_SECOND if with_clock else None
        clock_changed = second != wanted_second
        if clock_changed:
            if clock_pending:
                if tick - clock_boundary <= PRESENT_MARGIN:
                    # A correction may expose a second for less than one frame.
                    result.clock_updates -= 1
                else:
                    result.missed_clock += 1
            result.clock_updates += 1
            wanted_second = second
            clock_boundary = tick
            clock_pending = True
        if presentation is not None:
            shown, shown_second = presentation
            presentation = None
        if clock_pending and shown_second == wanted_second:
            result.max_clock_lag = max(result.max_clock_lag, tick - clock_boundary)
            clock_pending = False
        completions = False
        for state, source, signal in zip(states, SOURCES, trace.signals):
            if state.completion == tick:
                finish_read(tick, state, source, signal, policy, age_limit)
                completions = True
        ready = [
            state.completion is None and state.worker_busy_until <= tick
            for state in states
        ]
        due = [idle and state.next_due <= tick for idle, state in zip(ready, states)]
        awake = resumed or clock_changed or completions or any(due)

        for i, (state, source, signal) in enumerate(zip(states, SOURCES, trace.signals)):
            opportunistic = (
                awake and policy in {"coalesced", "coalesced-batch", "recovery-slot"} and ready[i]
                and can_coalesce(tick, state, source)
            )
            if due[i] or opportunistic:
                state.start = tick
                state.worker_busy_until = tick + signal.latency[tick]
                state.completion = tick + min(signal.latency[tick], source.latency_budget)
                result.reads += 1
                result.source_reads[i] += 1
                result.read_work += source.read_cost

        candidates = [current_display(state, tick + PRESENT_MARGIN, age_limit) for state in states]
        # Equal digits can share the new sample's freshness without drawing.
        for i, new in enumerate(candidates):
            if new[0] == shown[i][0]:
                shown[i] = new
        changed = [
            i for i, (old, new) in enumerate(zip(shown, candidates)) if old[0] != new[0]
        ]
        batch_tick = clock_changed if with_clock else tick % (TICKS_PER_SECOND // 4) == 0
        urgent = any(
            candidates[i][0] is None
            or (shown[i][1] is not None and tick + PRESENT_MARGIN - shown[i][1] > age_limit)
            for i in changed
        )
        draw = resumed or clock_changed or (
            changed and (policy not in {"coalesced-batch", "recovery-slot"} or batch_tick or urgent)
        )
        if draw:
            result.frames += 1
            result.changed_rows += len(changed) + int(clock_changed)
            presentation = (candidates, second)
            awake = True
        for state, signal, (number, sampled_at) in zip(states, trace.signals, shown):
            assess(tick, state, signal, number, sampled_at, result, age_limit)
        result.wakes += awake
    # The run can end before the final frame reaches its display boundary.
    result.clock_updates -= clock_pending
    return result


@dataclass(frozen=True)
class Summary:
    work_per_minute: float
    reads_per_minute: float
    wakes_per_minute: float
    frames_per_minute: float
    mae: float
    coverage: float
    missed_peak: float | None
    late_source_seconds: float
    over_age_ticks: int
    max_age: float
    clock_updates: int
    missed_clock: int
    max_clock_lag_ms: int


def summarize(runs: list[Result], wake_multiplier: float = 1) -> Summary:
    minutes = sum(row.visible for row in runs) / (60 * TICKS_PER_SECOND)
    reads = sum(row.reads for row in runs)
    wakes = sum(row.wakes for row in runs)
    frames = sum(row.frames for row in runs)
    work = sum(row.read_work + ROW_COST * row.changed_rows for row in runs)
    work += WAKE_COST * wake_multiplier * wakes + FRAME_COST * frames
    covered = sum(row.covered_ticks for row in runs)
    healthy = sum(row.healthy_ticks for row in runs)
    peaks = sum(row.peak_ticks for row in runs)
    return Summary(
        work / minutes, reads / minutes, wakes / minutes, frames / minutes,
        sum(row.abs_error for row in runs) / max(1, covered),
        100 * covered / healthy,
        100 * sum(row.missed_peak_ticks for row in runs) / peaks if peaks else None,
        sum(row.late_ticks for row in runs) / TICKS_PER_SECOND,
        sum(row.over_age_ticks for row in runs),
        max(row.max_age for row in runs) / TICKS_PER_SECOND,
        sum(row.clock_updates for row in runs),
        sum(row.missed_clock for row in runs),
        max(row.max_clock_lag for row in runs) * (1_000 // TICKS_PER_SECOND),
    )


def print_summary(name: str, value: Summary) -> None:
    peak = f"{value.missed_peak:6.1f}" if value.missed_peak is not None else "     -"
    print(
        f"{name:22} {value.work_per_minute / 1_000:8.2f} {value.reads_per_minute:7.1f}"
        f" {value.wakes_per_minute:7.1f} {value.frames_per_minute:7.1f}"
        f" {value.mae:6.2f} {value.coverage:7.2f} {peak}"
        f" {value.late_source_seconds:7.2f} {value.max_age:7.2f} {value.over_age_ticks:5}"
        f" {value.missed_clock:5}/{value.clock_updates:<5} {value.max_clock_lag_ms:6}"
    )


def experiment(
    duration: int, seed: int, repeats: int, with_clock: bool,
    mae_limit: float | None, age_limit: int,
) -> None:
    all_runs: dict[str, list[Result]] = {policy: [] for policy in POLICIES}
    print(
        f"{repeats} seeds x {duration}s per workload, age budget={age_limit / TICKS_PER_SECOND:g}s, "
        f"seconds display={'on' if with_clock else 'off'}"
    )
    print("policy                   kWU/min  rd/min  wk/min frm/min    MAE  cov(%) missPk   lateS  ageMax oldN clockMiss  lagMs")
    for scenario in WORKLOADS:
        runs: dict[str, list[Result]] = {policy: [] for policy in POLICIES}
        for offset in range(repeats):
            trace = make_trace(scenario, duration, seed + offset)
            for policy in POLICIES:
                runs[policy].append(simulate(trace, policy, with_clock, age_limit))
        print(f"[{scenario}]")
        for policy, rows in runs.items():
            print_summary(policy, summarize(rows))
            all_runs[policy].extend(rows)

    print("[all workloads]")
    summaries = {policy: summarize(rows) for policy, rows in all_runs.items()}
    for policy, summary in summaries.items():
        print_summary(policy, summary)
    eligible = {
        p for p, s in summaries.items()
        if qualifies(s, mae_limit, None)
    }
    for multiplier in (0.25, 1.0, 4.0):
        if not eligible:
            break
        winner = min(eligible, key=lambda p: (summarize(all_runs[p], multiplier).work_per_minute, p))
        cost = summarize(all_runs[winner], multiplier).work_per_minute / 1_000
        print(f"Lowest work at wake price x{multiplier:g}: {winner} ({cost:.2f} kWU/min)")
        if multiplier == 1:
            winner_runs = all_runs[winner]
            minutes = sum(run.visible for run in winner_runs) / (60 * TICKS_PER_SECOND)
            per_source = " ".join(
                f"{source.name}={sum(run.source_reads[i] for run in winner_runs) / minutes:.1f}"
                for i, source in enumerate(SOURCES)
            )
            print(f"  Reads/min by source: {per_source}")
    if not eligible:
        print("No policy satisfies the deadline and selected MAE limit.")
    print("WU = synthetic work units. MAE is conditional on valid readings.")
    print("missPk = percent of reference >= 60 with displayed value below 60 or absent.")
    print("lateS = healthy metric-seconds past the chosen deadline without a display value.")
    print("oldN = displayed stale metric-ticks; lagMs = maximum simulated clock delay.")
    print("Clock coverage excludes seconds cut short by a correction, hide, or run end.")
    print("The recovery deadline starts when the simulated source becomes healthy again.")
    print("Wake-price sensitivity reprices the same event traces; it does not retune the policies.")


def qualifies(summary: Summary, mae_limit: float | None, peak_limit: float | None) -> bool:
    return (
        summary.late_source_seconds == 0 and summary.over_age_ticks == 0
        and summary.missed_clock == 0
        and (mae_limit is None or summary.mae <= mae_limit)
        and (peak_limit is None or summary.missed_peak is None or summary.missed_peak <= peak_limit)
    )


def objectives(summary: Summary) -> tuple[float, ...]:
    return (
        summary.work_per_minute,
        summary.mae,
        summary.missed_peak or 0.0,
        summary.max_age,
        100 - summary.coverage,
    )


def frontier(candidates: dict[tuple[int, str], Summary]) -> list[tuple[int, str]]:
    points = {key: objectives(summary) for key, summary in candidates.items()}
    return [
        key for key, point in points.items()
        if not any(
            other != point and all(a <= b for a, b in zip(other, point))
            for other in points.values()
        )
    ]


def evaluate_grid(
    scenarios: tuple[str, ...], grid: list[tuple[int, str]], duration: int,
    seed: int, repeats: int, with_clock: bool,
) -> dict[tuple[int, str], Summary]:
    runs: dict[tuple[int, str], list[Result]] = {key: [] for key in grid}
    for scenario in scenarios:
        for offset in range(repeats):
            trace = make_trace(scenario, duration, seed + offset)
            for (age, policy), rows in runs.items():
                rows.append(simulate(trace, policy, with_clock, age))
    return {key: summarize(rows) for key, rows in runs.items()}


def sweep(
    duration: int, seed: int, repeats: int, with_clock: bool,
    mae_limit: float | None, peak_limit: float | None,
) -> None:
    ages = [seconds * TICKS_PER_SECOND for seconds in SWEEP_AGES]
    grid = [(age, policy) for age in ages for policy in POLICIES]
    grid_results = evaluate_grid(WORKLOADS, grid, duration, seed, repeats, with_clock)
    valid = {key: row for key, row in grid_results.items() if qualifies(row, mae_limit, peak_limit)}
    print(f"{len(grid)} combinations across {len(WORKLOADS)} workloads x {repeats} seeds x {duration}s")
    print("name (age budget)       kWU/min  rd/min  wk/min frm/min    MAE  cov(%) missPk   lateS  ageMax oldN clockMiss  lagMs")
    print("[cheapest feasible per age budget, search seeds]")
    shortlisted = set()
    for age in ages:
        candidates = [key for key in valid if key[0] == age]
        if candidates:
            key = min(candidates, key=lambda k: (valid[k].work_per_minute, k))
            print_summary(f"{key[1]}@{age / TICKS_PER_SECOND:g}s", valid[key])
            shortlisted.add(key)
        else:
            print(f"{age / TICKS_PER_SECOND:g}s: no feasible strategy")

    front = frontier(valid)
    print(f"[Pareto frontier: {len(front)} nondominated points]")
    for key in sorted(front, key=lambda k: (valid[k].work_per_minute, k)):
        print_summary(f"{key[1]}@{key[0] / TICKS_PER_SECOND:g}s", valid[key])
    if not front:
        return

    # Compare the frontier and per-budget winners on different random draws.
    holdout = evaluate_grid(
        WORKLOADS, sorted(set(front) | shortlisted), duration + 17,
        seed + repeats + 4_096, repeats, with_clock,
    )
    print("[locked search winners, held-out seeds]")
    for key in sorted(shortlisted):
        age, policy = key
        row = holdout[key]
        status = "PASS" if qualifies(row, mae_limit, peak_limit) else "FAIL"
        print_summary(f"{policy}@{age / TICKS_PER_SECOND:g}s {status}", row)
    print("[other search-frontier points, held-out seeds]")
    for key in sorted(set(front) - shortlisted, key=lambda k: (valid[k].work_per_minute, k)):
        age, policy = key
        row = holdout[key]
        status = "PASS" if qualifies(row, mae_limit, peak_limit) else "FAIL"
        print_summary(f"{policy}@{age / TICKS_PER_SECOND:g}s {status}", row)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=180)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--no-clock", action="store_true")
    parser.add_argument("--freshness", type=float, default=DEFAULT_AGE_SECONDS, help="Sample age budget in seconds")
    parser.add_argument("--sweep", action="store_true", help="Sweep age budgets and validate the shortlist on held-out seeds")
    parser.add_argument("--mae-limit", type=float, help="Optional maximum aggregate MAE in normalized points")
    parser.add_argument("--peak-limit", type=float, help="Optional maximum peak miss percentage for --sweep")
    args = parser.parse_args()
    if args.seconds < 60 or args.repeats < 1 or (
        args.mae_limit is not None and (not math.isfinite(args.mae_limit) or args.mae_limit < 0)
    ):
        parser.error("use at least 60 seconds, at least one repeat, and a nonnegative MAE limit")
    if not 0.5 <= args.freshness <= 60:
        parser.error("--freshness must be between 0.5 and 60 seconds")
    if args.peak_limit is not None and (not args.sweep or not 0 <= args.peak_limit <= 100):
        parser.error("--peak-limit requires --sweep and a percentage from 0 to 100")
    if args.sweep:
        sweep(args.seconds, args.seed, args.repeats, not args.no_clock, args.mae_limit, args.peak_limit)
    else:
        age_limit = round(args.freshness * TICKS_PER_SECOND)
        experiment(args.seconds, args.seed, args.repeats, not args.no_clock, args.mae_limit, age_limit)


if __name__ == "__main__":
    main()
