#!/usr/bin/env python3
"""Summarize one Real run directory; optionally pack the result bundle.

usage: mm-report.py RUN_DIR [--out DIR] [--pack]

Reads (never writes) RUN_DIR: config.json, runlog/, report.json,
the WAL files' sizes, and the in-process learning status files of the run directory.
Writes DIR/summary.md and DIR/summary.json
(DIR defaults to ./mm-report-<run>-<UTC time>).
Connection, book and latency diagnostics are drawn from the retained runlog.
With --pack it writes DIR.tar.gz holding
only the two summaries and the runlog files: no WAL bytes.

Standard library only.
"""
import argparse
import collections
import glob
import json
import os
import re
import statistics
import sys
import tarfile
import time

EXPECTED_HALTS = {"shutdown_requested"}
OVERLOADS = {"reconnect_ingress_overload", "private_ingress_overload", "halt_public_ingress_overload"}


def read_json(path, default=None):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return default


def read_lines(path):
    """JSON lines; an incomplete or broken line is counted, not fatal."""
    good, bad = [], 0
    try:
        with open(path, errors="replace") as f:
            for raw in f:
                raw = raw.strip()
                if not raw:
                    continue
                try:
                    good.append(json.loads(raw))
                except ValueError:
                    bad += 1
    except OSError:
        pass
    return good, bad


def size(paths):
    total = 0
    for path in paths:
        try:
            if os.path.isfile(path):
                total += os.path.getsize(path)
        except FileNotFoundError:
            continue
    return total


def _millis(values, key):
    value = values.get(key)
    return round(value / 1e6, 3) if isinstance(value, (int, float)) else None


def latency_summary(events):
    """Summarize every latency histogram without presenting sparse data as a pass."""
    out = {}
    for event in events:
        reason = event.get("reason")
        values = event.get("values")
        if not isinstance(reason, str) or not reason.startswith("latency_") or not isinstance(values, dict):
            continue
        item = out.setdefault(reason, {"windows": 0, "records": 0})
        item["windows"] += 1
        item["records"] += int(values.get("count", 0) or 0)
        for source, target in (("p50_ns", "p50_ms"), ("p95_ns", "p95_ms"),
                               ("p99_ns", "p99_ms"), ("p999_ns", "p999_ms"),
                               ("max_ns", "max_ms")):
            converted = _millis(values, source)
            if converted is not None:
                item[target] = max(item.get(target, 0), converted)
        if values.get("quantiles_are_bucket_upper_bounds"):
            item["quantiles_are_bucket_upper_bounds"] = True
    return out


def operational_summary(events):
    """Aggregate the separated event, decision, chosen, unknown, refusal, send and fill counters."""
    fields = ("events", "decisions", "chosen", "unknown", "refusals", "sends", "fills")
    totals = dict.fromkeys(fields, 0)
    windows = 0
    for event in events:
        if event.get("reason") != "operational_rates" or not isinstance(event.get("values"), dict):
            continue
        windows += 1
        for field in fields:
            totals[field] += int(event["values"].get(field, 0) or 0)
    totals["windows"] = windows
    return totals


R4_CLASSES = ("no_positive_b", "illegal", "condition_missing", "value_not_applicable",
              "numerically_unresolved", "compute_budget", "pending_obligation", "protection",
              "unattributed")
LIVE_STATUS = ("decisions", "decisions_positive_b", "decisions_positive_b_proven",
               "decisions_ranking_unproven", "decisions_search_incomplete",
               "decisions_model_unidentified", "decisions_numerically_unresolved",
               "decisions_no_positive_edge", "decisions_without_live_status")


def operating_quote_summary(events):
    """Sum the closed operating windows (the open one is not in the run log yet):
    authorized and observable time, the time a positive B decision was in force,
    per-side resting and empty time, the empty time by final-design 6.3 class
    with a structured cause, and the decisions' live status. Records only; a
    share with a zero denominator is None, not a pass."""
    totals = {"windows": 0, "authorized_ns": 0, "observable_authorized_ns": 0,
              "positive_b_ns": 0, "positive_b_observable_ns": 0,
              "valued_quote_ns": 0, "valued_quote_observable_ns": 0,
              "effects_proven": 0, "effects_unproven": 0}
    sides = {side: dict.fromkeys(("resting_ns", "empty_ns") + R4_CLASSES, 0) for side in ("ask", "bid")}
    status = dict.fromkeys(LIVE_STATUS, 0)
    for event in events:
        values = event.get("values")
        if event.get("reason") != "operating_window" or not isinstance(values, dict):
            continue
        totals["windows"] += 1
        for name in ("authorized_ns", "observable_authorized_ns", "positive_b_ns", "positive_b_observable_ns",
                     "valued_quote_ns", "valued_quote_observable_ns", "effects_proven", "effects_unproven"):
            totals[name] += int(values.get(name, 0) or 0)
        for side, fields in sides.items():
            fields["resting_ns"] += int(values.get(side + "_resting_ns", 0) or 0)
            fields["empty_ns"] += int(values.get(side + "_empty_ns", 0) or 0)
            for name in R4_CLASSES:
                fields[name] += int(values.get("%s_r4_%s_ns" % (side, name), 0) or 0)
        for name in LIVE_STATUS:
            status[name] += int(values.get(name, 0) or 0)
    authorized = totals["authorized_ns"]
    for fields in sides.values():
        fields["resting_share_of_authorized"] = fields["resting_ns"] / authorized if authorized > 0 else None
        fields["classes_sum_to_empty"] = sum(fields[name] for name in R4_CLASSES) == fields["empty_ns"]
    # 6.3 coverage is time-weighted; the decision count follows market activity.
    totals["positive_b_share_of_authorized"] = (totals["positive_b_ns"] / authorized
                                                if authorized > 0 else None)
    totals["valued_quote_share_of_authorized"] = (totals["valued_quote_ns"] / authorized
                                                  if authorized > 0 else None)
    observable = totals["observable_authorized_ns"]
    totals["positive_b_share_of_observable"] = (totals["positive_b_observable_ns"] / observable
                                                if observable > 0 else None)
    totals["valued_quote_share_of_observable"] = (totals["valued_quote_observable_ns"] / observable
                                                  if observable > 0 else None)
    return {**totals, "sides": sides, "live_status": status}


