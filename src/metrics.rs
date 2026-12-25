//! Reads the numbers from /proc. The parsers take text, so the tests need no real server.
use std::collections::{HashMap, HashSet};
use std::fs;

/// Ticks: user, nice, system, idle, iowait, irq, softirq, steal. Guest time is already part of user time.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Cpu(pub [u64; 8]);

impl Cpu {
    pub fn total(&self) -> u64 {
        self.0.iter().sum()
    }

    /// Percent spent in these kinds of time since an earlier reading.
    fn part(&self, before: &Cpu, kinds: &[usize]) -> f64 {
        let total = self.total().saturating_sub(before.total());
        if total == 0 {
            return 0.0;
        }
        let used: u64 = kinds.iter().map(|&k| self.0[k].saturating_sub(before.0[k])).sum();
        (used as f64 * 100.0 / total as f64).min(100.0)
    }

    /// Everything but idle and waiting for a disk.
    pub fn busy(&self, before: &Cpu) -> f64 {
        self.part(before, &[0, 1, 2, 5, 6, 7])
    }

    /// User, system, waiting for a disk, and taken by the host for other servers.
    pub fn split(&self, before: &Cpu) -> [f64; 4] {
        [self.part(before, &[0, 1]), self.part(before, &[2, 5, 6]), self.part(before, &[4]), self.part(before, &[7])]
    }
}

/// The whole server first, then each core.
pub fn parse_cpu(stat: &str) -> Vec<Cpu> {
    stat.lines()
        .take_while(|l| l.starts_with("cpu"))
        .map(|l| {
            let mut cpu = Cpu::default();
            for (to, n) in cpu.0.iter_mut().zip(l.split_whitespace().skip(1)) {
                *to = n.parse().unwrap_or(0);
            }
            cpu
        })
        .collect()
}

/// Bytes.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Memory {
    pub total: u64,
    pub used: u64,
    /// Files kept in memory while nothing else needs it.
    pub cache: u64,
    pub swap_total: u64,
    pub swap_used: u64,
}

pub fn parse_memory(text: &str) -> Memory {
    let get = |key: &str| -> Option<u64> {
        let line = text.lines().find(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))?;
        line.split_whitespace().nth(1)?.parse::<u64>().ok().map(|kb| kb * 1024)
    };
    let of = |key| get(key).unwrap_or(0);
    let total = of("MemTotal");
    // Kernels before 3.14 have no MemAvailable.
    let free = get("MemAvailable").unwrap_or_else(|| of("MemFree") + of("Buffers") + of("Cached"));
    let swap_total = of("SwapTotal");
    let used = total.saturating_sub(free);
    let cache = (of("Buffers") + of("Cached") + of("SReclaimable")).saturating_sub(of("Shmem")).min(total - used);
    Memory { total, used, cache, swap_total, swap_used: swap_total.saturating_sub(of("SwapFree")) }
}

/// Received and sent bytes, and packets that failed or were dropped. Bridges, tunnels and containers repeat the
/// traffic of the real card, so they are left out when there is a real one; inside a container there is none.
pub fn parse_network(text: &str, real: impl Fn(&str) -> bool) -> [u64; 3] {
    let cards: Vec<(&str, [u64; 3])> = text
        .lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let v: Vec<u64> = rest.split_whitespace().filter_map(|n| n.parse().ok()).collect();
            (v.len() >= 12).then(|| (name.trim(), [v[0], v[8], v[2] + v[3] + v[10] + v[11]]))
        })
        .filter(|(name, _)| *name != "lo")
        .collect();
    let any_real = cards.iter().any(|(name, _)| real(name));
    let virtual_card = |name: &str| ["docker", "veth", "br-", "virbr", "tun", "tap", "wg", "cni", "flannel"].iter().any(|p| name.starts_with(p));
    let counted = cards.iter().filter(|(name, _)| if any_real { real(name) } else { !virtual_card(name) });
    counted.fold([0; 3], |sum, (_, v)| [sum[0] + v[0], sum[1] + v[1], sum[2] + v[2]])
}

