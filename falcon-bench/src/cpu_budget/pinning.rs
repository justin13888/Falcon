//! Which CPUs falcon runs on, and how much of them it may use.

/// How many cores falcon is pinned to.
const PINNED_CORES: f64 = 4.0;

/// `list` if it names four different cores, as [`PINNED_CORES`] counts on.
pub(crate) fn four_cpus(list: &str) -> Result<String, String> {
    let mut cpus = std::collections::BTreeSet::new();
    for part in list.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let number = |text: &str| text.parse::<u16>().map_err(|e| format!("{text:?}: {e}"));
        cpus.extend(number(first)?..=number(last)?);
    }
    if cpus.len() == 4 {
        Ok(list.to_owned())
    } else {
        Err(format!("{list} names {} cores, not 4", cpus.len()))
    }
}

/// The CPU falcon may use, in cores: the pinned cores, or less under a
/// cgroup quota of `quota_percent` of one core.
pub(crate) fn capacity_cores(quota_percent: Option<u32>) -> f64 {
    quota_percent.map_or(PINNED_CORES, |q| (f64::from(q) / 100.0).min(PINNED_CORES))
}

/// The command falcon runs under: pinned with `taskset`, inside a
/// transient systemd scope with a CPU quota when one is set. Both exec in
/// place, so the spawned PID is falcon's own and its `/proc` CPU counters
/// are falcon's.
pub(crate) fn pinned_command(cpus: &str, quota_percent: Option<u32>) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(q) = quota_percent {
        argv.extend(["systemd-run", "--user", "--scope", "--quiet", "-p"].map(String::from));
        argv.push(format!("CPUQuota={q}%"));
    }
    argv.extend(["taskset".to_string(), "-c".to_string(), cpus.to_string()]);
    argv
}