def release_reduction_summary(events):
    """The reduction readings (final design 5.0) and reference proposal
    weights (#752) of each distinct installed value release, in the order the
    operating windows first carried it, with the work the verified reductions
    saved and the share of bands that fell back. Records only, not a pass."""
    seen, releases = set(), []
    for event in events:
        diagnostic = event.get("diagnostic")
        if event.get("reason") != "operating_window" or not isinstance(diagnostic, dict):
            continue
        reduction = diagnostic.get("release_reduction")
        if not isinstance(reduction, dict):
            continue
        weights = diagnostic.get("release_proposal_weights")
        key = json.dumps([reduction, weights, diagnostic.get("release_enclosure")], sort_keys=True)
        if key in seen:
            continue
        seen.add(key)
        item = dict(reduction)
        unreduced = item.get("unreduced_work_estimate")
        reduced = item.get("reduced_work_estimate")
        item["reduced_work_share"] = (reduced / unreduced if isinstance(unreduced, (int, float))
                                      and isinstance(reduced, (int, float)) and unreduced > 0 else None)
        # #752: the share of policy bands whose proposals fell back to the
        # conditional point law; None when the weights were not computed.
        item["proposal_weights"] = weights
        # A5: the reward terms behind the enclosure (largest piece, disposal).
        item["enclosure"] = diagnostic.get("release_enclosure")
        bands = weights.get("bands") if isinstance(weights, dict) else None
        item["proposal_fallback_share"] = (weights["fallback_bands"] / bands
                                           if isinstance(bands, int) and bands > 0 else None)
        releases.append(item)
    spans = [item.get("node_span_error_max") for item in releases
             if isinstance(item.get("node_span_error_max"), (int, float))]
    interpolation = [item.get("interpolation_error_max") for item in releases
                     if isinstance(item.get("interpolation_error_max"), (int, float))]
    return {"releases": len(releases), "readings": releases,
            "node_span_error_max": max(spans) if spans else None,
            "interpolation_error_max": max(interpolation) if interpolation else None}


def release_mixing_summary(events):
    """How the installed value releases' solves mixed (final design 5.1;
    #408 slow mixing), from the reduction readings the operating windows
    carry: per distinct release, the most steps m of one piece, the largest
    m / m0 of a piece (m0: the steps the solve would need without stopping
    early, the Poisson(Lambda s) drop tail with the first increment's span
    meeting the budget; one: no early stop at all, slow mixing or a periodic
    kernel; independent of Lambda s, so short pieces do not dominate it; m
    counts both kernels' steps when they raced), and the pieces that alternated or stagnated, that the lazy
    kernel solved, and that a deadline left partial; with the largest ratio
    and the totals over the releases. Records only."""
    seen, releases = set(), []
    fields = ("mixing_steps_max", "mixing_ratio_max", "alternating_pieces", "lazy_pieces",
              "incomplete_pieces", "pieces")
    for event in events:
        diagnostic = event.get("diagnostic")
        if event.get("reason") != "operating_window" or not isinstance(diagnostic, dict):
            continue
        reduction = diagnostic.get("release_reduction")
        if not isinstance(reduction, dict) or "mixing_ratio_max" not in reduction:
            continue
        key = json.dumps(reduction, sort_keys=True)
        if key in seen:
            continue
        seen.add(key)
        releases.append({name: reduction.get(name) for name in fields})
    ratios = [item["mixing_ratio_max"] for item in releases if isinstance(item["mixing_ratio_max"], (int, float))]
    total = lambda name: sum(item[name] for item in releases if isinstance(item[name], int))
    return {"releases": releases, "mixing_ratio_max": max(ratios) if ratios else None,
            "pieces": total("pieces"), "alternating_pieces": total("alternating_pieces"),
            "lazy_pieces": total("lazy_pieces"), "incomplete_pieces": total("incomplete_pieces")}


def control_renewal_summary(events):
    """Each control installation and each background control solve the run
    log recorded (model_lifecycle records with values): the installations in
    order with their event-thread time, WAL record bytes, journal size, cut
    age and cover left, and the solves' wall and CPU time. Records only."""
    refreshes = {}
    installs, solves = [], {"records": 0, "completed": 0, "stopped": 0,
                            "wall_ns_total": 0, "cpu_ns_total": 0,
                            "wall_ns_max": 0, "cpu_ns_max": 0}
    for event in events:
        values = event.get("values")
        if event.get("reason") != "model_lifecycle" or not isinstance(values, dict):
            continue
        if "wal_bytes" in values:
            installs.append({name: values.get(name) for name in (
                "install_ns", "wal_sequence", "wal_bytes", "control_encoded_bytes",
                "control_cut_age_ns", "control_cover_left_ns")})
        elif "release_refresh_passes" in values:
            # "release refresh <RefreshOutcome>" (final design 6.2).
            outcome = str(event.get("detail") or "").rsplit(" ", 1)[-1]
            refreshes[outcome] = refreshes.get(outcome, 0) + int(values.get("release_refresh_passes", 0) or 0)
        elif "solve_wall_ns" in values:
            wall, cpu = int(values.get("solve_wall_ns", 0) or 0), int(values.get("solve_cpu_ns", 0) or 0)
            solves["records"] += 1
            solves["completed"] += int(values.get("solves_completed", 0) or 0)
            solves["stopped"] += int(values.get("solves_stopped", 0) or 0)
            solves["wall_ns_total"] += wall
            solves["cpu_ns_total"] += cpu
            solves["wall_ns_max"] = max(solves["wall_ns_max"], wall)
            solves["cpu_ns_max"] = max(solves["cpu_ns_max"], cpu)
    wal = [item["wal_bytes"] for item in installs if isinstance(item.get("wal_bytes"), int)]
    # 求解未完成率: background control solves stopped before completing.
    ended = solves["completed"] + solves["stopped"]
    solves["stopped_share"] = solves["stopped"] / ended if ended else None
    return {"installs": installs, "install_count": len(installs),
            "wal_bytes_total": sum(wal), "wal_bytes_max": max(wal) if wal else None,
            "solves": solves, "release_refreshes": refreshes}


COMMAND_CONNECTION = ("command_connection_ready", "command_connection_ended", "command_auth_revoked",
                      "command_setup_refused", "command_session_answered", "command_connection_unavailable",
                      "command_late_answer", "command_identity_unbooked", "connection_rotated",
                      "server_clock_out_of_bounds", "server_clock_check_failed", "halt_server_clock_offset")


def connection_event_summary(events):
    """The ordinary command connection (ws-fapi) and the streams' rotation and
    authentication events, and the server clock checks, by run log reason,
    with the details of the rarer ones. Records only."""
    counts = collections.Counter()
    details = collections.defaultdict(collections.Counter)
    for event in events:
        reason = event.get("reason")
        if reason in COMMAND_CONNECTION:
            counts[reason] += 1
            if reason not in ("command_session_answered", "command_connection_ready"):
                details[reason][(event.get("detail") or "")[:160]] += 1
    return {"counts": {name: counts[name] for name in COMMAND_CONNECTION},
            "details": {name: dict(found) for name, found in details.items()}}


