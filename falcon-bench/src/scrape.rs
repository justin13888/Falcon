//! Reading Prometheus text: sums and quantiles. Falcon exposes its
//! histograms as summaries, so there are no buckets to read.

/// Sum every sample of a metric family across label sets. Summary `_sum` /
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

/// The `quantile` of a summary `family`, taking the largest across label
/// sets. `None` before any observation.
pub(super) fn summary_quantile(exposition: &str, family: &str, quantile: &str) -> Option<f64> {
    let needle = format!("quantile=\"{quantile}\"");
    exposition
        .lines()
        .filter(|l| l.starts_with(&format!("{family}{{")) && l.contains(&needle))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .reduce(f64::max)
}
