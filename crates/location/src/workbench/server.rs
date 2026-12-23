//! How much room the server has right now, so the agent can fit its work to it.

use std::path::Path;

use serde_json::{Value, json};

/// Share of the last 10 s in which work had to wait for the CPU. Near 0 when idle; six long routes at
/// once on 0.1 CPU pass this after about 10 s and reach 50.
const BUSY_PERCENT: f64 = 20.0;
const LOW_MEMORY_MB: u64 = 80;
/// Below this no further map is downloaded.
const LOW_STORAGE_MB: u64 = 200;

const MB: u64 = 1024 * 1024;

/// CPU, memory and storage now. A part is `null` when the system does not say.
pub(super) fn status(db_path: &str) -> Value {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let cgroup = |f: &str| read(&format!("/sys/fs/cgroup/{f}"));
    // The container's own figures first, else the machine's.
    let waiting = cpu_waiting(&cgroup("cpu.pressure"))
        .or_else(|| cpu_waiting(&read("/proc/pressure/cpu")));
    let machine = field(&read("/proc/meminfo"), "MemAvailable:").map(|kb| kb / 1024);
    let container =
        container_free_mb(&cgroup("memory.max"), &cgroup("memory.current"), &cgroup("memory.stat"));
    let memory = match (container, machine) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let storage = free_storage_mb(db_path);
    json!({
        "cpu": waiting.map(|w| if w >= BUSY_PERCENT { "busy" } else { "normal" }),
        "memory": memory.map(|m| if m < LOW_MEMORY_MB { "low" } else { "normal" }),
        "free_memory_mb": memory,
        "storage": storage.map(|s| if s < LOW_STORAGE_MB { "low" } else { "normal" }),
        "free_storage_mb": storage,
    })
}

pub(super) fn storage_is_low(db_path: &str) -> bool {
    free_storage_mb(db_path).is_some_and(|s| s < LOW_STORAGE_MB)
}

/// `some avg10=22.83 avg60=…` → 22.83
fn cpu_waiting(pressure: &str) -> Option<f64> {
    let line = pressure.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace().find_map(|w| w.strip_prefix("avg10="))?.parse().ok()
}

/// The number after `name` at the start of a line.
fn field(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

/// `None` without a limit. File cache the kernel can drop counts as free.
fn container_free_mb(max: &str, current: &str, stat: &str) -> Option<u64> {
    let max: u64 = max.trim().parse().ok()?;
    let current: u64 = current.trim().parse().ok()?;
    let droppable = field(stat, "inactive_file ").unwrap_or(0);
    Some(max.saturating_sub(current.saturating_sub(droppable)) / MB)
}

#[cfg(unix)]
fn free_storage_mb(db_path: &str) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = Path::new(db_path).parent().filter(|p| !p.as_os_str().is_empty());
    let dir = std::ffi::CString::new(dir.unwrap_or(Path::new(".")).as_os_str().as_bytes()).ok()?;
    let mut out = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `dir` is NUL-terminated and `out` is only read after statvfs reports success.
    let stat = unsafe {
        if libc::statvfs(dir.as_ptr(), out.as_mut_ptr()) != 0 {
            return None;
        }
        out.assume_init()
    };
    #[allow(clippy::unnecessary_cast)] // the field types differ between systems
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64) / MB)
}

#[cfg(not(unix))]
fn free_storage_mb(_db_path: &str) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_container_figures() {
        let pressure = "some avg10=22.83 avg60=7.55 avg300=2.98 total=5\nfull avg10=0.00 avg60=0.00";
        assert_eq!(cpu_waiting(pressure), Some(22.83));
        assert_eq!(cpu_waiting(""), None);

        let stat = "anon 1\ninactive_file 104857600\nactive_file 7\n";
        assert_eq!(container_free_mb("536870912\n", "314572800\n", stat), Some(312));
        assert_eq!(container_free_mb("max\n", "314572800\n", stat), None);
        assert_eq!(field("MemTotal: 9 kB\nMemAvailable:   2048 kB\n", "MemAvailable:"), Some(2048));
        assert!(free_storage_mb("/tmp/x.db").is_some());
    }
}