def retirement_summary(events):
    """Each model epoch retirement and the time to the next Active phase
    (model_lifecycle records: `retired_ns` on the retirement, with its reason
    in the detail; `retirement_recovery_ns` on the next transition to Active).
    A gap in the prints retires the model ("market history resumed after an
    outage") and it learns again. Records only."""
    retirements, open_one = [], None
    for event in events:
        values = event.get("values")
        if event.get("reason") != "model_lifecycle" or not isinstance(values, dict):
            continue
        if "retired_ns" in values:
            open_one = {"reason": event.get("detail"), "retired_ns": values.get("retired_ns"),
                        "wall_ms": event.get("wall_ms"), "recovery_ns": None}
            retirements.append(open_one)
        elif "retirement_recovery_ns" in values and open_one is not None:
            open_one["recovery_ns"] = values.get("retirement_recovery_ns")
            open_one = None
    recovered = [item["recovery_ns"] for item in retirements if isinstance(item["recovery_ns"], int)]
    return {"retirements": retirements, "count": len(retirements),
            "recovered": len(recovered), "recovery_ns_max": max(recovered) if recovered else None}


def request_window_summary(events):
    """Per request dimension, over the operating windows: the capacity, the
    largest use of one window in the budget's own upper bound
    (`peak_window_used`) and the largest count the venue itself reported
    (`peak_window_venue_count`: X-MBX-* headers, ws-fapi rateLimits), with
    the reported peak's share of the capacity. Records only."""
    out = {}
    for event in events:
        diagnostic = event.get("diagnostic")
        if event.get("reason") != "operating_window" or not isinstance(diagnostic, dict):
            continue
        dimensions = (diagnostic.get("requests") or {}).get("dimensions")
        if not isinstance(dimensions, dict):
            continue
        for name, item in dimensions.items():
            if not isinstance(item, dict):
                continue
            row = out.setdefault(name, {"capacity": item.get("capacity"), "window_ms": item.get("window_ms"),
                                        "peak_window_used": 0, "peak_window_venue_count": 0,
                                        "last_window_venue_count": None})
            # The latest window's venue count at the last operating window.
            if isinstance(item.get("last_window_venue_count"), int):
                row["last_window_venue_count"] = item["last_window_venue_count"]
            for field in ("peak_window_used", "peak_window_venue_count"):
                value = item.get(field)
                if isinstance(value, int):
                    row[field] = max(row[field], value)
    for row in out.values():
        capacity = row.get("capacity")
        row["venue_count_share_of_capacity"] = (row["peak_window_venue_count"] / capacity
                                                if isinstance(capacity, int) and capacity > 0 else None)
    return out


def clock_offset_summary(events):
    """The server - local clock offset interval (ms) of the clock proof in
    force at each operating window's close, kept apart from the delays on
    the local clock: the lowest lower bound and the highest upper bound."""
    lowers, uppers = [], []
    for event in events:
        values = event.get("values")
        if event.get("reason") != "operating_window" or not isinstance(values, dict):
            continue
        if isinstance(values.get("server_clock_offset_lower_ms"), int):
            lowers.append(values["server_clock_offset_lower_ms"])
        if isinstance(values.get("server_clock_offset_upper_ms"), int):
            uppers.append(values["server_clock_offset_upper_ms"])
    return {"windows": len(lowers), "lower_ms_min": min(lowers) if lowers else None,
            "upper_ms_max": max(uppers) if uppers else None}


def ingress_batch_summary(events):
    batches = records = 0
    maximum = 0
    windows = 0
    for event in events:
        if event.get("reason") != "ingress_batch" or not isinstance(event.get("values"), dict):
            continue
        values = event["values"]
        windows += 1
        batches += int(values.get("batches", 0) or 0)
        records += int(values.get("records", 0) or 0)
        maximum = max(maximum, int(values.get("max", 0) or 0))
    return {
        "windows": windows,
        "batches": batches,
        "records": records,
        "max_batch_records_lower_bound": maximum,
    }


def command_dispatch_summary(events):
    dispatches = 0
    started = 0
    acks = 0
    prepared = 0
    withdrawals = collections.Counter()
    revocations = collections.Counter()
    for event in events:
        reason = event.get("reason")
        if reason == "command_dispatch_finished":
            values = event.get("values") or {}
            dispatches += 1
            started += int(values.get("transport_started") == 1)
            acks += int(values.get("exchange_ack") == 1)
        elif reason == "decision_taken":
            prepared += (event.get("diagnostic") or {}).get("prepared_commands", 0)
        elif reason == "command_withdrawn_before_attempt":
            withdrawals[event.get("detail") or "unknown"] += 1
        elif reason == "command_revoked_after_attempt":
            revocations[event.get("detail") or "unknown"] += 1
    return {
        "dispatches_observed": dispatches,
        "prepared_by_decisions": prepared,
        "transport_started": started,
        "exchange_ack": acks,
        "withdrawn_before_attempt_by_reason": dict(withdrawals),
        "revoked_after_attempt_by_reason": dict(revocations),
    }


FORECAST_COUNTS = ("opened", "unknown_decisions", "unsent_decisions", "without_point_forecast",
                   "corrected_forecast_failures", "base_forecast_failures", "forecast_setup_failures",
                   "exposure_setup_failures", "unrealizable_forecasts")


def forecast_summary(control):
    """Fill forecasts that ended Unknown, from the Learner's cumulative label
    counts (control-learner.json decision_labels.counts), since the statistics
    were formed: each failure count and its share of the labels opened, and
    (`forecast`, #810) the orders forecast, their Unknown by cause (work,
    memory, law) and by exact queue leaves (ceil(log2 L) bucket -> orders,
    Unknown, share), and the orders whose corrected forecast stood without
    its tilt response (response_unknown_*, by cause; such a label enters no
    price tilt fit). The per-window split is `forecast_windows`."""
    labels = control.get("decision_labels") if isinstance(control, dict) else None
    counts = labels.get("counts") if isinstance(labels, dict) else None
    if not isinstance(counts, dict):
        return None
    out = {name: counts.get(name) for name in FORECAST_COUNTS}
    opened = out.get("opened")
    for name in ("without_point_forecast", "corrected_forecast_failures", "base_forecast_failures",
                 "forecast_setup_failures"):
        value = out.get(name)
        out[name + "_share_of_opened"] = (value / opened if isinstance(value, int) and isinstance(opened, int)
                                          and opened > 0 else None)
    for name in ("last_corrected_forecast_error", "last_base_forecast_error", "last_forecast_setup_error"):
        out[name] = counts.get(name)
    forecast = counts.get("forecast")
    if isinstance(forecast, dict):
        orders = forecast.get("orders")
        causes = ("unknown_work", "unknown_memory", "unknown_law",
                  "response_unknown_work", "response_unknown_memory", "response_unknown_law")
        block = {name: forecast.get(name) for name in ("orders",) + causes}
        for name in causes:
            value = block.get(name)
            block[name + "_share"] = (value / orders if isinstance(value, int) and isinstance(orders, int)
                                      and orders > 0 else None)
        queue_states = []
        for bucket, pair in sorted((forecast.get("by_queue_states") or {}).items(), key=lambda item: int(item[0])):
            if isinstance(pair, list) and len(pair) == 2 and all(isinstance(v, int) for v in pair):
                queue_states.append({"log2_queue_states": int(bucket), "orders": pair[0], "unknown": pair[1],
                               "unknown_share": pair[1] / pair[0] if pair[0] > 0 else None})
        block["by_queue_states"] = queue_states
        out["forecast"] = block
    return out