/// Each real disk: bytes read, bytes written, milliseconds it was busy.
pub fn parse_disk_io(text: &str, real: impl Fn(&str) -> bool) -> Vec<(String, [u64; 3])> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let n = |i: usize| f.get(i)?.parse::<u64>().ok();
            // Sectors here are always 512 bytes, whatever the disk uses.
            real(f.get(2)?).then_some(())?;
            Some((f[2].to_string(), [n(5)? * 512, n(9)? * 512, n(12)?]))
        })
        .collect()
}

/// The mount points worth showing, `/` first and each disk once.
pub fn parse_mounts(text: &str) -> Vec<String> {
    let mut found: Vec<(&str, String)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (device, mount, kind) = (f.next()?, f.next()?, f.next()?);
            let disk = device.starts_with("/dev/") && !device.starts_with("/dev/loop") || kind == "zfs" || mount == "/";
            if !disk || ["squashfs", "iso9660", "rootfs"].contains(&kind) {
                return None;
            }
            Some((device, mount.replace("\\040", " ")))
        })
        .collect();
    // The service's own sandbox mounts the same disk again under longer paths.
    found.sort_by_key(|(_, mount)| mount.len());
    let mut seen = HashSet::new();
    found.into_iter().filter(|(device, _)| seen.insert(*device)).map(|(_, mount)| mount).take(8).collect()
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub mount: String,
    pub total: u64,
    pub used: u64,
    pub percent: f64,
    /// Percent of the files that fit; a disk can be full of small files with space left.
    pub inodes: f64,
}

fn disk(mount: String) -> Option<Disk> {
    let path = std::ffi::CString::new(mount.as_str()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path ends in a zero byte and `s` is a valid place for the answer.
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 || s.f_blocks == 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // The field types differ between platforms.
    let (size, blocks, free, open, files, files_free) =
        (s.f_frsize as u64, s.f_blocks as u64, s.f_bfree as u64, s.f_bavail as u64, s.f_files as u64, s.f_ffree as u64);
    let used = blocks.saturating_sub(free);
    // Like df: the part reserved for root does not count as free.
    let percent = used as f64 * 100.0 / (used + open).max(1) as f64;
    let inodes = files.saturating_sub(files_free) as f64 * 100.0 / files.max(1) as f64;
    Some(Disk { mount, total: blocks * size, used: used * size, percent, inodes })
}

pub fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn cpu() -> Vec<Cpu> {
    let mut cpu = parse_cpu(&read("/proc/stat"));
    if cpu.is_empty() {
        cpu.push(Cpu::default());
    }
    cpu
}

pub fn memory() -> Memory {
    parse_memory(&read("/proc/meminfo"))
}

pub fn network() -> [u64; 3] {
    parse_network(&read("/proc/net/dev"), |name| fs::metadata(format!("/sys/class/net/{name}/device")).is_ok())
}

/// Partitions and mapped volumes repeat their disk; only the disk itself has a device behind it.
pub fn disk_io() -> Vec<(String, [u64; 3])> {
    parse_disk_io(&read("/proc/diskstats"), |name| fs::metadata(format!("/sys/block/{name}/device")).is_ok())
}

pub fn disks() -> Vec<Disk> {
    parse_mounts(&read("/proc/self/mounts")).into_iter().filter_map(disk).collect()
}

/// Over 1, 5 and 15 minutes.
pub fn load() -> [f64; 3] {
    let text = read("/proc/loadavg");
    let mut n = text.split_whitespace().map(|n| n.parse().unwrap_or(0.0));
    [n.next().unwrap_or(0.0), n.next().unwrap_or(0.0), n.next().unwrap_or(0.0)]
}

pub fn parse_connections(text: &str) -> u64 {
    // `TCP: inuse 12 orphan 0 tw 3 ...`; the IPv6 file has the same line as TCP6.
    text.lines().find(|l| l.starts_with("TCP")).and_then(|l| l.split_whitespace().nth(2)?.parse().ok()).unwrap_or(0)
}

pub fn connections() -> u64 {
    parse_connections(&read("/proc/net/sockstat")) + parse_connections(&read("/proc/net/sockstat6"))
}

#[derive(Debug, PartialEq)]
pub struct Process {
    pub name: String,
    pub ticks: u64,
    pub pages: u64,
}

pub fn parse_process(stat: &str) -> Option<Process> {
    // A name may hold spaces and brackets, so the last bracket ends it.
    let (name, rest) = stat.split_once('(')?.1.rsplit_once(')')?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some(Process { name: name.to_string(), ticks: n(11)? + n(12)?, pages: n(21)? })
}

/// Only the short name is read, never the command line, which can hold passwords.
pub fn processes() -> HashMap<u32, Process> {
    let Ok(dir) = fs::read_dir("/proc") else { return HashMap::new() };
    dir.flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            Some((pid, parse_process(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?))
        })
        .collect()
}

