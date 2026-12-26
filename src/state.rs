//! What is remembered between readings, and the report made from it.
use crate::checks::Checks;
use crate::metrics::{self, Card, Counters, Cpu, Disk, Memory, Unit};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::time::{Duration, Instant};

/// Two hours: what a longer outage of the connection loses is the oldest part.
const KEEP: usize = 120;
/// Readings in a row that decide about a limit, so one short peak is not an alert.
const STEADY: usize = 3;
const NAMES: [&str; 3] = ["cpu", "mem", "disk"];

/// What one minute holds, in the order of COLUMNS in MonitorFlare's src/shared/node-metrics.ts.
pub const COLUMNS: usize = 50;
const CPU: usize = 0;
const MEMORY: usize = 6;
const DISK: usize = 18;

#[derive(Clone, Debug)]
pub struct Point {
    pub minute: u64,
    pub values: [f64; COLUMNS],
}

/// How things are now, without history.
#[derive(Default)]
pub struct Snapshot {
    pub memory: Memory,
    pub disks: Vec<Disk>,
    /// Percent of each core.
    pub cores: Vec<f64>,
    /// Name, how many of them, percent of the whole CPU, bytes, threads.
    pub processes: Vec<(String, u32, f64, u64, u64)>,
    /// Name, percent of the whole CPU, bytes.
    pub units: Vec<(String, f64, u64)>,
    /// Each disk: bytes read and written, reads and writes a second, milliseconds each took, percent busy.
    pub io: Vec<(String, [f64; 6])>,
    /// Each card: bytes and packets in and out a second, failed packets, and the bytes since the start.
    pub cards: Vec<(String, [f64; 7])>,
}

/// What the panel decides. A limit of 0 is off; a port of 0 means the server sends its numbers itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub interval: u64,
    pub limits: [f64; 3],
    pub port: u16,
}

impl Default for Plan {
    fn default() -> Self {
        Plan {
            interval: 5,
            limits: [0.0; 3],
            port: 0,
        }
    }
}

impl Plan {
    /// `<minutes> <cpu> <mem> <disk> <port>`
    pub fn parse(text: &str) -> Option<Plan> {
        let v: Vec<f64> = text.split_whitespace().map(|n| n.parse().ok()).collect::<Option<_>>()?;
        let [interval, cpu, mem, disk, port] = v[..] else { return None };
        let limits = [cpu, mem, disk];
        if !(1.0..=60.0).contains(&interval) || !(0.0..=65535.0).contains(&port) || limits.iter().any(|l| !(0.0..=100.0).contains(l)) {
            return None;
        }
        Some(Plan {
            interval: interval as u64,
            limits,
            port: port as u16,
        })
    }
}

/// Over the limit after STEADY readings over it, and normal again after as many under it.
fn over(values: impl Iterator<Item = f64> + Clone, limit: f64, was: bool) -> bool {
    if limit <= 0.0 {
        return false;
    }
    if was {
        values.clone().any(|v| v >= limit)
    } else {
        values.clone().all(|v| v >= limit)
    }
}

#[derive(Default)]
pub struct State {
    pub points: VecDeque<Point>,
    pub plan: Plan,
    /// Unknown until there are enough readings, so a restart neither clears an alert nor repeats it.
    pub hot: Option<[bool; 3]>,
    /// When the panel last asked for the numbers, in minutes.
    pub asked: u64,
    pub checks: Checks,
    now: Snapshot,
}

impl State {
    pub fn add(&mut self, point: Point, now: Snapshot) {
        self.now = now;
        self.points.push_back(point);
        while self.points.len() > KEEP {
            self.points.pop_front();
        }
        self.judge();
    }

    pub fn refresh(&mut self) {
        self.now = Snapshot { memory: metrics::memory(), disks: metrics::disks(), ..Default::default() };
    }

    fn judge(&mut self) {
        if self.points.len() < STEADY {
            return;
        }
        let was = self.hot.unwrap_or_default();
        let last = self.points.iter().rev().take(STEADY);
        let limits = self.plan.limits;
        self.hot = Some([
            over(last.clone().map(|p| p.values[CPU]), limits[0], was[0]),
            over(last.clone().map(|p| p.values[MEMORY]), limits[1], was[1]),
            over(last.map(|p| p.values[DISK]), limits[2], was[2]),
        ]);
    }