def price_tilt_summary(lifecycle, control):
    """The private fill price tilt (final design §3; #409): what the
    installed model's event law applies (model_lifecycle.json
    installed_fill_tilt: tilt per side in 1/(lot*tick), identified, matured
    labels per side), what the Learner's fit would publish next and its
    estimate before shrinkage (learning.price_tilt fitted/raw), and the fit's
    own status (control-learner.json decision_labels.price_tilt: labels,
    effective labels, between variance, squared errors). Identified is
    when the window fit, not the public law, sets the tilt."""
    learning = lifecycle.get("learning") if isinstance(lifecycle, dict) else None
    reading = learning.get("price_tilt") if isinstance(learning, dict) else None
    labels = control.get("decision_labels") if isinstance(control, dict) else None
    status = labels.get("price_tilt") if isinstance(labels, dict) else None
    fit = status.get("fit") if isinstance(status, dict) else None
    summary = None
    if isinstance(status, dict):
        summary = {name: status.get(name) for name in (
            "labels", "labels_per_side", "effective_labels", "response_abs", "squared_error_base",
            "squared_error_corrected", "squared_error_raw", "squared_error_published")}
        summary["residual_variance"] = fit.get("residual_variance") if isinstance(fit, dict) else None
        summary["between_variance"] = fit.get("between_variance") if isinstance(fit, dict) else None
    return {
        "installed": lifecycle.get("installed_fill_tilt") if isinstance(lifecycle, dict) else None,
        "fitted": reading.get("fitted") if isinstance(reading, dict) else None,
        "raw": reading.get("raw") if isinstance(reading, dict) else None,
        "status": summary,
    }


def public_service_summary(public):
    """The public FIFO service layer's learner (public-learner.json
    public_service): its strength, forgetting and blocks, the identified
    services refused, and the lone prints at the resting best whose
    millisecond had no quote (not identified, never counted as zero service).
    Records only."""
    service = public.get("public_service") if isinstance(public, dict) else None
    if not isinstance(service, dict):
        return None
    out = {name: service.get(name) for name in (
        "strength", "forgetting_per_second", "scored_blocks", "unscorable_blocks", "dropped_blocks",
        "refused_blocks", "forward_log_score", "identified_services_refused", "identified_without_quote",
        "last_identified_ms")}
    # `cells` is the number of (side, ordinary lots) cells the layer holds.
    out["cells"] = service.get("cells")
    return out


def forecast_windows(events):
    """The fill forecasts of decision labels per operating window, from the
    run log's model_lifecycle records (forecast_orders and
    forecast_unknown_work/memory/law, differences of the Learner's counts):
    each record counts in the window whose operating_window record follows
    it. Records only, not a pass. forecast_response_unknown_* (forecasts
    that stood without their tilt response) are counted apart and are not
    in unknown_share."""
    fields = ("forecast_orders", "forecast_unknown_work", "forecast_unknown_memory", "forecast_unknown_law")
    response = ("forecast_response_unknown_work", "forecast_response_unknown_memory", "forecast_response_unknown_law")
    windows, current = [], dict.fromkeys(fields + response, 0)
    for event in events:
        values = event.get("values")
        if event.get("reason") == "model_lifecycle" and isinstance(values, dict) and "forecast_orders" in values:
            for name in fields + response:
                current[name] += int(values.get(name, 0) or 0)
        elif event.get("reason") == "operating_window":
            item = dict(current)
            item["wall_ms"] = event.get("wall_ms")
            unknown = sum(item[name] for name in fields[1:])
            item["unknown_share"] = unknown / item["forecast_orders"] if item["forecast_orders"] > 0 else None
            windows.append(item)
            current = dict.fromkeys(fields + response, 0)
    totals = {name: sum(window[name] for window in windows) for name in fields + response}
    unknown = sum(totals[name] for name in fields[1:])
    totals["unknown_share"] = unknown / totals["forecast_orders"] if totals["forecast_orders"] > 0 else None
    return {"windows": windows, "totals": totals}


# learning_window.rs OWN_AMBIGUOUS: a learning window broken because the
# own display was ambiguous at the touch or the imbalance levels.
OWN_AMBIGUOUS = "own display ambiguous at the touch or the imbalance levels"


def _find(value, key):
    """The first value under `key` anywhere in a JSON document."""
    if isinstance(value, dict):
        if key in value:
            return value[key]
        for item in value.values():
            found = _find(item, key)
            if found is not None:
                return found
    elif isinstance(value, list):
        for item in value:
            found = _find(item, key)
            if found is not None:
                return found
    return None


def censoring_summary(control, public):
    """Observations the own-versus-external ambiguity censored (#816/#831),
    per side [ask/sell, bid/buy] as the Learner reports them: the disposal
    depth's profiles not taken and forecasts at T dropped unscored (with the
    unscored share of the forecasts at T), the touch law's moves censored,
    and the learning windows broken by OWN_AMBIGUOUS (with its share of all
    window breaks). Cumulative since the statistics were formed; records
    only."""
    out = {}
    if isinstance(control, dict):
        exit_censored = control.get("exit_depth_censored")
        if isinstance(exit_censored, dict):
            out["exit_depth_ambiguous"] = exit_censored.get("ambiguous")
            unscored = exit_censored.get("unscored")
            out["exit_depth_unscored"] = unscored
            scores = control.get("exit_depth_scores")
            if isinstance(unscored, list) and isinstance(scores, list) and len(unscored) == len(scores):
                shares = []
                for dropped, score in zip(unscored, scores):
                    scored = score.get("scored") if isinstance(score, dict) else None
                    total = (dropped + scored) if isinstance(dropped, int) and isinstance(scored, int) else None
                    shares.append(dropped / total if total else None)
                out["exit_depth_unscored_share"] = shares
        out["touch_depth_censored"] = control.get("touch_depth_censored")
    labels = control.get("decision_labels") if isinstance(control, dict) else None
    counts = labels.get("counts") if isinstance(labels, dict) else None
    if isinstance(counts, dict):
        # Decision labels whose step an own command ended before its
        # endpoint: not scored (control-learner.json own_action_censoring
        # states what that rests on), with their share of the labels opened.
        opened = counts.get("opened")
        for name in ("truncated_by_own_action", "unordered_command_effect"):
            value = counts.get(name)
            out["labels_" + name] = value
            out["labels_" + name + "_share_of_opened"] = (
                value / opened if isinstance(value, int) and isinstance(opened, int) and opened > 0 else None)
        out["own_action_censoring"] = labels.get("own_action_censoring")
        censored = labels.get("own_action_censored")
        if isinstance(censored, dict):
            # Steps own commands ended, scored on what they showed up to the
            # effect: F_t > 0 at its upper bound for a step that filled, F_t = 0
            # at its lower bound for one that did not (both together); older
            # generations' unattributed fills are not scored. Per forecast:
            # mean P - y, mean squared error, mean log loss.
            block = {name: censored.get(name) for name in ("labels", "filled", "unfilled", "unattributed")}
            block["awaiting_settlement"] = labels.get("truncated_awaiting_settlement")
            block["traces_refused"] = counts.get("traces_refused")
            # Each score is read at the bound its outcome implies (filled: the
            # effect's upper bound; unfilled: its lower), so the scores favour
            # the forecast by as much as the effect's uncertainty allows: its
            # largest width and the widths per ceil(log2 ns).
            block["lenient_by_effect_width"] = True
            block["largest_effect_width_ns"] = censored.get("largest_effect_width_ns")
            block["effect_width_log2"] = censored.get("effect_width_log2")
            entries, entry_bytes = labels.get("trace_entries"), labels.get("trace_entry_bytes")
            block["trace_entries"] = entries
            block["trace_bytes"] = entries * entry_bytes if isinstance(entries, int) and isinstance(entry_bytes, int) else None
            for name in ("base", "corrected"):
                scores = censored.get(name)
                if isinstance(scores, dict):
                    count = scores.get("forecasts")
                    mean = lambda key: (scores.get(key) / count) if isinstance(count, int) and count > 0 else None
                    block[name] = {"forecasts": count, "mean_error": mean("error"),
                                   "mean_squared_error": mean("squared_error"), "mean_log_loss": mean("log_loss"),
                                   "impossible": scores.get("impossible"), "largest_error": scores.get("largest_error")}
            out["own_action_censored"] = block
    breaks = _find(public, "window_breaks")
    if isinstance(breaks, dict):
        ambiguous = int(breaks.get(OWN_AMBIGUOUS, 0) or 0)
        total = sum(int(v or 0) for v in breaks.values())
        out["window_breaks_own_ambiguous"] = ambiguous
        out["window_breaks_own_ambiguous_share"] = ambiguous / total if total else None
    return out or None


