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
    /// The kernel's own structures, memory that programs share, and writes that are not on the disk yet.
    pub slab: u64,
    pub shared: u64,
    pub dirty: u64,
    /// Promised to programs; more than there is means trouble when they all use it.
    pub committed: u64,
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
    Memory {
        total,
        used,
        cache,
        swap_total,
        swap_used: swap_total.saturating_sub(of("SwapFree")),
        slab: of("Slab"),
        shared: of("Shmem"),
        dirty: of("Dirty") + of("Writeback"),
        committed: of("Committed_AS"),
    }
}

pub struct Card {
    pub name: String,
    /// Bridges, tunnels and containers repeat the traffic of the real card, so they are left out of the sum when
    /// there is a real one; inside a container there is none.
    pub counted: bool,
    /// Bytes received and sent, packets received and sent, packets that failed or were dropped.
    pub now: [u64; 5],
}

pub fn parse_network(text: &str, real: impl Fn(&str) -> bool) -> Vec<Card> {
    let mut cards: Vec<Card> = text
        .lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let v: Vec<u64> = rest.split_whitespace().filter_map(|n| n.parse().ok()).collect();
            let name = name.trim().to_string();
            (v.len() >= 12 && name != "lo").then(|| Card { counted: real(&name), name, now: [v[0], v[8], v[1], v[9], v[2] + v[3] + v[10] + v[11]] })
        })
        .collect();
    if !cards.iter().any(|c| c.counted) {
        for c in &mut cards {
            c.counted = !["docker", "veth", "br-", "virbr", "tun", "tap", "wg", "cni", "flannel"].iter().any(|p| c.name.starts_with(p));
        }
    }
    cards
}

/// Each real disk: bytes read and written, reads and writes, milliseconds they waited, milliseconds it was busy.
pub fn parse_disk_io(text: &str, real: impl Fn(&str) -> bool) -> Vec<(String, [u64; 6])> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let n = |i: usize| f.get(i)?.parse::<u64>().ok();
            // Sectors here are always 512 bytes, whatever the disk uses.
            real(f.get(2)?).then_some(())?;
            Some((f[2].to_string(), [n(5)? * 512, n(9)? * 512, n(3)?, n(7)?, n(6)? + n(10)?, n(12)?]))
        })
        .collect()
}

/// The mount points worth showing and their file systems, `/` first and each disk once.
pub fn parse_mounts(text: &str) -> Vec<(String, String)> {
    let mut found: Vec<(&str, String, &str)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (device, mount, kind) = (f.next()?, f.next()?, f.next()?);
            let disk = device.starts_with("/dev/") && !device.starts_with("/dev/loop") || kind == "zfs" || mount == "/";
            if !disk || ["squashfs", "iso9660", "rootfs"].contains(&kind) {
                return None;
            }
            Some((device, mount.replace("\\040", " "), kind))
        })
        .collect();
    // The service's own sandbox mounts the same disk again under longer paths.
    found.sort_by_key(|(_, mount, _)| mount.len());
    let mut seen = HashSet::new();
    found.into_iter().filter(|(device, ..)| seen.insert(*device)).map(|(_, mount, kind)| (mount, kind.to_string())).take(12).collect()
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub mount: String,
    pub kind: String,
    pub total: u64,
    pub used: u64,
    pub percent: f64,
    /// Percent of the files that fit; a disk can be full of small files with space left.
    pub inodes: f64,
}

