//! How much memory this machine uses, and how much of that is Claude's, for `status`.
//!
//! - Linux: `/proc/meminfo` (used = `MemTotal − MemAvailable`, so page cache that can be given back
//!   does not count) and each process's proportional share (`Pss` in `smaps_rollup`, so pages two
//!   processes share are not counted twice). Kernel = `Slab + KernelStack + PageTables`. Inside a
//!   container `Slab` reads 0 and the kernel is not ours to see, so it is left out.
//! - macOS: `sysctl hw.memsize`, `vm_stat` (used = active + wired + compressed; kernel = wired) and
//!   `ps` (resident size: shared pages are counted in each process, so Claude reads a little high).
//! - Windows: PowerShell (total and free memory, the kernel's paged and non-paged pools, and each
//!   process's working set).
//!
//! "Claude" is every `claude` process **and the processes it started** (MCP servers and the like:
//! they would not run without it).

use std::collections::{BTreeMap, BTreeSet};

/// One machine's memory, in bytes. A value that could not be read is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemUse {
    pub total: u64,
    pub used: u64,
    pub claude: Option<u64>,
    pub kernel: Option<u64>,
}

/// One process: pid, parent pid, name (without a path or `.exe`), and its memory in bytes.
#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub bytes: u64,
}

/// The memory of the `claude` processes and everything under them.
pub fn claude_bytes(procs: &[Proc]) -> u64 {
    let by_pid: BTreeMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut seen = BTreeSet::new();
    procs
        .iter()
        .filter(|p| {
            // Walk up to the first ancestor that is claude, guarding against loops and pid reuse
            let mut cur = Some(*p);
            let mut steps = 0;
            while let Some(q) = cur {
                if q.name == "claude" {
                    return true;
                }
                steps += 1;
                if steps > 64 || q.ppid == q.pid {
                    return false;
                }
                cur = by_pid.get(&q.ppid).copied();
            }
            false
        })
        .filter(|p| seen.insert(p.pid))
        .map(|p| p.bytes)
        .sum()
}

/// The values of `/proc/meminfo` this needs: (total, available, kernel), in bytes. The kernel is
/// `None` inside a container, where `Slab` reads 0.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64, Option<u64>)> {
    let kb = |key: &str| {
        text.lines().find_map(|l| {
            let rest = l.strip_prefix(key)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<u64>().ok().map(|v| v * 1024)
        })
    };
    let total = kb("MemTotal")?;
    let avail = kb("MemAvailable")?;
    let slab = kb("Slab").unwrap_or(0);
    let kernel = (slab > 0).then(|| slab + kb("KernelStack").unwrap_or(0) + kb("PageTables").unwrap_or(0));
    Some((total, avail.min(total), kernel))
}