def _midpoint(interval):
    """The midpoint of a serialized Interval {lower, upper}, else None."""
    if isinstance(interval, dict) and isinstance(interval.get("lower"), (int, float)) \
            and isinstance(interval.get("upper"), (int, float)):
        return (interval["lower"] + interval["upper"]) / 2
    return None


def exposure_summary(control):
    """Final design 6.3: the realized inventory mark-to-market against the
    approved BBO risk proxy, and the fills' markouts, from the Learner's
    diagnostic windows (control-learner.json exposure_comparison, summed over
    the completed windows that have both readings; latest_completed_window).
    Each window ends at the next real release, model or ordinary Funding
    boundary. risk_over_mtm_squared = sum of the per-change proxy
    sum (u q dX)^2 over sum of each window's (sum u q dX)^2: above 1 the
    per-change proxy overstates the variation over a window (BBO bounce),
    below 1 it understates it. Markouts per side [ask (sells), bid (buys)] in
    USDC: s*u*f*(X - p) at the first BBO change after the fill (`next`; a
    change in the fill's millisecond is enclosed both ways) and at the window
    end (`end`); per fill means use the fills with that horizon. Records
    only; a systematic gap goes to the owner, never into the weights."""
    if not isinstance(control, dict):
        return None
    comparison = control.get("exposure_comparison")
    latest = control.get("latest_completed_window")
    out = {"windows_completed": control.get("windows_completed")}
    if isinstance(latest, dict):
        seconds = (latest.get("end_ns", 0) - latest.get("start_ns", 0)) / 1e9
        out["latest_window"] = {
            "seconds": seconds,
            "fills": latest.get("fills"),
            "profit_rate_x": _midpoint(latest.get("profit_rate_x")),
            "risk_rate_x": _midpoint(latest.get("risk_rate_x")),
            "inventory_mtm_x": _midpoint(latest.get("inventory_mtm_x")),
            "inventory_mtm_rate_x": (_midpoint(latest.get("inventory_mtm_x")) / seconds
                                     if _midpoint(latest.get("inventory_mtm_x")) is not None and seconds > 0
                                     else None),
        }
    if not isinstance(comparison, dict):
        return out
    windows = comparison.get("windows") or 0
    mtm = _midpoint(comparison.get("inventory_mtm_x"))
    squared = _midpoint(comparison.get("inventory_mtm_squared_x"))
    risk = _midpoint(comparison.get("risk_x"))
    out["compared_windows"] = windows
    out["inventory_mtm_x_total"] = mtm
    out["inventory_mtm_x_mean"] = mtm / windows if mtm is not None and windows else None
    out["inventory_mtm_squared_x_mean"] = squared / windows if squared is not None and windows else None
    out["risk_proxy_x_mean"] = risk / windows if risk is not None and windows else None
    out["risk_over_mtm_squared"] = risk / squared if risk is not None and squared else None
    markout = comparison.get("markout")
    if isinstance(markout, dict):
        sides = {}
        for index, side in enumerate(("ask", "bid")):
            fills = (markout.get("fills") or [0, 0])[index]
            without = (markout.get("without_next") or [0, 0])[index]
            nxt = _midpoint((markout.get("next") or [None, None])[index])
            end = _midpoint((markout.get("end") or [None, None])[index])
            with_next = fills - without if isinstance(fills, int) and isinstance(without, int) else None
            sides[side] = {
                "fills": fills, "fills_without_next": without,
                "next_x_total": nxt, "end_x_total": end,
                "next_x_per_fill": nxt / with_next if nxt is not None and with_next else None,
                "end_x_per_fill": end / fills if end is not None and fills else None,
            }
        out["markout_windows"] = comparison.get("markout_windows")
        out["markout"] = sides
    return out


def label_markout_summary(control):
    """The fill-conditional markout of the matured decision labels at their
    frozen exposure endpoint (control-learner.json
    decision_labels.price_tilt.markout; side 0 own bid, 1 own ask), F*dM in
    lots x ticks: realized against the installed (corrected) and the public
    (base) forecasts of the same labels. Per label and per filled lot means.
    Records only."""
    labels = control.get("decision_labels") if isinstance(control, dict) else None
    tilt = labels.get("price_tilt") if isinstance(labels, dict) else None
    rows = tilt.get("markout") if isinstance(tilt, dict) else None
    if not isinstance(rows, list):
        return None
    out = {}
    for side, row in zip(("bid", "ask"), rows):
        if not isinstance(row, dict):
            continue
        item = dict(row)
        count, lots, based = row.get("labels") or 0, row.get("filled_lots") or 0, row.get("based") or 0
        item["realized_per_label"] = row.get("realized") / count if count else None
        item["corrected_per_label"] = row.get("corrected") / count if count else None
        item["realized_per_filled_lot"] = row.get("realized") / lots if lots else None
        item["base_per_based_label"] = row.get("base") / based if based else None
        out[side] = item
    return out


