//! MonitorFlare node: a reading every 10 seconds, one point a minute, and one small request every few minutes.
//! It only reports. Nothing that comes back can run a command here.
mod metrics;
mod pull;
mod state;

use state::{Host, Meter, Plan, State};
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SAMPLE: u64 = 10;
/// The server was removed in the panel. The service file does not restart after this one.
const REMOVED: i32 = 77;

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

enum Refusal {
    Removed,
    Other(String),
}

struct Panel {
    agent: ureq::Agent,
    url: String,
    token: String,
}

impl Panel {
    fn from_env() -> Result<Panel, String> {
        let var = |name: &str| {
            std::env::var(name)
                .map(|v| v.trim().to_string())
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or(format!("{name} is not set"))
        };
        let url = var("MF_URL")?.trim_end_matches('/').to_string();
        // The token goes with every report, so it never travels unencrypted, except to this machine in tests.
        if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1:") {
            return Err("MF_URL must start with https://".into());
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .user_agent(concat!("monitorflare-node/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Panel {
            agent,
            url: format!("{url}/api/node/report"),
            token: var("MF_TOKEN")?,
        })
    }

    fn send(&self, report: String) -> Result<Plan, Refusal> {
        let sent = self
            .agent
            .post(&self.url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(report.as_bytes());
        match sent {
            Ok(mut answer) => {
                let text = answer.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
                Plan::parse(&text).ok_or_else(|| Refusal::Other("the address answered, but not as MonitorFlare".into()))
            }
            Err(ureq::Error::StatusCode(410)) => Err(Refusal::Removed),
            Err(ureq::Error::StatusCode(401)) => Err(Refusal::Other("the token is not valid any more; copy a new install command from the panel".into())),
            Err(e) => Err(Refusal::Other(e.to_string())),
        }
    }
}

/// Which minute of the interval is this server's, so many servers do not all report at once.
fn turn(token: &str) -> u64 {
    token.bytes().fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let panel = Panel::from_env().unwrap_or_else(|e| {
        eprintln!("{e}");
        exit(1)
    });
    let host = Arc::new(Host::read());
    let mut first = State::default();
    first.refresh();

    // For the installer: says hello to the panel and prints the port it wants open, or 0.
    if std::env::args().nth(1).as_deref() == Some("--check") {
        match panel.send(first.report(&host, now(), 0)) {
            Ok(plan) => println!("{}", plan.port),
            Err(Refusal::Removed) => {
                eprintln!("this server was removed from the panel");
                exit(REMOVED)
            }
            Err(Refusal::Other(e)) => {
                eprintln!("could not reach {}: {e}", panel.url);
                exit(1)
            }
        }
        return;
    }

    let secret = panel.token.rsplit('.').next().unwrap_or_default().to_string();
    let state = Arc::new(Mutex::new(first));
    let mut listening = 0u16;
    let mut meter = Meter::new();
    let mut minute = now() / 60;
    let mut minutes = 0u64;
    let mut sent = 0u64;
    let mut told = None;
    let mut fails = 0u64;
    let mut say_hello = true;

    loop {
        let time = now();
        let ended = time / 60 != minute;
        if ended {
            let (point, snapshot) = meter.finish(minute);
            state.lock().unwrap().add(point, snapshot);
            minute = time / 60;
            minutes += 1;
        } else {
            meter.sample();
        }

        let (report, plan, hot, newest) = {
            let s = state.lock().unwrap();
            let due = if fails > 0 {
                // Every minute at first, then every five.
                ended && (fails < 5 || minutes % 5 == 0)
            } else {
                // A server that nobody asks, for example because its port is closed, reports by itself meanwhile.
                let asked = s.plan.port > 0 && s.asked + 15 > minute;
                let every = if asked { 60 } else { s.plan.interval };
                // The first minutes go out at once, so the panel shows a new server without waiting.
                ended && (minutes <= 3 || (minute + turn(&panel.token)) % every == 0 || s.hot != told && s.hot.is_some())
            };
            let newest = s.points.back().map_or(0, |p| p.minute);
            ((say_hello || due).then(|| s.report(&host, time, sent)), s.plan, s.hot, newest)
        };
        if let Some(report) = report {
            say_hello = false;
            match panel.send(report) {
                Ok(next) => {
                    if fails > 0 {
                        eprintln!("connected again");
                    }
                    (fails, sent, told) = (0, newest, hot);
                    if next.port != listening {
                        if listening != 0 {
                            // systemd starts it again, and it comes up with the new port or none.
                            eprintln!("the panel changed how it reads this server; starting again");
                            exit(0);
                        }
                        match pull::listen(next.port, pull::Keys::new(&secret), state.clone(), host.clone()) {
                            Ok(()) => {
                                listening = next.port;
                                eprintln!("MonitorFlare can ask on port {listening}");
                            }
                            Err(e) => eprintln!("could not open port {}: {e}", next.port),
                        }
                    }
                    if next != plan {
                        state.lock().unwrap().plan = next;
                    }
                }
                Err(Refusal::Removed) => {
                    eprintln!("this server was removed from the panel; stopping");
                    exit(REMOVED)
                }
                Err(Refusal::Other(e)) => {
                    // Once per outage, not once a minute.
                    if fails == 0 {
                        eprintln!("could not send: {e}; trying again");
                    }
                    fails += 1;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(SAMPLE - now() % SAMPLE));
    }
}