/// This machine's memory now, or `None` when it cannot be read here.
pub fn read() -> Option<MemUse> {
    imp::read()
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    pub fn read() -> Option<MemUse> {
        let (total, avail, kernel) = parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
        Some(MemUse { total, used: total - avail, claude: Some(claude_bytes(&procs())), kernel })
    }

    fn procs() -> Vec<Proc> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
        dir.flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                // `pid (name) state ppid …` — the name may hold spaces and parentheses
                let close = stat.rfind(')')?;
                let name = stat[stat.find('(')? + 1..close].to_string();
                let ppid = stat[close + 1..].split_whitespace().nth(1)?.parse().ok()?;
                // Another user's process cannot be read; it is not Claude's anyway
                let bytes = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                    .ok()
                    .and_then(|s| {
                        s.lines().find_map(|l| l.strip_prefix("Pss:")?.split_whitespace().next()?.parse::<u64>().ok())
                    })
                    .map_or(0, |kb| kb * 1024);
                Some(Proc { pid, ppid, name, bytes })
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::process::Command;

    fn out(cmd: &str, args: &[&str]) -> Option<String> {
        let o = Command::new(cmd).args(args).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    pub fn read() -> Option<MemUse> {
        let total: u64 = out("sysctl", &["-n", "hw.memsize"])?.trim().parse().ok()?;
        let vm = out("vm_stat", &[])?;
        let page: u64 = vm.split("page size of ").nth(1)?.split_whitespace().next()?.parse().ok()?;
        let pages = |key: &str| {
            vm.lines()
                .find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches('.').parse::<u64>().ok())
                .unwrap_or(0)
        };
        let wired = pages("Pages wired down:") * page;
        let used = (pages("Pages active:") * page + wired + pages("Pages occupied by compressor:") * page).min(total);
        let procs: Vec<Proc> = out("ps", &["-axo", "pid=,ppid=,rss=,comm="])
            .map(|s| {
                s.lines()
                    .filter_map(|l| {
                        let mut w = l.split_whitespace();
                        let pid = w.next()?.parse().ok()?;
                        let ppid = w.next()?.parse().ok()?;
                        let kb: u64 = w.next()?.parse().ok()?;
                        let comm = w.collect::<Vec<_>>().join(" ");
                        let name = comm.rsplit('/').next().unwrap_or(&comm).to_string();
                        Some(Proc { pid, ppid, name, bytes: kb * 1024 })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let claude = (!procs.is_empty()).then(|| claude_bytes(&procs));
        Some(MemUse { total, used, claude, kernel: Some(wired) })
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::process::Command;

    /// Prints `T <total KB>`, `F <free KB>`, `K <pool bytes>`, then one `<pid> <ppid> <bytes> <name>`
    /// line per process.
    const SCRIPT: &str = "$o=Get-CimInstance Win32_OperatingSystem; 'T '+$o.TotalVisibleMemorySize; 'F '+$o.FreePhysicalMemory; \
        $m=Get-CimInstance Win32_PerfRawData_PerfOS_Memory; 'K '+([uint64]$m.PoolPagedBytes+[uint64]$m.PoolNonpagedBytes); \
        Get-CimInstance Win32_Process | ForEach-Object { ''+$_.ProcessId+' '+$_.ParentProcessId+' '+$_.WorkingSetSize+' '+$_.Name }";

    pub fn read() -> Option<MemUse> {
        let o = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]).output().ok()?;
        let text = String::from_utf8_lossy(&o.stdout);
        let tagged = |tag: &str| {
            text.lines().find_map(|l| l.trim().strip_prefix(tag)?.trim().parse::<u64>().ok())
        };
        let total = tagged("T ")? * 1024;
        let used = total.saturating_sub(tagged("F ")? * 1024);
        let procs: Vec<Proc> = text
            .lines()
            .filter_map(|l| {
                let mut w = l.trim().splitn(4, ' ');
                let pid = w.next()?.parse().ok()?;
                let ppid = w.next()?.parse().ok()?;
                let bytes = w.next()?.parse().ok()?;
                let name = w.next()?.trim();
                let name = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name).to_string();
                Some(Proc { pid, ppid, name, bytes })
            })
            .collect();
        let claude = (!procs.is_empty()).then(|| claude_bytes(&procs));
        Some(MemUse { total, used, claude, kernel: tagged("K ") })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn read() -> Option<super::MemUse> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, name: &str, mb: u64) -> Proc {
        Proc { pid, ppid, name: name.into(), bytes: mb << 20 }
    }

    #[test]
    fn claude_counts_its_children_and_grandchildren() {
        let procs = [
            p(1, 0, "systemd", 10),
            p(10, 1, "tmux", 5),
            p(20, 10, "claude", 300),
            p(21, 20, "node", 100),
            p(22, 21, "npm", 50),
            p(30, 10, "claude", 200),
            p(40, 1, "chrome", 700),
        ];
        assert_eq!(claude_bytes(&procs), 650 << 20);
        assert_eq!(claude_bytes(&[p(5, 5, "self-parent", 1)]), 0);
    }

    #[test]
    fn meminfo_gives_total_available_and_the_kernel() {
        let host = "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    6000000 kB\nSlab:  300000 kB\nKernelStack: 20000 kB\nPageTables: 80000 kB\n";
        assert_eq!(parse_meminfo(host), Some((16_000_000 * 1024, 6_000_000 * 1024, Some(400_000 * 1024))));
        // A container: Slab reads 0, so the kernel is not known
        let container = "MemTotal: 25165824 kB\nMemAvailable: 11196572 kB\nSlab: 0 kB\nKernelStack: 50144 kB\nPageTables: 211480 kB\n";
        assert_eq!(parse_meminfo(container).unwrap().2, None);
        assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
    }
}