def learning_summary(run):
    lifecycle = read_json(os.path.join(run, "model_lifecycle.json"), {}) or {}
    control = read_json(os.path.join(run, "control-learner.json"))
    public = read_json(os.path.join(run, "public-learner.json"))
    operating_samples = lifecycle.get("operating_continuation_samples")
    applicable_samples = lifecycle.get("applicable_continuation_samples")

    def worker(status, fields):
        if not isinstance(status, dict):
            return None
        sequence = status.get("wal_sequence")
        result = {field: status.get(field) for field in fields}
        # Learning observes each record as the Trader commits it; the
        # sequence is that of the solve snapshot or status write.
        result["wal_sequence"] = sequence
        return result

    return {
        "control": worker(control, ("execution_fills", "unresolved_attempts",
                                   "interrupted_command_outcomes", "published_model", "published_snapshot",
                                   "inventory_exits", "execution_law_withheld",
                                   "statistics_began_without_history", "last_refusal")),
        "public": worker(public, ("collected_records", "parameter_publications", "fit_running", "last_refusal")),
        "fill_forecasts": forecast_summary(control),
        "price_tilt": price_tilt_summary(lifecycle, control),
        "censoring": censoring_summary(control, public),
        "exposure": exposure_summary(control),
        "label_markout": label_markout_summary(control),
        "public_service": public_service_summary(public),
        "trader": {field: lifecycle.get(field) for field in (
            "published_model_sha256", "published_control_sha256", "model_sha256", "control_sha256",
            "installs", "control_installs", "publication_lag_records", "last_control_cut_to_install_ns",
            "queue_filter_states_binding", "queue_filter_ns_per_entry", "queue_filter_other_apply_p99_ns", "queue_filter_share_ns", "queue_filter_refusals", "queue_filter_refusing_orders", "queue_filter_evaluations", "queue_filter_refusal_rate",
            "operating_continuation_samples", "applicable_continuation_samples", "learning",
            "retired_epochs", "last_retirement", "release_reduction",
        )},
        "sampled_continuation_availability": applicable_samples / operating_samples if (
            isinstance(operating_samples, int) and isinstance(applicable_samples, int)
            and 0 <= applicable_samples <= operating_samples and operating_samples > 0
        ) else None,
    }


def runtime_summary(run, status, last_report, events):
    rates = operational_summary(events)
    report = last_report if isinstance(last_report, dict) else {}
    status = status if isinstance(status, dict) else {}
    return {
        "model_sha256": status.get("model_sha256"),
        "model_epoch": status.get("model_epoch"),
        "model_fault": status.get("model_fault"),
        "model_unavailable": status.get("model_unavailable"),
        "market_degraded": status.get("market_degraded"),
        "control_sha256": status.get("control_sha256"),
        "control_valid_until_ns": status.get("control_valid_until_ns"),
        "control_continuation_evidence_sha256": status.get("control_continuation_evidence_sha256"),
        "phase": status.get("phase"),
        "control_constraints": status.get("control_constraints"),
        "last_decision": status.get("last_decision"),
        "semantic": status.get("semantic"),
        "operational_rates": rates,
        "command_dispatch": command_dispatch_summary(events),
        "ingress_batch": ingress_batch_summary(events),
        "operating_quotes": operating_quote_summary(events),
        "forecast_windows": forecast_windows(events),
        "release_reduction": release_reduction_summary(events),
        "release_mixing": release_mixing_summary(events),
        "control_renewals": control_renewal_summary(events),
        "connection_events": connection_event_summary(events),
        "retirements": retirement_summary(events),
        "request_windows": request_window_summary(events),
        "server_clock_offset": clock_offset_summary(events),
        "latency": latency_summary(events),
        "peak_rss_bytes": report.get("peak_rss_bytes"),
        "maximum_ingress_lag_ns": report.get("maximum_ingress_lag_ns"),
        "shed_records": report.get("shed_records"),
        "status_file": os.path.join(run, "status.json"),
        "status_available": bool(status),
    }


def load_runlog(directory):
    files = sorted(glob.glob(os.path.join(directory, "runlog-*.ndjson")))
    events, truncated = [], 0
    for f in files:
        ev, bad = read_lines(f)
        for e in ev:
            e["_file"] = f
        events += ev
        truncated += bad
    return files, events, truncated


def runlog_summary(directory, loaded=None):
    files, events, truncated = loaded or load_runlog(directory)
    reason = collections.Counter(e.get("reason") for e in events)
    by = collections.Counter("%s/%s" % (e.get("category"), e.get("reason")) for e in events)
    disconnects = collections.Counter(
        ("%s: %s" % (e.get("reason"), e.get("detail", "")))[:160]
        for e in events if e.get("category") == "connection"
        and e.get("reason") != "connection_ready" and e.get("reason") not in OVERLOADS)
    out = {
        "files": len(files),
        "events": len(events),
        "truncated_lines": truncated,
        "processes": reason["process_start"],
        "exits": {k: v for k, v in sorted(reason.items()) if k and k.startswith("process_exit")},
        "resumes": {k: reason[k] for k in ("resume_after_clean_stop", "resume_after_unclean_stop") if reason[k]},
        "connections": reason["connection_ready"],
        "disconnects": dict(disconnects),
        "overloads": sum(reason[k] for k in OVERLOADS),
        "clock_jumps": reason["clock_jump"],
        "trips": dict(collections.Counter(e["reason"] for e in events if e.get("category") == "trip")),
        "book": dict(collections.Counter("%s: %s" % (e.get("reason"), e.get("detail", ""))
                                         for e in events if e.get("category") == "book")),
        "checkpoints": {"written": reason["core_checkpoint"], "failed": reason["core_checkpoint_failed"]},
        "wal_events": {k.split("/", 1)[1]: v for k, v in sorted(by.items())
                       if k.startswith("wal/") and not k.endswith("/core_checkpoint")},
        "counts": dict(sorted(by.items())),
    }
    out["operational_rates"] = operational_summary(events)
    out["ingress_batch"] = ingress_batch_summary(events)
    out["latency"] = latency_summary(events)
    lag = [e for e in events if e.get("reason") == "latency_ingress_lag" and isinstance(e.get("values"), dict)]
    if lag:
        n = sum(e["values"].get("count", 0) for e in lag)
        p99 = [e["values"]["p99_ns"] / 1e6 for e in lag if e["values"].get("count")]
        # Windows are the time since the previous latency line of the same process.
        rates, last = [], {}
        for e in lag:
            key = e.get("_file")
            prev = last.get(key)
            window = (e["mono_ns"] - prev) / 1e9 if prev is not None and e["mono_ns"] > prev else 10.0
            last[key] = e["mono_ns"]
            rates.append(e["values"].get("count", 0) / window)
        out["ingress_lag"] = {
            "windows": len(lag),
            "records": n,
            "mean_ms": round(sum(e["values"].get("sum_ns", 0) for e in lag) / max(1, n) / 1e6, 3),
            "window_p99_ms_median": round(statistics.median(p99), 2) if p99 else None,
            "window_p99_ms_max": round(max(p99), 2) if p99 else None,
            "max_ms": round(max(e["values"].get("max_ns", 0) for e in lag) / 1e6, 2),
            "records_per_s_median": round(statistics.median(rates), 1),
            "records_per_s_max": round(max(rates), 1),
        }
    return out


