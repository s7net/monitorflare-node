//! What is remembered between readings, and the report made from it.
use crate::metrics::{self, Cpu, Disk, Memory};
use std::collections::VecDeque;
use std::fmt::Write;

/// Two hours: what a longer outage of the connection loses is the oldest part.
const KEEP: usize = 120;
/// Readings in a row that decide about a limit, so one short peak is not an alert.
const STEADY: usize = 3;
const NAMES: [&str; 3] = ["cpu", "mem", "disk"];

/// One minute.
#[derive(Clone, Debug)]
pub struct Point {
    pub minute: u64,
    pub cpu: f64,
    pub cpu_max: f64,
    pub mem: f64,
    pub swap: f64,
    pub load: f64,
    pub rx: u64,
    pub tx: u64,
    pub disk: f64,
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
    memory: Memory,
    disks: Vec<Disk>,
}

impl State {
    pub fn add(&mut self, point: Point, memory: Memory, disks: Vec<Disk>) {
        self.memory = memory;
        self.disks = disks;
        self.points.push_back(point);
        while self.points.len() > KEEP {
            self.points.pop_front();
        }
        self.judge();
    }

    pub fn refresh(&mut self) {
        self.memory = metrics::memory();
        self.disks = metrics::disks();
    }

    fn judge(&mut self) {
        if self.points.len() < STEADY {
            return;
        }
        let was = self.hot.unwrap_or_default();
        let last = self.points.iter().rev().take(STEADY);
        let limits = self.plan.limits;
        self.hot = Some([
            over(last.clone().map(|p| p.cpu), limits[0], was[0]),
            over(last.clone().map(|p| p.mem), limits[1], was[1]),
            over(last.map(|p| p.disk), limits[2], was[2]),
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
            self.memory.total,
            self.memory.swap_total,
        );
        for (i, d) in self.disks.iter().enumerate() {
            let _ = write!(out, "{}[{},{},{}]", if i > 0 { "," } else { "" }, quote(&d.mount), d.total, d.used);
        }
        out.push_str(r#"],"hot":"#);
        match self.hot {
            None => out.push_str("null"),
            Some(hot) => {
                let names: Vec<String> = NAMES.iter().zip(hot).filter(|(_, on)| *on).map(|(n, _)| format!("\"{n}\"")).collect();
                let _ = write!(out, "[{}]", names.join(","));
            }
        }
        out.push_str(r#","p":["#);
        for (i, p) in self.points.iter().filter(|p| p.minute > after).enumerate() {
            let _ = write!(
                out,
                "{}[{},{:.1},{:.1},{:.1},{:.1},{:.2},{},{},{:.1}]",
                if i > 0 { "," } else { "" },
                p.minute,
                p.cpu,
                p.cpu_max,
                p.mem,
                p.swap,
                p.load,
                p.rx,
                p.tx,
                p.disk
            );
        }
        out.push_str("]}");
        out
    }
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

/// The minutes between two readings of the counters.
pub struct Meter {
    start: (Cpu, (u64, u64), std::time::Instant),
    last: Cpu,
    max: f64,
}

impl Meter {
    pub fn new() -> Meter {
        let cpu = metrics::cpu();
        Meter {
            start: (cpu, metrics::network(), std::time::Instant::now()),
            last: cpu,
            max: 0.0,
        }
    }

    pub fn sample(&mut self) {
        let cpu = metrics::cpu();
        self.max = self.max.max(cpu.since(&self.last));
        self.last = cpu;
    }

    pub fn finish(&mut self, minute: u64, memory: &Memory, disks: &[Disk]) -> Point {
        self.sample();
        let (cpu, (rx0, tx0), at) = self.start;
        let net = metrics::network();
        let seconds = at.elapsed().as_secs().max(1);
        let part = |used: u64, total: u64| if total == 0 { 0.0 } else { used as f64 * 100.0 / total as f64 };
        let average = self.last.since(&cpu);
        let point = Point {
            minute,
            cpu: average,
            cpu_max: self.max.max(average),
            mem: part(memory.used, memory.total),
            swap: part(memory.swap_used, memory.swap_total),
            load: metrics::load(),
            rx: net.0.saturating_sub(rx0) / seconds,
            tx: net.1.saturating_sub(tx0) / seconds,
            disk: disks.iter().map(|d| d.percent).fold(0.0, f64::max),
        };
        *self = Meter {
            start: (self.last, net, std::time::Instant::now()),
            last: self.last,
            max: 0.0,
        };
        point
    }
}

fn quote(text: &str) -> String {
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
        Point {
            minute,
            cpu,
            cpu_max: cpu,
            mem: 10.0,
            swap: 0.0,
            load: 0.5,
            rx: 1,
            tx: 2,
            disk: 95.0,
        }
    }

    #[test]
    fn a_limit_needs_three_readings_each_way() {
        let mut s = State {
            plan: Plan::parse("5 90 0 0 0").unwrap(),
            ..Default::default()
        };
        let mut feed = |cpu| {
            let n = s.points.len() as u64;
            s.add(point(n, cpu), Memory::default(), vec![]);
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
            s.add(
                point(n, 1.0),
                Memory { total: 8, ..Default::default() },
                vec![Disk {
                    mount: "/a \"b\"\n".into(),
                    total: 9,
                    used: 3,
                    percent: 33.0,
                }],
            );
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
        assert!(json.contains(r#""host":"web\\1""#) && json.contains(r#"["/a \"b\"\u000a",9,3]"#), "{json}");
        assert!(json.ends_with(r#""hot":[],"p":[[199,1.0,1.0,10.0,0.0,0.50,1,2,95.0]]}"#), "{json}");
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
