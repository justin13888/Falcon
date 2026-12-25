//! Reading Prometheus text: sums, buckets and quantiles.

use std::collections::HashMap;

use serde_json::json;

/// Sum every sample of a metric family across label sets. Histogram `_sum` /
/// `_count` series are addressed by their full suffixed name.
pub(super) fn metric_sum(exposition: &str, family: &str) -> f64 {
    exposition
        .lines()
        .filter(|line| {
            !line.starts_with('#')
                && (line.starts_with(&format!("{family}{{"))
                    || line.starts_with(&format!("{family} ")))
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// Approximate p50/p95/p99 (seconds) of a Prometheus histogram family from its
/// `_bucket` series, aggregated across label sets. Returns JSON `null` when the
/// histogram has no observations yet (nothing the driver could report). The
/// interpolation matches PromQL `histogram_quantile`.
pub(super) fn histogram_percentiles(exposition: &str, family: &str) -> serde_json::Value {
    let buckets = parse_histogram_buckets(exposition, family);
    match (
        histogram_quantile(&buckets, 0.50),
        histogram_quantile(&buckets, 0.95),
        histogram_quantile(&buckets, 0.99),
    ) {
        (Some(p50), Some(p95), Some(p99)) => json!({
            "p50_seconds": p50,
            "p95_seconds": p95,
            "p99_seconds": p99,
        }),
        _ => serde_json::Value::Null,
    }
}

/// Cumulative `(le, count)` pairs for `family`, summed across every label set
/// and sorted ascending by upper bound (`+Inf` last).
fn parse_histogram_buckets(exposition: &str, family: &str) -> Vec<(f64, f64)> {
    let bucket = format!("{family}_bucket");
    let mut by_le: HashMap<String, f64> = HashMap::new();
    for line in exposition.lines() {
        if line.starts_with('#') || !line.starts_with(&bucket) {
            continue;
        }
        let (Some(le), Some(value)) = (
            label_value(line, "le"),
            line.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok()),
        ) else {
            continue;
        };
        *by_le.entry(le).or_insert(0.0) += value;
    }
    let mut buckets: Vec<(f64, f64)> = by_le
        .into_iter()
        .map(|(le, count)| {
            let bound = if le == "+Inf" {
                f64::INFINITY
            } else {
                le.parse::<f64>().unwrap_or(f64::INFINITY)
            };
            (bound, count)
        })
        .collect();
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    buckets
}

/// Linear-interpolated quantile over cumulative histogram buckets (PromQL
/// `histogram_quantile` semantics). `None` if there are no observations.
pub(super) fn histogram_quantile(buckets: &[(f64, f64)], q: f64) -> Option<f64> {
    let total = buckets.last()?.1;
    if total <= 0.0 {
        return None;
    }
    let rank = q * total;
    let mut prev_bound = 0.0;
    let mut prev_count = 0.0;
    for &(bound, count) in buckets {
        if count >= rank {
            // The +Inf bucket has no finite upper edge to interpolate into;
            // PromQL returns the highest finite bound in that case.
            if bound.is_infinite() {
                return Some(prev_bound);
            }
            let frac = if count > prev_count {
                (rank - prev_count) / (count - prev_count)
            } else {
                0.0
            };
            return Some(prev_bound + frac * (bound - prev_bound));
        }
        prev_bound = bound;
        prev_count = count;
    }
    Some(prev_bound)
}

/// Value of the `key="…"` label in a Prometheus exposition line.
fn label_value(line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}