fn disk((mount, kind): (String, String)) -> Option<Disk> {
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
    Some(Disk { mount, kind, total: blocks * size, used: used * size, percent, inodes })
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

pub fn network() -> Vec<Card> {
    parse_network(&read("/proc/net/dev"), |name| fs::metadata(format!("/sys/class/net/{name}/device")).is_ok())
}

/// Partitions and mapped volumes repeat their disk; only the disk itself has a device behind it.
pub fn disk_io() -> Vec<(String, [u64; 6])> {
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
    pub threads: u64,
}

pub fn parse_process(stat: &str) -> Option<Process> {
    // A name may hold spaces and brackets, so the last bracket ends it.
    let (name, rest) = stat.split_once('(')?.1.rsplit_once(')')?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some(Process { name: name.to_string(), ticks: n(11)? + n(12)?, pages: n(21)?, threads: n(17)? })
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

/// The number at `place` on the line that begins with this word.
fn word(text: &str, key: &str, place: usize) -> u64 {
    let line = text.lines().find(|l| l.split_whitespace().next() == Some(key));
    line.and_then(|l| l.split_whitespace().nth(place)?.parse().ok()).unwrap_or(0)
}

/// Counters of the whole system that only grow.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Counters {
    pub switches: u64,
    pub interrupts: u64,
    pub forks: u64,
    /// Bytes moved from and to the swap.
    pub swap_in: u64,
    pub swap_out: u64,
    /// Times a program had to wait for a page from the disk.
    pub faults: u64,
    /// Programs the kernel ended because the memory was full.
    pub killed: u64,
    pub opened: u64,
    pub retransmits: u64,
    pub udp: u64,
}

/// `/proc/net/snmp` has a line of names and then a line of values for each protocol.
fn snmp(text: &str, protocol: &str, name: &str) -> u64 {
    let mut lines = text.lines().filter(|l| l.split(':').next() == Some(protocol));
    let place = lines.next().and_then(|l| l.split_whitespace().position(|w| w == name));
    place.and_then(|i| lines.next()?.split_whitespace().nth(i)?.parse().ok()).unwrap_or(0)
}

pub fn parse_counters(stat: &str, vmstat: &str, net: &str, page: u64) -> Counters {
    Counters {
        switches: word(stat, "ctxt", 1),
        interrupts: word(stat, "intr", 1),
        forks: word(stat, "processes", 1),
        swap_in: word(vmstat, "pswpin", 1) * page,
        swap_out: word(vmstat, "pswpout", 1) * page,
        faults: word(vmstat, "pgmajfault", 1),
        killed: word(vmstat, "oom_kill", 1),
        opened: snmp(net, "Tcp", "ActiveOpens") + snmp(net, "Tcp", "PassiveOpens"),
        retransmits: snmp(net, "Tcp", "RetransSegs"),
        udp: snmp(net, "Udp", "InDatagrams") + snmp(net, "Udp", "OutDatagrams"),
    }
}

pub fn counters() -> Counters {
    parse_counters(&read("/proc/stat"), &read("/proc/vmstat"), &read("/proc/net/snmp"), page_size())
}

/// Processes that run or wait for a core, and those that wait for a disk.
pub fn queue() -> [u64; 2] {
    let stat = read("/proc/stat");
    [word(&stat, "procs_running", 1), word(&stat, "procs_blocked", 1)]
}

/// Closed TCP connections that the kernel still remembers. The count covers IPv6 too.
pub fn waiting() -> u64 {
    word(&read("/proc/net/sockstat"), "TCP:", 6)
}

pub fn open_files() -> u64 {
    read("/proc/sys/fs/file-nr").split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// Percent of the last minute in which something had to wait: `some avg10=0.00 avg60=1.25 ...`
pub fn parse_pressure(text: &str) -> f64 {
    let line = text.lines().find(|l| l.starts_with("some"));
    line.and_then(|l| l.split_whitespace().find_map(|w| w.strip_prefix("avg60="))?.parse().ok()).unwrap_or(0.0)
}

/// For the CPU, the memory and the disks. Kernels before 4.20 do not measure it.
pub fn pressure() -> [f64; 3] {
    ["cpu", "memory", "io"].map(|what| parse_pressure(&read(&format!("/proc/pressure/{what}"))))
}

fn inside(dir: &str) -> impl Iterator<Item = std::path::PathBuf> {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
}

fn number(path: impl AsRef<std::path::Path>) -> Option<f64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The hottest part of the processor in degrees, or 0 where there is no sensor, as on most virtual servers.
pub fn temperature() -> f64 {
    let chips = inside("/sys/class/hwmon").filter(|dir| {
        let name = fs::read_to_string(dir.join("name")).unwrap_or_default();
        ["coretemp", "k10temp", "zenpower", "cpu_thermal"].contains(&name.trim())
    });
    let of_cpu = chips.flat_map(|dir| (1..64).filter_map(move |i| number(dir.join(format!("temp{i}_input"))))).fold(0.0, f64::max);
    let zones = || inside("/sys/class/thermal").filter_map(|dir| number(dir.join("temp"))).fold(0.0, f64::max);
    let degrees = if of_cpu > 0.0 { of_cpu } else { zones() } / 1000.0;
    if degrees < 150.0 { degrees } else { 0.0 }
}

/// Average speed of the cores in MHz.
pub fn parse_speed(cpuinfo: &str) -> f64 {
    let speeds = cpuinfo.lines().filter(|l| l.starts_with("cpu MHz")).filter_map(|l| l.split_once(':')?.1.trim().parse::<f64>().ok());
    let (n, sum) = speeds.fold((0, 0.0), |(n, sum), v| (n + 1, sum + v));
    if n == 0 { 0.0 } else { sum / n as f64 }
}

pub fn speed() -> f64 {
    let speed = parse_speed(&read("/proc/cpuinfo"));
    if speed > 0.0 { speed } else { number("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq").unwrap_or(0.0) / 1000.0 }
}

/// Whether the card is connected, and its speed in megabits, 0 when it does not say.
pub fn link(name: &str) -> (bool, u64) {
    let dir = format!("/sys/class/net/{name}");
    // Tunnels say `unknown` while they work.
    (read(&format!("{dir}/operstate")).trim() != "down", number(format!("{dir}/speed")).unwrap_or(0.0).max(0.0) as u64)
}

/// A line of `/proc/net/tcp`: the port it listens on, and whether others can reach it.
pub fn parse_port(line: &str) -> Option<(u16, bool)> {
    let mut f = line.split_whitespace().skip(1);
    let (address, port) = f.next()?.split_once(':')?;
    // 0A is LISTEN. The bytes of each 32 bits are reversed, so 127.0.0.1 is 0100007F.
    (f.nth(1)? == "0A").then_some(())?;
    let mapped = address.len() == 8 || address.starts_with("0000000000000000FFFF0000");
    let local = mapped && address.ends_with("7F") || address == "00000000000000000000000001000000";
    Some((u16::from_str_radix(port, 16).ok()?, !local))
}

/// Ports with a program behind them. The kernel lists them before the connections, which can be many thousands.
pub fn ports() -> Vec<(u16, bool)> {
    let mut found = std::collections::BTreeMap::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(file) = fs::File::open(path) else { continue };
        for (port, open) in std::io::BufRead::lines(std::io::BufReader::new(file)).skip(1).map_while(|l| parse_port(&l.ok()?)) {
            *found.entry(port).or_insert(false) |= open;
        }
    }
    found.into_iter().take(100).collect()
}

/// A service of systemd or a container.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub name: String,
    /// Microseconds of CPU time.
    pub cpu: u64,
    pub memory: u64,
}