def allocated_bytes(directory):
    """Count allocated blocks, without following symlinks or double-counting hard links."""
    total = os.stat(directory).st_blocks * 512
    pending = [directory]
    hardlinks = set()
    while pending:
        directory = pending.pop()
        try:
            with os.scandir(directory) as entries:
                for entry in entries:
                    try:
                        metadata = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        continue
                    if entry.is_dir(follow_symlinks=False):
                        pending.append(entry.path)
                    elif metadata.st_nlink > 1:
                        identity = (metadata.st_dev, metadata.st_ino)
                        if identity in hardlinks:
                            continue
                        hardlinks.add(identity)
                    total += metadata.st_blocks * 512
        except FileNotFoundError:
            continue
    return total


def storage(run, config):
    core = config.get("core_wal") or os.path.join(run, "core.wal")

    def journal(path):
        return [path] + [p for p in glob.glob(path + ".seg*") if re.search(r"\.seg\d{6,}$", p)]

    runlog = ((config.get("runlog") or {}).get("directory")) or os.path.join(run, "runlog")
    out = {
        "core_wal_bytes": size(journal(core)),
        "checkpoint_bytes": size(glob.glob(core + ".ckpt*")),
        "runlog_bytes": size(glob.glob(os.path.join(runlog, "runlog-*.ndjson"))),
        "quarantine_files": len(glob.glob(os.path.join(os.path.dirname(core), "quarantine", "*"))),
    }
    root = run
    try:
        out["instance_allocated_bytes"] = allocated_bytes(root)
    except OSError:
        pass
    try:
        filesystem = os.statvfs(root)
        out["disk_free_bytes"] = filesystem.f_bavail * filesystem.f_frsize
    except OSError:
        pass
    return out


def verdict(s):
    reasons = []
    r = s["runlog"]
    for k, v in r["exits"].items():
        if k != "process_exit_clean":
            reasons.append("%s x%d" % (k, v))
    if r["resumes"].get("resume_after_unclean_stop"):
        reasons.append("resume_after_unclean_stop x%d" % r["resumes"]["resume_after_unclean_stop"])
    if r["overloads"]:
        reasons.append("ingress overload x%d" % r["overloads"])
    if r["clock_jumps"]:
        reasons.append("clock jump x%d" % r["clock_jumps"])
    for k, v in r["trips"].items():
        if k.replace("halt_", "", 1) not in EXPECTED_HALTS:
            reasons.append("trip %s x%d" % (k, v))
    if r["checkpoints"]["failed"]:
        reasons.append("core_checkpoint_failed x%d" % r["checkpoints"]["failed"])
    last = s.get("last_report") or {}
    if last:
        model = last.get("model")
        if isinstance(model, str) and (model.startswith("ModelUnavailable") or model.startswith("ModelFault")):
            reasons.append(model)
        if last.get("clean_shutdown") is False:
            reasons.append("last run did not stop cleanly")
        if last.get("shed_records"):
            reasons.append("shed_records %d" % last["shed_records"])
        if last.get("failures"):
            reasons.append("failures %d" % last["failures"])
        if last.get("repaired_tails"):
            reasons.append("repaired WAL tails %d" % len(last["repaired_tails"]))
    runtime = s.get("runtime") or {}
    if not runtime.get("status_available"):
        reasons.append("status.json unavailable")
    return {"status": "attention" if reasons else "healthy", "reasons": reasons}


