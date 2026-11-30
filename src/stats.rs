//! Best-effort memory probes, read from Linux `/proc`. They return `None`
//! on other platforms. Used by the `XSTATS` command so the benchmark can
//! report memory per connection.

use std::fs;

/// Resident memory of this process (user-space: heap, stacks, binary).
pub fn process_rss_bytes() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    kb_field(&status, "VmRSS:")
}

/// Memory the kernel is using for TCP socket *buffers* (queued data) in
/// this network namespace. It does not include the fixed per-socket kernel
/// structures (~2-3 KB each), which the benchmark measures separately.
pub fn tcp_buffer_bytes() -> Option<u64> {
    let sockstat = fs::read_to_string("/proc/net/sockstat").ok()?;
    let tcp = sockstat.lines().find(|l| l.starts_with("TCP:"))?;
    // "TCP: inuse 5 orphan 0 tw 0 alloc 7 mem 2": mem is in pages.
    let mut words = tcp.split_whitespace();
    while let Some(word) = words.next() {
        if word == "mem" {
            let pages: u64 = words.next()?.parse().ok()?;
            return Some(pages * 4096);
        }
    }
    None
}

/// The host's `MemAvailable`. The benchmark diffs this before and after
/// opening connections to capture kernel memory too (both ends of each
/// socket when client and server share the machine).
pub fn host_mem_available_bytes() -> Option<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    kb_field(&meminfo, "MemAvailable:")
}

/// Parses lines like `VmRSS:    1234 kB` and returns bytes.
fn kb_field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with(name))?;
    let kb: u64 = line[name.len()..].split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kb_fields() {
        let text = "Name:\tx\nVmRSS:\t   2048 kB\n";
        assert_eq!(kb_field(text, "VmRSS:"), Some(2 * 1024 * 1024));
        assert_eq!(kb_field(text, "VmSwap:"), None);
    }
}
