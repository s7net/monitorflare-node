//! Checks of websites and ports for the panel, when this server was chosen as an agent there.
//! Their results travel in the ordinary report, so they cost the panel no requests of their own.
use crate::state::{quote, State};
use std::fmt::Write;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::http::{Request, Uri};
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

const AT_ONCE: usize = 8;
const STACK: usize = 512 * 1024;
/// shortcut: a keyword is looked for in the first 512 kB; more needs a search that does not keep the page in memory.
const PAGE: u64 = 512 * 1024;
/// The second of the minute checks start at, so their results arrive before the panel's next round.
const SECOND: u64 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    /// The service and a fingerprint of what is checked, so a result never counts for an edited service.
    id: String,
    tcp: bool,
    timeout: Duration,
    method: String,
    expected: u16,
    target: String,
    keyword: String,
    headers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    id: String,
    ms: u128,
    status: u16,
    error: Option<String>,
}

#[derive(Default)]
pub struct Checks {
    version: String,
    tasks: Vec<Task>,
    results: Vec<Outcome>,
    /// A service went down or came back, or was checked for the first time: the panel should know now.
    pub news: bool,
}

/// `%41` back to `A`.
fn decode(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let digit = |b: Option<u8>| (b? as char).to_digit(16);
                (digit(bytes.next())? * 16 + digit(bytes.next())?) as u8
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

impl Task {
    /// `<id> <http|tcp> <ms> <method> <status> <target> <keyword> [<header> <value>]...`, each part percent-encoded.
    fn parse(line: &str) -> Option<Task> {
        let parts: Vec<String> = line.split(' ').map(decode).collect::<Option<_>>()?;
        let [id, kind, timeout, method, expected, target, keyword, headers @ ..] = &parts[..] else { return None };
        Some(Task {
            id: id.clone(),
            tcp: kind == "tcp",
            timeout: Duration::from_millis(timeout.parse::<u64>().ok()?.clamp(1000, 30_000)),
            method: method.clone(),
            expected: expected.parse().ok()?,
            target: target.clone(),
            keyword: keyword.clone(),
            headers: headers.chunks_exact(2).map(|h| (h[0].clone(), h[1].clone())).collect(),
        })
    }
}

impl Checks {
    /// What follows the plan in the panel's answer: the list's version, and the list itself when it is another one.
    pub fn take(&mut self, text: Option<&str>) {
        let Some(text) = text else {
            *self = Checks::default();
            return;
        };
        let (version, list) = text.split_once('\n').unwrap_or((text, ""));
        if version == self.version {
            return;
        }
        self.version = version.to_string();
        self.tasks = list.lines().filter_map(Task::parse).collect();
        let tasks = &self.tasks;
        self.results.retain(|r| tasks.iter().any(|t| t.id == r.id));
    }

    fn store(&mut self, results: Vec<Outcome>) {
        self.news |= results.iter().any(|new| self.results.iter().find(|old| old.id == new.id).is_none_or(|old| old.error.is_some() != new.error.is_some()));
        self.results = results;
    }

    pub fn write(&self, out: &mut String) {
        if self.version.is_empty() {
            return;
        }
        let _ = write!(out, r#","checks":{{"v":{},"r":["#, quote(&self.version));
        for (i, r) in self.results.iter().enumerate() {
            let _ = write!(out, "{}[{},{},{},{},{}]", if i > 0 { "," } else { "" }, quote(&r.id), r.error.is_none() as u8, r.ms, r.status, quote(r.error.as_deref().unwrap_or_default()));
        }
        out.push_str("]}");
    }
}

/// Not this machine and not its private network: an agent looks at public services only, so someone who can
/// edit services in the panel cannot use it to look around behind the firewall.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_broadcast() || ip.is_multicast() || a == 0 || a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => public(ip.into()),
            None => !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.segments()[0] & 0xfe00 == 0xfc00 || ip.segments()[0] & 0xffc0 == 0xfe80),
        },
    }
}

/// Every connection asks this one, the ones after a redirect too.
#[derive(Debug, Clone, Copy)]
struct Addresses {
    /// Only in tests, where the panel is this machine itself.
    local: bool,
}

impl Addresses {
    fn of(self, target: &str) -> std::io::Result<Vec<SocketAddr>> {
        let all: Vec<SocketAddr> = target.to_socket_addrs()?.collect();
        let open: Vec<SocketAddr> = all.iter().copied().filter(|a| self.local || public(a.ip())).take(16).collect();
        if open.is_empty() && !all.is_empty() {
            return Err(std::io::Error::other("agents do not check private addresses"));
        }
        Ok(open)
    }
}

