//! Process CPU time and peak memory, read from Linux /proc. Other systems
//! report `null`.

use std::fs;

/// Clock ticks per second for /proc times. USER_HZ is 100 on every
/// mainstream Linux architecture; reading it properly needs sysconf.
const USER_HZ: f64 = 100.0;

/// User plus system CPU seconds used by this process so far.
pub fn cpu_seconds() -> Option<f64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised command name, which may contain spaces.
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // utime and stime are fields 14 and 15 of the full line, 12 and 13 here.
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) / USER_HZ)
}

/// Peak resident set size in MiB.
pub fn peak_rss_mib() -> Option<f64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn reads_proc() {
        assert!(super::cpu_seconds().is_some_and(|s| s >= 0.0));
        assert!(super::peak_rss_mib().is_some_and(|m| m > 0.0));
    }
}