pub fn page_size() -> u64 {
    // SAFETY: only reads a constant of the system.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64
}

pub fn uptime() -> u64 {
    read("/proc/uptime").split('.').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_counts_waiting_as_idle_and_guest_once() {
        let a = parse_cpu("cpu  100 0 100 700 100 0 0 0 50 0\ncpu0 1 1 1 1\nintr 5\n");
        assert_eq!(a, [Cpu([100, 0, 100, 700, 100, 0, 0, 0]), Cpu([1, 1, 1, 1, 0, 0, 0, 0])]);
        let b = Cpu([130, 10, 110, 710, 130, 0, 0, 10]);
        assert_eq!((b.busy(&a[0]), b.split(&a[0])), (60.0, [40.0, 10.0, 30.0, 10.0]));
        // A reset counter or two readings at once is not a load.
        assert_eq!((a[0].busy(&b), a[0].busy(&a[0])), (0.0, 0.0));
        assert!(parse_cpu("").is_empty());
    }

    #[test]
    fn disks_connections_and_processes() {
        let io = parse_disk_io("   8 0 sda 5 0 100 7 9 0 200 8 0 55 60 0\n   8 1 sda1 5 0 100 7 9 0 200 8 0 55 60\n   7 0 loop0 1\n", |n| n == "sda" || n == "loop0");
        assert_eq!(io, [("sda".to_string(), [51200, 102400, 55])]);
        assert_eq!(parse_connections("sockets: used 9\nTCP: inuse 12 orphan 0 tw 3 alloc 1 mem 1\nUDP: inuse 1\n"), 12);
        assert_eq!(parse_connections("TCP6: inuse 4\n") + parse_connections(""), 4);
        let p = parse_process("42 (a (b) c) S 1 1 1 0 -1 4 0 0 0 0 30 12 0 0 20 0 1 0 99 1000 77 1 1").unwrap();
        assert_eq!(p, Process { name: "a (b) c".into(), ticks: 42, pages: 77 });
        assert_eq!(parse_process("42 (x) S"), None);
    }

    #[test]
    fn memory_with_and_without_available() {
        let m = parse_memory(
            "MemTotal: 1000 kB\nMemFree: 100 kB\nMemAvailable: 600 kB\nBuffers: 50 kB\nCached: 200 kB\nSwapCached: 9 kB\nSwapTotal: 10 kB\nSwapFree: 4 kB\n",
        );
        assert_eq!((m.used, m.cache, m.swap_used), (400 * 1024, 250 * 1024, 6 * 1024));
        assert_eq!(parse_memory("MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 200 kB\n").used, 650 * 1024);
        assert_eq!(parse_memory(""), Memory::default());
    }

    #[test]
    fn network_counts_the_real_card_once() {
        let text =
            "Inter-|   Receive\n face |bytes\n    lo: 9 0 0 0 0 0 0 0 9 0 0 0 0\n  eth0:100 0 1 2 0 0 0 0 40 0 3 4 0\ndocker0: 70 0 0 0 0 0 0 0 30 0 0 0 0\nvenet0: 5 0 0 0 0 0 0 0 6 0 0 0 0\n";
        assert_eq!(parse_network(text, |n| n == "eth0"), [100, 40, 10]);
        assert_eq!(parse_network(text, |_| false), [105, 46, 10]);
    }

    #[test]
    fn mounts_once_per_disk() {
        let text = "proc /proc proc rw 0 0\n/dev/sda1 /var/tmp ext4 rw 0 0\n/dev/sda1 / ext4 rw 0 0\n/dev/loop1 /snap/x squashfs ro 0 0\n/dev/sdb1 /my\\040data xfs rw 0 0\ntmpfs /run tmpfs rw 0 0\n";
        assert_eq!(parse_mounts(text), ["/", "/my data"]);
        assert_eq!(parse_mounts("overlay / overlay rw 0 0\n"), ["/"]);
    }
}
