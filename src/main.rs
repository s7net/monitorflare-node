//! MonitorFlare node: a reading every 10 seconds, one point a minute, and one small request every few minutes.
//! While someone has the server's page open in the panel, it also sends the last seconds every five seconds.
//! Chosen as an agent in the panel, it also checks websites and ports from here and puts the results in its reports.
//! It only reads and reports. Nothing that comes back can run a command here.
mod checks;
mod metrics;
mod pull;
mod state;

use state::{Host, Live, Meter, Plan, State};
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// What the panel says about someone looking at this server.
enum Viewer {
    /// Seconds between two readings.
    Here(u64),
    /// Seconds until it is worth asking again.
    Nobody(u64),
    Removed,
}

#[derive(Clone)]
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
            url: format!("{url}/api/node"),
            token: var("MF_TOKEN")?,
        })
    }

    /// The plan, and for an agent the list of checks behind it.
    fn send(&self, report: String) -> Result<(Plan, Option<String>), Refusal> {
        let sent = self
            .agent
            .post(format!("{}/report", self.url))
            .header("Authorization", &format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(report.as_bytes());
        match sent {
            Ok(mut answer) => {
                let text = answer.body_mut().with_config().limit(1024 * 1024).read_to_string().unwrap_or_default();
                let (plan, list) = text.split_once('\n').map_or((text.as_str(), None), |(plan, list)| (plan, Some(list.to_string())));
                Plan::parse(plan).map(|plan| (plan, list)).ok_or_else(|| Refusal::Other("the address answered, but not as MonitorFlare".into()))
            }
            Err(ureq::Error::StatusCode(410)) => Err(Refusal::Removed),
            Err(ureq::Error::StatusCode(401)) => Err(Refusal::Other("the token is not valid any more; copy a new install command from the panel".into())),
            Err(e) => Err(Refusal::Other(e.to_string())),
        }
    }
}

impl Panel {
    /// With an empty reading the panel holds the request until someone opens the page, about 90 seconds at most.
    fn live(&self, reading: String) -> Viewer {
        let send = || {
            self
                .agent
                .post(format!("{}/live", self.url))
                .config()
                .timeout_global(Some(Duration::from_secs(120)))
                .build()
                .header("Authorization", &format!("Bearer {}", self.token))
                .header("Content-Type", "application/json")
                .send(reading.as_bytes())
        };
        // The panel may close a kept connection just as a reading goes out on it: once more, on a new one.
        let sent = match send() {
            Err(ureq::Error::StatusCode(code)) => Err(ureq::Error::StatusCode(code)),
            Err(_) => send(),
            answer => answer,
        };
        match sent {
            Ok(mut answer) => {
                let text = answer.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
                match text.split_whitespace().collect::<Vec<_>>()[..] {
                    ["1"] => Viewer::Here(5),
                    ["1", every] => Viewer::Here(every.parse().unwrap_or(5).clamp(1, 300)),
                    // Never less than a second, so a mistake in the panel cannot make this a busy loop.
                    ["0", wait] => Viewer::Nobody(wait.parse().unwrap_or(600).clamp(1, 3600)),
                    _ => Viewer::Nobody(600),
                }
            }
            Err(ureq::Error::StatusCode(410)) => Viewer::Removed,
            // A panel from before this existed, or a token that is not valid any more.
            Err(ureq::Error::StatusCode(400..=499)) => Viewer::Nobody(600),
            Err(_) => Viewer::Nobody(30),
        }
    }
}

/// Waits for someone to open this server's page and sends readings while they look. Reports go on beside it.
fn watch(panel: Panel, state: Arc<Mutex<State>>, live: Arc<Mutex<Live>>, host: Arc<Host>) {
    let mut reading = String::new();
    loop {
        // A panel that asks this server also asks for the live numbers itself.
        let asked = state.lock().is_ok_and(|s| s.plan.port > 0 && s.asked + 15 > now() / 60);
        if asked {
            std::thread::sleep(Duration::from_secs(60));
            continue;
        }
        let first = reading.is_empty();
        let sent = Instant::now();
        match panel.live(std::mem::take(&mut reading)) {
            Viewer::Here(every) => {
                if !first {
                    std::thread::sleep(Duration::from_secs(every).saturating_sub(sent.elapsed()));
                }
                reading = live.lock().map(|mut l| l.report(&host)).unwrap_or_default();
            }
            Viewer::Nobody(seconds) => std::thread::sleep(Duration::from_secs(seconds)),
            Viewer::Removed => return,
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
            Ok((plan, _)) => println!("{}", plan.port),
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
    let live = Arc::new(Mutex::new(Live::default()));
    {
        let (panel, state, live, host) = (panel.clone(), state.clone(), live.clone(), host.clone());
        // Without this thread only the live view is missing.
        let _ = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || watch(panel, state, live, host));
    }
    checks::start(state.clone(), panel.url.starts_with("http://"));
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
            let mut s = state.lock().unwrap();
            let due = if fails > 0 {
                // Every minute at first, then every five.
                ended && (fails < 5 || minutes % 5 == 0)
            } else if s.checks.news {
                true
            } else {
                // A server that nobody asks, for example because its port is closed, reports by itself meanwhile.
                let asked = s.plan.port > 0 && s.asked + 15 > minute;
                let every = if asked { 60 } else { s.plan.interval };
                // The first minutes go out at once, so the panel shows a new server without waiting.
                ended && (minutes <= 3 || (minute + turn(&panel.token)) % every == 0 || s.hot != told && s.hot.is_some())
            };
            let newest = s.points.back().map_or(0, |p| p.minute);
            let report = (say_hello || due).then(|| s.report(&host, time, sent));
            // What did not arrive is news again; see below.
            if report.is_some() {
                s.checks.news = false;
            }
            (report, s.plan, s.hot, newest)
        };
        if let Some(report) = report {
            say_hello = false;
            match panel.send(report) {
                Ok((next, list)) => {
                    state.lock().unwrap().checks.take(list.as_deref());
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
                        match pull::listen(next.port, pull::Keys::new(&secret), state.clone(), live.clone(), host.clone()) {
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
                    state.lock().unwrap().checks.news = true;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(SAMPLE - now() % SAMPLE));
    }
}
