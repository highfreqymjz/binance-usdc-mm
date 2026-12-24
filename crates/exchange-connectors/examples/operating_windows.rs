//! Read summary NDJSON on stdin, write enriched operating windows on stdout.
//! No network, account, WAL or trading runtime is started.
use exchange_connectors::runlog::{Entry, Reason};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
};

fn derive(values: &BTreeMap<String, i128>, rate: Option<f64>, out: &mut Vec<(&'static str, i128)>) {
    // Only sparse counters default to zero. Missing valuation or rate is unknown.
    let get = |key: &str| values.get(key).copied().unwrap_or(0);
    // A projection at the current reconciled target rate. These are
    // operational opportunity proxies, never actual matched fills.
    if get("print_gaps") == 0 && get("unclassified_print_atoms") == 0 && get("window_ns") > 0 {
        let market = get("ordinary_print_atoms");
        let available = get("available_print_atoms");
        let resting = get("resting_print_atoms");
        if market > 0 {
            out.push((
                "available_share_ppm",
                (available as f64 / market as f64 * 1e6) as i128,
            ));
        }
        if available > 0 {
            out.push((
                "resting_share_ppm",
                (resting as f64 / available as f64 * 1e6) as i128,
            ));
        }
        if let Some(rate) = rate {
            let target = rate * get("window_ns") as f64 / 1e9;
            out.push(("projected_target_atoms", target.ceil() as i128));
            out.push((
                "resting_capacity_shortfall",
                i128::from(target > resting as f64),
            ));
            if resting > 0 {
                out.push((
                    "required_resting_capture_ppm",
                    (target / resting as f64 * 1e6).ceil() as i128,
                ));
            }
        }
    }
    let both = get("both_resting_ns");
    let inventory = get("inventory_authorized_ns");
    let any = both.saturating_add(get("single_resting_ns"));
    for (key, n, d) in [
        (
            "desired_known_authorized_ppm",
            get("desired_known_ns"),
            get("authorized_ns"),
        ),
        (
            "desired_dual_authorized_ppm",
            get("desired_dual_ns"),
            get("authorized_ns"),
        ),
        (
            "desired_dual_ppm",
            get("desired_dual_ns"),
            get("desired_known_ns"),
        ),
        ("both_resting_ppm", both, get("authorized_ns")),
        (
            "single_resting_ppm",
            get("single_resting_ns"),
            get("authorized_ns"),
        ),
        ("no_resting_ppm", get("no_resting_ns"), get("authorized_ns")),
        ("any_resting_ppm", any, get("authorized_ns")),
        (
            "flat_both_resting_ppm",
            get("flat_both_resting_ns"),
            get("flat_authorized_ns"),
        ),
        (
            "inventory_both_resting_ppm",
            get("inventory_both_resting_ns"),
            inventory,
        ),
        ("reverse_resting_ppm", get("reverse_resting_ns"), inventory),
        (
            "fills_with_reverse_ppm",
            get("fills_with_reverse_resting"),
            get("fills_reverse_observed"),
        ),
    ] {
        if d > 0 {
            out.push((key, n * 1_000_000 / d));
        }
    }

    if get("booking_read_errors") != 0 {
        return;
    }
    let Some(scale) = values
        .get("money_atom_scale_18")
        .copied()
        .filter(|s| *s > 0)
    else {
        return;
    };
    let per_second = |v: i128, ns: i128| v.checked_mul(1_000_000_000)?.checked_div(ns);
    if get("unflagged_fills") == 0
        && get("maker_notional_atoms") >= 0
        && let Some(maker) = get("maker_notional_atoms").checked_mul(scale)
    {
        for (key, ns) in [
            ("maker_per_second_18", get("window_ns")),
            ("maker_per_resting_second_18", any),
        ] {
            if let Some(rate) = per_second(maker, ns) {
                out.push((key, rate));
            }
        }
    }
    if let Some(delta) = values.get("trading_wealth_change_18").copied() {
        if let Some(rate) = per_second(delta, get("window_ns")) {
            out.push(("net_wealth_per_second_18", rate));
        }
        if let Some(volume) = get("buy_notional_atoms")
            .checked_add(get("sell_notional_atoms"))
            .and_then(|n| n.checked_mul(scale))
            .filter(|n| *n > 0)
            && let Some(ppb) = delta
                .checked_mul(1_000_000_000)
                .and_then(|n| n.checked_div(volume))
        {
            out.push(("net_wealth_per_notional_ppb", ppb));
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    for (i, line) in io::stdin().lock().lines().enumerate() {
        let mut entry: Entry =
            serde_json::from_str(&line?).map_err(|e| format!("line {}: {e}", i + 1))?;
        if entry.reason != Reason::OperatingWindow {
            continue;
        }
        match entry.values.get("operating_inputs_version") {
            None => {} // Historical windows already include derived values.
            Some(1) => {
                let rate = entry
                    .diagnostic
                    .as_ref()
                    .and_then(|v| v.get("required_atoms_per_second"))
                    .and_then(|v| v.as_f64())
                    .filter(|r| r.is_finite() && *r > 0.);
                let mut derived = Vec::new();
                derive(&entry.values, rate, &mut derived);
                entry
                    .values
                    .extend(derived.into_iter().map(|(k, v)| (k.to_owned(), v)));
            }
            Some(v) => return Err(format!("unsupported operating inputs version {v}").into()),
        }
        serde_json::to_writer(&mut output, &entry)?;
        writeln!(output)?;
    }
    output.flush()?;
    Ok(())
}

#[test]
fn continuous_coverage_and_economics_use_matching_units() {
    let mut out = Vec::new();
    derive(&BTreeMap::new(), None, &mut out);
    assert!(out.is_empty());
    let values = BTreeMap::from([
        ("money_atom_scale_18".into(), 10_000_000_000),
        ("trading_wealth_change_18".into(), -1_000_000_000_000_000),
        ("window_ns".into(), 2_000_000_000),
        ("authorized_ns".into(), 1_000_000_000),
        ("both_resting_ns".into(), 400_000_000),
        ("single_resting_ns".into(), 100_000_000),
        ("no_resting_ns".into(), 500_000_000),
        ("maker_notional_atoms".into(), 100_000_000),
        ("buy_notional_atoms".into(), 100_000_000),
    ]);
    derive(&values, None, &mut out);
    assert!(out.contains(&("both_resting_ppm", 400_000)));
    assert!(out.contains(&("maker_per_second_18", 500_000_000_000_000_000)));
    assert!(out.contains(&("maker_per_resting_second_18", 2_000_000_000_000_000_000)));
    assert!(out.contains(&("net_wealth_per_notional_ppb", -1_000_000)));
    assert!(!out.iter().any(|(k, _)| *k == "inventory_both_resting_ppm"));
}