    /// The JSON the panel reads: the server, and the minutes after `after`.
    pub fn report(&self, host: &Host, now: u64, after: u64) -> String {
        let mut out = String::with_capacity(1024);
        let _ = write!(
            out,
            r#"{{"v":"{}","now":{now},"host":{},"os":{},"kernel":{},"cpu":{},"arch":"{}","cores":{},"up":{},"mem":{},"swap":{},"disks":["#,
            env!("CARGO_PKG_VERSION"),
            quote(&host.name),
            quote(&host.os),
            quote(&host.kernel),
            quote(&host.cpu),
            std::env::consts::ARCH,
            host.cores,
            metrics::uptime(),
            self.now.memory.total,
            self.now.memory.swap_total,
        );
        list(&mut out, &self.now.disks, |out, d| {
            let _ = write!(out, "[{},{},{},{},{}]", quote(&d.mount), d.total, d.used, short(d.inodes), quote(&d.kind));
        });
        out.push_str(r#"],"busy":["#);
        list(&mut out, &self.now.cores, |out, c| out.push_str(&short(*c)));
        out.push_str(r#"],"top":["#);
        list(&mut out, &self.now.processes, |out, (name, count, cpu, bytes, threads)| {
            let _ = write!(out, "[{},{count},{},{bytes},{threads}]", quote(name), short(*cpu));
        });
        out.push_str(r#"],"units":["#);
        list(&mut out, &self.now.units, |out, (name, cpu, bytes)| {
            let _ = write!(out, "[{},{},{bytes}]", quote(name), short(*cpu));
        });
        out.push_str(r#"],"io":["#);
        list(&mut out, &self.now.io, |out, (name, values)| {
            let _ = write!(out, "[{},{}]", quote(name), values.map(short).join(","));
        });
        out.push_str(r#"],"cards":["#);
        list(&mut out, &self.now.cards, |out, (name, values)| {
            let (up, speed) = metrics::link(name);
            let _ = write!(out, "[{},{},{speed},{}]", quote(name), up as u8, values.map(short).join(","));
        });
        out.push_str(r#"],"ports":["#);
        list(&mut out, metrics::ports(), |out, (port, open)| {
            let _ = write!(out, "[{port},{}]", open as u8);
        });
        let _ = write!(out, r#"],"restart":{}"#, metrics::needs_restart());
        out.push_str(r#","hot":"#);
        match self.hot {
            None => out.push_str("null"),
            Some(hot) => {
                let names: Vec<String> = NAMES.iter().zip(hot).filter(|(_, on)| *on).map(|(n, _)| format!("\"{n}\"")).collect();
                let _ = write!(out, "[{}]", names.join(","));
            }
        }
        out.push_str(r#","p":["#);
        list(&mut out, self.points.iter().filter(|p| p.minute > after), |out, p| {
            let _ = write!(out, "[{}", p.minute);
            for v in p.values {
                out.push(',');
                out.push_str(&short(v));
            }
            out.push(']');
        });
        out.push(']');
        self.checks.write(&mut out);
        out.push('}');
        out
    }
}

fn list<T>(out: &mut String, items: impl IntoIterator<Item = T>, mut write: impl FnMut(&mut String, T)) {
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write(out, item);
    }
}

/// Two digits after the point at most, and none that say nothing.
fn short(v: f64) -> String {
    if v >= 100.0 {
        return format!("{v:.0}");
    }
    let text = format!("{v:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub struct Host {
    pub name: String,
    pub os: String,
    pub kernel: String,
    pub cpu: String,
    pub cores: usize,
}

impl Host {
    pub fn read() -> Host {
        let field = |text: &str, key: &str, sep: char| {
            text.lines()
                .find_map(|l| {
                    l.split_once(sep)
                        .filter(|(k, _)| k.trim() == key)
                        .map(|(_, v)| v.trim().trim_matches('"').to_string())
                })
                .unwrap_or_default()
        };
        let line = |path| metrics::read(path).trim().to_string();
        Host {
            name: line("/proc/sys/kernel/hostname"),
            os: field(&metrics::read("/etc/os-release"), "PRETTY_NAME", '='),
            kernel: line("/proc/sys/kernel/osrelease"),
            cpu: field(&metrics::read("/proc/cpuinfo"), "model name", ':'),
            cores: metrics::read("/proc/stat").lines().filter(|l| l.starts_with("cpu") && !l.starts_with("cpu ")).count(),
        }
    }
}

struct Reading {
    cpu: Vec<Cpu>,
    net: Vec<Card>,
    io: Vec<(String, [u64; 6])>,
    units: Vec<Unit>,
    counters: Counters,
    processes: HashMap<u32, u64>,
    at: Instant,
}

/// Turns the counters into one point a minute.
pub struct Meter {
    start: Reading,
    last: Cpu,
    max: f64,
}

/// Readings of a few seconds, only while someone has this server's page open. They do not touch the minutes.
#[derive(Default)]
pub struct Live {
    meter: Option<Meter>,
    report: String,
}

impl Live {
    pub fn report(&mut self, host: &Host) -> String {
        let age = self.meter.as_ref().map(|m| m.start.at.elapsed());
        // Two open pages share a reading instead of cutting each other's stretch short.
        if age.is_some_and(|a| a < Duration::from_millis(800)) && !self.report.is_empty() {
            return self.report.clone();
        }
        if age.is_none_or(|a| a > Duration::from_secs(30)) {
            self.meter = Some(Meter::new());
            std::thread::sleep(Duration::from_millis(1100));
        }
        let meter = self.meter.get_or_insert_with(Meter::new);
        let time = crate::now();
        let (point, now) = meter.finish(time / 60);
        self.report = State { points: [point].into(), now, ..Default::default() }.report(host, time, 0);
        self.report.clone()
    }
}

/// The ones that use the most CPU, and the ones that use the most memory. Processes of one name are added up.
fn top(processes: HashMap<u32, metrics::Process>, before: &HashMap<u32, u64>, total: u64) -> Vec<(String, u32, f64, u64, u64)> {
    let page = metrics::page_size();
    let mut sums: HashMap<String, (u32, u64, u64, u64)> = HashMap::new();
    for (pid, p) in processes {
        let sum = sums.entry(p.name).or_default();
        *sum = (sum.0 + 1, sum.1 + p.ticks.saturating_sub(before.get(&pid).copied().unwrap_or(0)), sum.2 + p.pages * page, sum.3 + p.threads);
    }
    let all = sums.into_iter().map(|(name, (count, ticks, bytes, threads))| (name, count, ticks as f64 * 100.0 / total.max(1) as f64, bytes, threads)).collect();
    busiest(all, 10, |p: &(String, u32, f64, u64, u64)| p.2, |p| p.3)
}

/// The `n` that use the most memory and the `n` that use the most CPU, the busiest first.
fn busiest<T>(mut all: Vec<T>, n: usize, cpu: impl Fn(&T) -> f64, bytes: impl Fn(&T) -> u64) -> Vec<T> {
    all.sort_by_key(|p| std::cmp::Reverse(bytes(p)));
    let mut best: Vec<_> = all.drain(..all.len().min(n)).collect();
    all.sort_by(|a, b| cpu(b).total_cmp(&cpu(a)));
    best.extend(all.into_iter().take(n).filter(|p| cpu(p) >= 0.05));
    best.sort_by(|a, b| cpu(b).total_cmp(&cpu(a)).then(bytes(b).cmp(&bytes(a))));
    best
}

impl Meter {
    pub fn new() -> Meter {
        let cpu = metrics::cpu();
        let processes = metrics::processes().into_iter().map(|(pid, p)| (pid, p.ticks)).collect();
        Meter { last: cpu[0], start: Reading { cpu, net: metrics::network(), io: metrics::disk_io(), units: metrics::units(), counters: metrics::counters(), processes, at: Instant::now() }, max: 0.0 }
    }

    pub fn sample(&mut self) {
        let cpu = metrics::cpu()[0];
        self.max = self.max.max(cpu.busy(&self.last));
        self.last = cpu;
    }

    pub fn finish(&mut self, minute: u64) -> (Point, Snapshot) {
        self.sample();
        let old = &self.start;
        let (cpu, net, io, processes) = (metrics::cpu(), metrics::network(), metrics::disk_io(), metrics::processes());
        let (memory, disks, units, counters) = (metrics::memory(), metrics::disks(), metrics::units(), metrics::counters());
        let seconds = old.at.elapsed().as_secs_f64().max(1.0);
        let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / seconds;
        let part = |used: u64, total: u64| if total == 0 { 0.0 } else { used as f64 * 100.0 / total as f64 };

        let average = cpu[0].busy(&old.cpu[0]);
        let [user, system, wait, steal] = cpu[0].split(&old.cpu[0]);
        let [load1, load5, load15] = metrics::load();
        // What was just added has no earlier reading, and its counters are not this minute's work.
        let io_now: Vec<(String, [f64; 6])> = io
            .iter()
            .filter_map(|(name, now)| {
                let (_, before) = old.io.iter().find(|(n, _)| n == name)?;
                let [read, written, reads, writes, waited, busy] = std::array::from_fn(|i| rate(now[i], before[i]));
                Some((name.clone(), [read, written, reads, writes, if reads + writes > 0.0 { waited / (reads + writes) } else { 0.0 }, (busy / 10.0).min(100.0)]))
            })
            .collect();
        let disk = |i: usize| io_now.iter().map(|(_, v)| v[i]).sum::<f64>();
        let slowest = |i: usize| io_now.iter().map(|(_, v)| v[i]).fold(0.0, f64::max);
        let mut sums = [0.0; 5];
        let mut cards = Vec::new();
        for card in &net {
            let Some(before) = old.net.iter().find(|c| c.name == card.name) else { continue };
            let [received, sent, packets_in, packets_out, _] = std::array::from_fn(|i| rate(card.now[i], before.now[i]));
            let failed = card.now[4].saturating_sub(before.now[4]) as f64;
            if card.counted {
                for (sum, v) in sums.iter_mut().zip([received, sent, packets_in, packets_out, failed]) {
                    *sum += v;
                }
            }
            // Each container has a card of its own; a server with a hundred of them would fill the report.
            if !card.name.starts_with("veth") && cards.len() < 16 {
                cards.push((card.name.clone(), [received, sent, packets_in, packets_out, failed, card.now[0] as f64, card.now[1] as f64]));
            }
        }
        let count = |of: fn(&Counters) -> u64| rate(of(&counters), of(&old.counters));
        let threads: u64 = processes.values().map(|p| p.threads).sum();
        let core_time = seconds * 1e6 * (cpu.len() - 1).max(1) as f64;
        let units_now = units
            .iter()
            .map(|u| {
                let before = old.units.iter().find(|b| b.name == u.name).map_or(u.cpu, |b| b.cpu);
                (u.name.clone(), (u.cpu.saturating_sub(before) as f64 * 100.0 / core_time).min(100.0), u.memory)
            })
            .collect();
        let [cpu_pressure, memory_pressure, disk_pressure] = metrics::pressure();
        let [running, blocked] = metrics::queue();
        let ticks = processes.iter().map(|(pid, p)| (*pid, p.ticks)).collect();
        let total = cpu[0].total().saturating_sub(old.cpu[0].total());
        let values = [
            average, self.max.max(average), user, system, wait, steal,
            part(memory.used, memory.total), part(memory.cache, memory.total), part(memory.swap_used, memory.swap_total),
            load1, load5, load15,
            sums[0], sums[1], sums[4],
            disk(0), disk(1), slowest(5),
            disks.iter().map(|d| d.percent).fold(0.0, f64::max),
            metrics::connections() as f64, processes.len() as f64,
            sums[2], sums[3], disk(2), disk(3), slowest(4),
            count(|c| c.switches), count(|c| c.interrupts), count(|c| c.forks),
            count(|c| c.swap_in), count(|c| c.swap_out), count(|c| c.faults), counters.killed.saturating_sub(old.counters.killed) as f64,
            count(|c| c.opened), count(|c| c.retransmits), metrics::waiting() as f64, count(|c| c.udp),
            running as f64, blocked as f64, threads as f64, metrics::open_files() as f64,
            part(memory.slab, memory.total), part(memory.shared, memory.total), memory.dirty as f64, part(memory.committed, memory.total + memory.swap_total),
            cpu_pressure, memory_pressure, disk_pressure, metrics::temperature(), metrics::speed(),
        ];
        let cores = cpu.iter().skip(1).zip(old.cpu.iter().skip(1)).take(256).map(|(now, before)| now.busy(before)).collect();
        let now = Snapshot { memory, disks, cores, processes: top(processes, &old.processes, total), units: busiest(units_now, 12, |u: &(String, f64, u64)| u.1, |u| u.2), io: io_now, cards };
        *self = Meter { last: cpu[0], start: Reading { cpu, net, io, units, counters, processes: ticks, at: Instant::now() }, max: 0.0 };
        (Point { minute, values }, now)
    }
}

pub fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars().take(120) {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(minute: u64, cpu: f64) -> Point {
        let mut values = [0.0; COLUMNS];
        (values[CPU], values[DISK]) = (cpu, 95.0);
        Point { minute, values }
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!([0.0, 0.004, 10.0, 99.999, 1.5, 0.25, 123456.7].map(short), ["0", "0", "10", "100", "1.5", "0.25", "123457"]);
    }

    #[test]
    fn processes_of_one_name_are_one() {
        let p = |name: &str, ticks, pages| metrics::Process { name: name.into(), ticks, pages, threads: 3 };
        let now = HashMap::from([(1, p("nginx", 30, 1)), (2, p("nginx", 5, 1)), (3, p("db", 100, 50))]);
        let page = metrics::page_size();
        assert_eq!(top(now, &HashMap::from([(1, 10), (3, 100)]), 100), [("nginx".into(), 2, 25.0, 2 * page, 6), ("db".into(), 1, 0.0, 50 * page, 3)]);
    }

    #[test]
    fn measures_this_machine() {
        let mut meter = Meter::new();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (point, now) = meter.finish(7);
        assert!(point.values.iter().all(|v| v.is_finite() && *v >= 0.0), "{point:?}");
        assert!(point.values[MEMORY] > 0.0 && point.values[DISK] > 0.0 && point.values[20] > 0.0, "{point:?}");
        assert!(!now.cores.is_empty() && !now.processes.is_empty());
    }

    #[test]
    fn a_live_reading_is_one_point_and_is_shared() {
        let mut live = Live::default();
        let first = live.report(&Host::read());
        assert_eq!(first.split("\"p\":[[").nth(1).unwrap().split(',').count(), COLUMNS + 1, "{first}");
        assert_eq!(live.report(&Host::read()), first);
    }

    #[test]
    fn a_limit_needs_three_readings_each_way() {
        let mut s = State {
            plan: Plan::parse("5 90 0 0 0").unwrap(),
            ..Default::default()
        };
        let mut feed = |cpu| {
            let n = s.points.len() as u64;
            s.add(point(n, cpu), Snapshot::default());
            s.hot.map(|h| h[0])
        };
        let got: Vec<_> = [99.0, 99.0, 50.0, 99.0, 90.0, 99.0, 10.0, 95.0, 10.0, 10.0, 10.0].map(&mut feed).to_vec();
        let (no, yes) = (Some(false), Some(true));
        assert_eq!(got, [None, None, no, no, no, yes, yes, yes, yes, yes, no]);
        // The disk is at 95 but its limit is off.
        assert_eq!(s.hot.unwrap()[2], false);
    }

    #[test]
    fn report_holds_only_what_is_new_and_is_safe_json() {
        let mut s = State::default();
        for n in 0..200 {
            let disks = vec![Disk { mount: "/a \"b\"\n".into(), kind: "xfs".into(), total: 9, used: 3, percent: 33.0, inodes: 1.5 }];
            s.add(point(n, 1.0), Snapshot { disks, cores: vec![5.0, 6.25], processes: vec![("x".into(), 2, 0.5, 8, 4)], units: vec![("web".into(), 1.5, 9)], io: vec![("sda".into(), [1.0; 6])], ..Default::default() });
        }
        assert_eq!((s.points.len(), s.points[0].minute), (KEEP, 80));
        let host = Host {
            name: "web\\1".into(),
            os: "Debian".into(),
            kernel: "6".into(),
            cpu: "x".into(),
            cores: 2,
        };
        let json = s.report(&host, 12000, 198);
        assert!(json.contains(r#""host":"web\\1""#) && json.contains(r#"["/a \"b\"\u000a",9,3,1.5,"xfs"]],"busy":[5,6.25],"top":[["x",2,0.5,8,4]],"units":[["web",1.5,9]],"io":[["sda",1,1,1,1,1,1]],"cards":[],"ports":["#), "{json}");
        assert!(json.contains(r#","hot":[],"p":[[199,1,0,"#) && json.ends_with(",0]]}"), "{json}");
        assert_eq!(json.rsplit('[').next().unwrap().split(',').count(), COLUMNS + 1);
    }

    #[test]
    fn plans() {
        assert_eq!(
            Plan::parse("1 90 85.5 0 9797\n"),
            Some(Plan {
                interval: 1,
                limits: [90.0, 85.5, 0.0],
                port: 9797
            })
        );
        for bad in [
            "",
            "5",
            "0 1 1 1 0",
            "5 101 1 1 0",
            "5 1 1 1 70000",
            "5 a 1 1 0",
            "5 1 1 1 0 9",
            "<html>",
            "NaN 1 1 1 0",
            "5 NaN 1 1 0",
        ] {
            assert_eq!(Plan::parse(bad), None, "{bad}");
        }
    }
}