impl Resolver for Addresses {
    // The library's own resolver starts a thread for each name, which add up when DNS does not answer.
    fn resolve(&self, uri: &Uri, _: &ureq::config::Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
        let mut found = self.empty();
        for address in self.of(&format!("{}:{port}", uri.host().unwrap_or_default()))? {
            found.push(address);
        }
        if found.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(found)
    }
}

struct Checker {
    agent: ureq::Agent,
    addresses: Addresses,
}

impl Checker {
    fn new(local: bool) -> Checker {
        let addresses = Addresses { local };
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_idle_connections(0)
            .user_agent("MonitorFlare/3.0 Status Checker")
            .build();
        Checker { agent: ureq::Agent::with_parts(config, DefaultConnector::default(), addresses), addresses }
    }

    fn http(&self, task: &Task) -> (u16, Option<String>) {
        let mut request = Request::builder().method(task.method.as_str()).uri(task.target.as_str());
        for (name, value) in &task.headers {
            request = request.header(name, value);
        }
        let sent = if matches!(task.method.as_str(), "POST" | "PUT" | "PATCH") {
            request.body("").map(|r| self.agent.run(self.agent.configure_request(r).timeout_global(Some(task.timeout)).build()))
        } else {
            request.body(()).map(|r| self.agent.run(self.agent.configure_request(r).timeout_global(Some(task.timeout)).build()))
        };
        let mut answer = match sent {
            Ok(Ok(answer)) => answer,
            Ok(Err(e)) => return (0, Some(e.to_string())),
            Err(e) => return (0, Some(e.to_string())),
        };
        let status = answer.status().as_u16();
        if status != task.expected {
            return (status, Some(format!("Expected status {}, got {status}", task.expected)));
        }
        if !task.keyword.is_empty() {
            let mut page = Vec::new();
            if let Err(e) = answer.body_mut().as_reader().take(PAGE).read_to_end(&mut page) {
                return (status, Some(e.to_string()));
            }
            if !String::from_utf8_lossy(&page).contains(&task.keyword) {
                return (status, Some(format!("Keyword \"{}\" not found in response body", task.keyword)));
            }
        }
        (status, None)
    }

    fn tcp(&self, task: &Task) -> Option<String> {
        let mut error = "Host not found".to_string();
        match self.addresses.of(&task.target) {
            Ok(addresses) => {
                for address in addresses.iter().take(3) {
                    match TcpStream::connect_timeout(address, task.timeout) {
                        Ok(_) => return None,
                        Err(e) => error = format!("TCP connection failed: {e}"),
                    }
                }
            }
            Err(e) => error = e.to_string(),
        }
        Some(error)
    }

    fn one(&self, task: &Task) -> Outcome {
        let start = Instant::now();
        let (status, error) = if task.tcp { (0, self.tcp(task)) } else { self.http(task) };
        Outcome { id: task.id.clone(), ms: start.elapsed().as_millis(), status, error }
    }

    fn pass(&self, tasks: &[&Task]) -> Vec<Outcome> {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::with_capacity(tasks.len()));
        let work = || {
            while let Some(task) = tasks.get(next.fetch_add(1, Ordering::Relaxed)) {
                let outcome = self.one(task);
                done.lock().unwrap().push(outcome);
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..AT_ONCE.min(tasks.len()) {
                // Fewer at once is only slower.
                if std::thread::Builder::new().stack_size(STACK).spawn_scoped(scope, &work).is_err() {
                    break;
                }
            }
            work();
        });
        done.into_inner().unwrap()
    }

    /// A failure counts only when it repeats a few seconds later.
    fn all(&self, tasks: &[Task], wait: Duration) -> Vec<Outcome> {
        let (good, bad): (Vec<_>, Vec<_>) = self.pass(&tasks.iter().collect::<Vec<_>>()).into_iter().partition(|r| r.error.is_none());
        if bad.is_empty() {
            return good;
        }
        std::thread::sleep(wait);
        let again: Vec<&Task> = tasks.iter().filter(|t| bad.iter().any(|r| r.id == t.id)).collect();
        good.into_iter().chain(self.pass(&again)).collect()
    }
}

/// Checks everything once a minute, and a new list at once. Does nothing while this server is no agent.
fn run(state: Arc<Mutex<State>>, local: bool) {
    let checker = Checker::new(local);
    let (mut minute, mut version) = (0, String::new());
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let time = crate::now();
        let tasks = {
            let checks = &state.lock().unwrap().checks;
            let turn = checks.version != version || time / 60 != minute && time % 60 >= SECOND;
            if !turn {
                continue;
            }
            version = checks.version.clone();
            checks.tasks.clone()
        };
        minute = time / 60;
        if tasks.is_empty() {
            continue;
        }
        let results = checker.all(&tasks, Duration::from_secs(3));
        let checks = &mut state.lock().unwrap().checks;
        if checks.version == version {
            checks.store(results);
        }
    }
}