def markdown(s):
    run, v = s["run"], s["verdict"]
    lines = ["# mm-report: %s %s (%s)" % (run["venue"], run["symbol"], run["directory"]), ""]
    if v["status"] == "healthy":
        lines.append("**结论：正常**。没有异常退出、过载、时钟跳变或计划外的告警。")
    else:
        lines.append("**结论：需要关注**（%d 项）：" % len(v["reasons"]))
        lines += ["- %s" % x for x in v["reasons"]]
    r = s["runlog"]
    lines += ["", "生成时间 %s（UTC）。只读汇总；WAL 原文不在包里。" % s["generated_utc"], "",
              "## 进程与连接", "",
              "| 项 | 值 |", "|---|---|",
              "| 进程启动次数 | %d |" % r["processes"],
              "| 退出 | %s |" % (json.dumps(r["exits"], ensure_ascii=False) or "{}"),
              "| 重启方式 | %s |" % json.dumps(r["resumes"], ensure_ascii=False),
              "| 连接建立 | %d |" % r["connections"],
              "| 断连原因 | %s |" % (json.dumps(r["disconnects"], ensure_ascii=False)),
              "| 过载 | %d |" % r["overloads"],
              "| 时钟跳变 | %d |" % r["clock_jumps"],
              "| trip（halt） | %s |" % json.dumps(r["trips"], ensure_ascii=False),
              "| 检查点 | 写入 %d，失败 %d |" % (r["checkpoints"]["written"], r["checkpoints"]["failed"]),
              "| runlog 截断行 | %d |" % r["truncated_lines"]]
    lag = r.get("ingress_lag")
    if lag:
        lines += ["", "## 入口延迟", "",
                  "记录 %d 条；均值 %.2f ms；10 秒窗口 p99 的中位数 %s ms、最大 %s ms；单条最大 %s ms；"
                  "每秒记录数中位数 %s、最大 %s。" % (lag["records"], lag["mean_ms"], lag["window_p99_ms_median"],
                                           lag["window_p99_ms_max"], lag["max_ms"], lag["records_per_s_median"],
                                           lag["records_per_s_max"])]
    runtime = s.get("runtime") or {}
    rates = runtime.get("operational_rates") or {}
    dispatch = runtime.get("command_dispatch") or {}
    lines += ["", "## 模型与控制快照", "", "| 项 | 值 |", "|---|---|",
              "| model_sha256 / epoch | %s / %s |" % (runtime.get("model_sha256"), runtime.get("model_epoch")),
              "| model_fault | %s |" % runtime.get("model_fault"),
              "| model_unavailable | %s |" % runtime.get("model_unavailable"),
              "| market_degraded | %s |" % runtime.get("market_degraded"),
              "| control_sha256 | %s |" % runtime.get("control_sha256"),
              "| control_valid_until_ns | %s |" % runtime.get("control_valid_until_ns"),
              "| control_continuation_evidence_sha256 | %s |" % runtime.get("control_continuation_evidence_sha256"),
              "| phase | %s |" % runtime.get("phase"),
              "| control_constraints | %s |" % json.dumps(runtime.get("control_constraints"), ensure_ascii=False),
              "| last_decision | %s |" % json.dumps(runtime.get("last_decision"), ensure_ascii=False),
              "| semantic | %s |" % runtime.get("semantic"),
              "", "## 决策计数（runlog operational_rates）", "", "| 项 | 值 |", "|---|---|",
              "| events | %s |" % rates.get("events", 0),
              "| decisions | %s |" % rates.get("decisions", 0),
              "| chosen（非基准动作） | %s |" % rates.get("chosen", 0),
              "| unknown | %s |" % rates.get("unknown", 0),
              "| refusals | %s |" % rates.get("refusals", 0),
              "| ingress batch | %s |" % json.dumps(runtime.get("ingress_batch", {}), ensure_ascii=False),
              "| 决策产生的 Prepared | %s |" % dispatch.get("prepared_by_decisions"),
              "| Attempt | %s |" % rates.get("sends", 0),
              "| 完成观测的传输任务 | %s |" % dispatch.get("dispatches_observed"),
              "| 已进入传输 | %s |" % dispatch.get("transport_started"),
              "| 与响应证据匹配的交易所 ACK | %s |" % dispatch.get("exchange_ack"),
              "| Attempt 前撤回及原因 | %s |" % json.dumps(dispatch.get("withdrawn_before_attempt_by_reason"), ensure_ascii=False),
              "| Attempt 后撤回及原因 | %s |" % json.dumps(dispatch.get("revoked_after_attempt_by_reason"), ensure_ascii=False),
              "| Fill | %s |" % rates.get("fills", 0),
              "| Peak RSS bytes | %s |" % runtime.get("peak_rss_bytes"),
              "| maximum ingress lag ns | %s |" % runtime.get("maximum_ingress_lag_ns"),
              "| shed_records | %s |" % runtime.get("shed_records")]
    latency = runtime.get("latency") or {}
    if latency:
        lines += ["", "### 各阶段延迟", "", "| 阶段 | 样本 | P99.9 ms | 最大 ms |", "|---|---:|---:|---:|"]
        for stage, values in sorted(latency.items()):
            lines.append("| %s | %s | %s | %s |" % (
                stage, values.get("records", 0), values.get("p999_ms"), values.get("max_ms")))
        lines.append("分位数是 log2 直方图桶上界。样本不足时不据此宣称 P99.9 达标。")
    learning = s["learning"]
    tilt = learning.get("price_tilt") or {}
    installed, fitted = tilt.get("installed") or {}, tilt.get("fitted") or {}
    lines += ["", "## 私有价格倾斜", "", "| 项 | 值 |", "|---|---|",
              "| 已安装模型施加 θ（买, 卖） / identified / 标签 | %s / %s / %s |" % (
                  installed.get("tilt"), installed.get("identified"), installed.get("labels")),
              "| Learner 下次发布 θ / identified / 标签 | %s / %s / %s |" % (
                  fitted.get("tilt"), fitted.get("identified"), fitted.get("labels")),
              "| 收缩前 θ̂ | %s |" % tilt.get("raw")]
    exposure = learning.get("exposure") or {}
    markout = exposure.get("markout") or {}
    lines += ["", "## 库存盯市与风险代理、成交 markout（最终规范 §6.3）", "",
              "诊断窗口到下一次真实发布、模型或普通 Funding 边界结束；只记录，不改权重。", "",
              "| 项 | 值 |", "|---|---|",
              "| 对照窗口数 | %s |" % exposure.get("compared_windows"),
              "| 库存盯市损益合计 USDC | %s |" % exposure.get("inventory_mtm_x_total"),
              "| 每窗口盯市损益平方均值 USDC² | %s |" % exposure.get("inventory_mtm_squared_x_mean"),
              "| 每窗口风险代理均值 USDC² | %s |" % exposure.get("risk_proxy_x_mean"),
              "| 风险代理 / 盯市损益平方 | %s |" % exposure.get("risk_over_mtm_squared")]
    for side in ("ask", "bid"):
        row = markout.get(side) or {}
        lines.append("| markout %s：成交 %s（无下一次 BBO 变化 %s），下一次变化每笔 %s，窗口终点每笔 %s USDC |" % (
            side, row.get("fills"), row.get("fills_without_next"), row.get("next_x_per_fill"),
            row.get("end_x_per_fill")))
    lines += ["", "## 学习和安装状态", "", "```json", json.dumps(learning, ensure_ascii=False, indent=2), "```"]
    w = s["storage"]
    lines += ["", "## 存储", "", "| 项 | 字节 |", "|---|---|"]
    lines += ["| %s | %s |" % (k, "{:,}".format(v)) for k, v in w.items()]
    if s.get("last_report"):
        lines += ["", "## 最后一次运行报告（report.json）", "", "```", json.dumps(s["last_report"], ensure_ascii=False), "```"]
    return "\n".join(lines) + "\n"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("run_dir")
    ap.add_argument("--out")
    ap.add_argument("--pack", action="store_true", help="also write OUT.tar.gz (summaries, runlog)")
    a = ap.parse_args(argv)
    run = os.path.abspath(a.run_dir)
    if not os.path.isdir(run):
        print("mm-report: %s is not a directory" % run, file=sys.stderr)
        return 1
    config = read_json(os.path.join(run, "config.json"), {}) or {}
    status = read_json(os.path.join(run, "status.json"), {}) or {}
    contract = ((config.get("binding") or {}).get("contract") or {}).get("identity") or {}
    ident = {
        "venue": (config.get("binding") or {}).get("venue", "unknown"),
        "environment": (config.get("binding") or {}).get("environment", "live"),
        "symbol": contract.get("instrument", "unknown"),
    }
    runlog_dir = ((config.get("runlog") or {}).get("directory")) or os.path.join(run, "runlog")
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    out = os.path.abspath(a.out or "mm-report-%s-%s" % (os.path.basename(run), stamp))
    runlog_events = load_runlog(runlog_dir)
    last_report = read_json(os.path.join(run, "report.json"))
    s = {
        "generated_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "run": dict(ident, directory=run),
        "runlog": runlog_summary(runlog_dir, runlog_events),
        "storage": storage(run, config),
        "runtime": runtime_summary(run, status, last_report, runlog_events[1]),
        "learning": learning_summary(run),
        "last_report": last_report,
    }
    s["verdict"] = verdict(s)
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(s, f, indent=1, ensure_ascii=False)
        f.write("\n")
    with open(os.path.join(out, "summary.md"), "w") as f:
        f.write(markdown(s))
    if a.pack:
        base = os.path.basename(out)
        with tarfile.open(out + ".tar.gz", "w:gz") as t:
            for name in ("summary.md", "summary.json"):
                t.add(os.path.join(out, name), arcname="%s/%s" % (base, name))
            for f in sorted(glob.glob(os.path.join(runlog_dir, "*"))):
                if os.path.isfile(f) and (f.endswith(".ndjson") or f.endswith(".json")):
                    t.add(f, arcname="%s/runlog/%s" % (base, os.path.basename(f)))
        print(out + ".tar.gz")
    print(os.path.join(out, "summary.md"))
    print("verdict: %s %s" % (s["verdict"]["status"], "; ".join(s["verdict"]["reasons"])), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