/// `nginx.service` is nginx, and `docker-<64 characters>.scope` is docker with the short id that `docker ps` shows.
pub fn unit_name(dir: &str) -> Option<String> {
    if let Some(name) = dir.strip_suffix(".service") {
        return Some(name.replace("\\x2d", "-"));
    }
    let (kind, id) = dir.strip_suffix(".scope")?.split_once('-')?;
    Some(format!("{kind} {}", id.get(..12)?))
}

/// From control groups version 2; older systems have none.
pub fn units() -> Vec<Unit> {
    inside("/sys/fs/cgroup/system.slice")
        .filter_map(|dir| {
            let name = unit_name(dir.file_name()?.to_str()?)?;
            let memory = number(dir.join("memory.current"))? as u64;
            // Files that the kernel would drop at once are not the service's need; `docker stats` leaves them out too.
            let idle = word(&fs::read_to_string(dir.join("memory.stat")).unwrap_or_default(), "inactive_file", 1);
            let cpu = word(&fs::read_to_string(dir.join("cpu.stat")).unwrap_or_default(), "usage_usec", 1);
            Some(Unit { name, cpu, memory: memory.saturating_sub(idle) })
        })
        .collect()
}

/// Debian and Ubuntu leave this file when an update needs a restart.
pub fn needs_restart() -> bool {
    fs::metadata("/run/reboot-required").is_ok()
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
        assert_eq!(io, [("sda".to_string(), [51200, 102400, 5, 9, 15, 55])]);
        assert_eq!(parse_connections("sockets: used 9\nTCP: inuse 12 orphan 0 tw 3 alloc 1 mem 1\nUDP: inuse 1\n"), 12);
        assert_eq!(parse_connections("TCP6: inuse 4\n") + parse_connections(""), 4);
        let p = parse_process("42 (a (b) c) S 1 1 1 0 -1 4 0 0 0 0 30 12 0 0 20 0 1 0 99 1000 77 1 1").unwrap();
        assert_eq!(p, Process { name: "a (b) c".into(), ticks: 42, pages: 77, threads: 1 });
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
        let counted = |real: &str| parse_network(text, |n| n == real).into_iter().filter(|c| c.counted).map(|c| (c.name, c.now)).collect::<Vec<_>>();
        assert_eq!(counted("eth0"), [("eth0".to_string(), [100, 40, 0, 0, 10])]);
        assert_eq!(counted("none").iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["eth0", "venet0"]);
        assert_eq!(parse_network(text, |_| false).len(), 3);
    }

    #[test]
    fn mounts_once_per_disk() {
        let text = "proc /proc proc rw 0 0\n/dev/sda1 /var/tmp ext4 rw 0 0\n/dev/sda1 / ext4 rw 0 0\n/dev/loop1 /snap/x squashfs ro 0 0\n/dev/sdb1 /my\\040data xfs rw 0 0\ntmpfs /run tmpfs rw 0 0\n";
        assert_eq!(parse_mounts(text), [("/", "ext4"), ("/my data", "xfs")].map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(parse_mounts("overlay / overlay rw 0 0\n"), [("/".to_string(), "overlay".to_string())]);
    }

    #[test]
    fn counters_pressure_and_speed() {
        let c = parse_counters(
            "cpu 1\nintr 900 1 2\nctxt 800\nprocesses 70\nprocs_running 2\n",
            "pswpin 1\npswpout 2\npgmajfault 3\noom_kill 4\n",
            "Ip: A\nIp: 1\nTcp: ActiveOpens PassiveOpens RetransSegs\nTcp: 5 6 7\nUdp: InDatagrams NoPorts OutDatagrams\nUdp: 8 1 9\nUdpLite: InDatagrams\nUdpLite: 99\n",
            4096,
        );
        let expected = Counters { switches: 800, interrupts: 900, forks: 70, swap_in: 4096, swap_out: 8192, faults: 3, killed: 4, opened: 11, retransmits: 7, udp: 17 };
        assert_eq!(c, expected);
        assert_eq!(parse_counters("", "", "", 4096), Counters::default());
        assert_eq!(parse_pressure("some avg10=0.10 avg60=1.25 avg300=0 total=9\nfull avg10=0 avg60=9 avg300=0 total=0\n"), 1.25);
        assert_eq!((parse_pressure(""), parse_speed("cpu MHz\t\t: 2000.0\nx\ncpu MHz : 3000\n"), parse_speed("")), (0.0, 2500.0, 0.0));
    }

    #[test]
    fn ports_and_units() {
        let line = |address: &str, state: &str| format!("   0: {address} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000 0 0 1 1");
        assert_eq!(parse_port(&line("00000000:0050", "0A")), Some((80, true)));
        assert_eq!(parse_port(&line("0100007F:1F90", "0A")), Some((8080, false)));
        assert_eq!(parse_port(&line("00000000000000000000000001000000:0050", "0A")), Some((80, false)));
        assert_eq!(parse_port(&line("0000000000000000FFFF00000100007F:0050", "0A")), Some((80, false)));
        assert_eq!(parse_port(&line("00000000000000000000000000000000:0050", "0A")), Some((80, true)));
        assert_eq!((parse_port(&line("00000000:0050", "01")), parse_port("")), (None, None));
        assert_eq!(unit_name("nginx.service").as_deref(), Some("nginx"));
        assert_eq!(unit_name("docker-0123456789abcdef.scope").as_deref(), Some("docker 0123456789ab"));
        assert_eq!((unit_name("system-getty.slice"), unit_name("x.scope")), (None, None));
    }
}