pub fn start(state: Arc<Mutex<State>>, local: bool) {
    // Without this thread only the checks are missing, and the panel makes them itself.
    let _ = std::thread::Builder::new().stack_size(STACK).spawn(move || run(state, local));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn ids(results: &[Outcome]) -> Vec<(String, bool)> {
        let mut list: Vec<_> = results.iter().map(|r| (r.id.clone(), r.error.is_none())).collect();
        list.sort();
        list
    }

    #[test]
    fn the_list_is_read_and_kept_until_it_changes() {
        let mut c = Checks::default();
        c.take(Some("v1\na.1 http 10000 GET 200 https%3A%2F%2Fx.y%2F%3Fa%3Db%20c %D8%B3 X-Key a%20b\nbad line\nb.1 tcp 50 GET 200 x.y%3A443 "));
        assert_eq!((c.tasks.len(), c.tasks[0].target.as_str(), c.tasks[0].keyword.as_str(), c.tasks[1].tcp), (2, "https://x.y/?a=b c", "س", true));
        assert_eq!((c.tasks[0].headers.clone(), c.tasks[1].timeout), (vec![("X-Key".into(), "a b".into())], Duration::from_secs(1)));
        c.take(Some("v1"));
        assert_eq!(c.tasks.len(), 2);
        let result = |id: &str, error: Option<&str>| Outcome { id: id.into(), ms: 5, status: 0, error: error.map(Into::into) };
        c.store(vec![result("a.1", None), result("b.1", None)]);
        assert!(std::mem::take(&mut c.news));
        c.store(vec![result("a.1", None), result("b.1", None)]);
        assert!(!c.news);
        c.store(vec![result("a.1", None), result("b.1", Some("say \"no\""))]);
        assert!(c.news);
        let mut out = String::new();
        c.write(&mut out);
        assert_eq!(out, r#","checks":{"v":"v1","r":[["a.1",1,5,0,""],["b.1",0,5,0,"say \"no\""]]}"#);
        // An edited service has another id, so its old result is gone.
        c.take(Some("v2\nb.1 tcp 50 GET 200 x.y%3A443 "));
        assert_eq!(ids(&c.results), [("b.1".to_string(), false)]);
        c.take(None);
        assert!(c.version.is_empty() && c.tasks.is_empty());
    }

    #[test]
    fn only_public_addresses() {
        for (ip, open) in [("1.1.1.1", true), ("127.0.0.1", false), ("10.1.1.1", false), ("192.168.1.1", false), ("169.254.169.254", false), ("100.64.0.1", false), ("0.0.0.0", false), ("::1", false), ("::ffff:10.0.0.1", false), ("fd00::1", false), ("fe80::1", false), ("2606:4700::1111", true)] {
            assert_eq!(public(ip.parse().unwrap()), open, "{ip}");
        }
    }

    #[test]
    fn websites_and_ports() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let mut head = [0; 2048];
                let n = stream.read(&mut head).unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]).to_lowercase();
                let status = if head.starts_with("get /bad") { "500 Oops" } else if head.starts_with("get /go") { "302 Found\r\nlocation: /ok" } else { "200 OK" };
                let body = if head.contains("x-key: 7") { "hello key" } else { "hello" };
                let _ = std::io::Write::write_all(&mut stream, format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes());
            }
        });
        let task = |id: &str, kind: &str, method: &str, path: &str, rest: &str| Task::parse(&format!("{id} {kind} 3000 {method} 200 {}127.0.0.1%3A{port}{path} {rest}", if kind == "tcp" { "" } else { "http%3A%2F%2F" })).unwrap();
        let closed = Task::parse("closed tcp 1000 GET 200 127.0.0.1%3A1 ").unwrap();
        let tasks = [task("a", "http", "GET", "/", "hello"), task("b", "http", "GET", "/bad", ""), task("c", "http", "GET", "/go", ""), task("d", "http", "GET", "/", "nothere"), task("e", "http", "GET", "/", "key X-Key 7"), task("f", "tcp", "GET", "", ""), task("g", "http", "POST", "/", ""), task("h", "http", "HEAD", "/", ""), closed];
        let results = Checker::new(true).all(&tasks, Duration::ZERO);
        let expected = [("a", true), ("b", false), ("c", true), ("closed", false), ("d", false), ("e", true), ("f", true), ("g", true), ("h", true)];
        assert_eq!(ids(&results), expected.map(|(id, ok)| (id.to_string(), ok)), "{results:?}");
        assert!(results.iter().any(|r| r.error.as_deref() == Some("Expected status 200, got 500")));
        // Without the exception for tests, this machine is out of reach.
        assert!(Checker::new(false).all(&tasks, Duration::ZERO).iter().all(|r| r.error.as_deref().is_some_and(|e| e.contains("private"))));
    }
}
