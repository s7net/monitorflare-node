//! Pull mode: MonitorFlare connects and asks. A question without the right signature gets no answer at all,
//! and the answer is encrypted, so the open port tells nothing to anyone else.
//!
//! Question: `MF1 <nonce> <after> <cpu> <mem> <disk> <hmac-sha256 of what comes before>\n`
//! Or, while someone has the server's page open: `LIVE <nonce> <hmac>` for the last seconds.
//! Answer:   12 random bytes, then the report with AES-256-GCM and the nonce as extra data.
use crate::state::{Host, Live, State};
use ring::{
    aead, digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LINE: usize = 256;
const AT_ONCE: usize = 8;
const PATIENCE: Duration = Duration::from_secs(5);

pub struct Keys {
    ask: hmac::Key,
    answer: aead::LessSafeKey,
}

fn derive(key: &[u8], label: &str) -> hmac::Tag {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), label.as_bytes())
}

impl Keys {
    /// From the secret part of the token. The panel keeps only the first step, which cannot send reports.
    pub fn new(secret: &str) -> Keys {
        let pull = derive(secret.as_bytes(), "monitorflare pull");
        let answer = derive(pull.as_ref(), "answer");
        Keys {
            ask: hmac::Key::new(hmac::HMAC_SHA256, derive(pull.as_ref(), "ask").as_ref()),
            answer: aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &answer.as_ref()[..digest::SHA256_OUTPUT_LEN]).expect("32 bytes")),
        }
    }

    /// The question without its signature, when that is right.
    fn signed<'a>(&self, line: &'a str) -> Option<&'a str> {
        let (text, tag) = line.trim_end().rsplit_once(' ')?;
        hmac::verify(&self.ask, text.as_bytes(), &unhex(tag)?).ok()?;
        Some(text)
    }

    /// The nonce, the last minute the panel has, and its limits.
    fn check<'a>(&self, line: &'a str) -> Option<(&'a str, u64, [f64; 3])> {
        let text = self.signed(line)?;
        let f: Vec<&str> = text.split(' ').collect();
        let ["MF1", nonce, after, cpu, mem, disk] = f[..] else { return None };
        let limit = |s: &str| s.parse::<f64>().ok().filter(|l| (0.0..=100.0).contains(l));
        Some((nonce, after.parse().ok()?, [limit(cpu)?, limit(mem)?, limit(disk)?]))
    }

    fn seal(&self, nonce: &str, report: String) -> Option<Vec<u8>> {
        let mut iv = [0u8; aead::NONCE_LEN];
        SystemRandom::new().fill(&mut iv).ok()?;
        let mut data = report.into_bytes();
        self.answer
            .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(iv), aead::Aad::from(nonce.as_bytes()), &mut data)
            .ok()?;
        Some([&iv[..], &data].concat())
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

fn question(stream: &mut TcpStream) -> Option<String> {
    let end = Instant::now() + PATIENCE;
    let mut line = Vec::new();
    let mut part = [0u8; LINE];
    while !line.contains(&b'\n') {
        // The whole question has one deadline, so sending it byte by byte does not hold the place longer.
        stream
            .set_read_timeout(Some(end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?))
            .ok()?;
        let n = stream.read(&mut part).ok()?;
        if n == 0 || line.len() + n > LINE {
            return None;
        }
        line.extend_from_slice(&part[..n]);
    }
    String::from_utf8(line).ok()
}

fn answer(mut stream: TcpStream, keys: &Keys, state: &Mutex<State>, live: &Mutex<Live>, host: &Host) -> Option<()> {
    let line = question(&mut stream)?;
    if let Some(nonce) = keys.signed(&line)?.strip_prefix("LIVE ") {
        let report = live.lock().ok()?.report(host);
        stream.set_write_timeout(Some(PATIENCE)).ok()?;
        return stream.write_all(&keys.seal(nonce, report)?).ok();
    }
    let (nonce, after, limits) = keys.check(&line)?;
    let report = {
        let mut s = state.lock().ok()?;
        s.plan.limits = limits;
        s.asked = crate::now() / 60;
        s.report(host, crate::now(), after)
    };
    stream.set_write_timeout(Some(PATIENCE)).ok()?;
    stream.write_all(&keys.seal(nonce, report)?).ok()
}

pub fn listen(port: u16, keys: Keys, state: Arc<Mutex<State>>, live: Arc<Mutex<Live>>, host: Arc<Host>) -> std::io::Result<()> {
    // Dual stack where there is IPv6, plain IPv4 where it is turned off.
    let listener = TcpListener::bind(("::", port)).or_else(|_| TcpListener::bind(("0.0.0.0", port)))?;
    let (keys, busy) = (Arc::new(keys), Arc::new(AtomicUsize::new(0)));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            if busy.load(Ordering::SeqCst) >= AT_ONCE {
                continue;
            }
            busy.fetch_add(1, Ordering::SeqCst);
            let (keys, state, live, host, mine) = (keys.clone(), state.clone(), live.clone(), host.clone(), busy.clone());
            let started = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
                answer(stream, &keys, &state, &live, &host);
                mine.fetch_sub(1, Ordering::SeqCst);
            });
            if started.is_err() {
                busy.fetch_sub(1, Ordering::SeqCst);
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn answers_only_a_signed_question() {
        let keys = Keys::new("secret");
        let text = "MF1 abcd 100 90 90 85";
        let sign = |k: &Keys| hex(hmac::sign(&k.ask, text.as_bytes()).as_ref());
        assert_eq!(keys.check(&format!("{text} {}\n", sign(&keys))), Some(("abcd", 100, [90.0, 90.0, 85.0])));
        assert!(keys.check(&format!("{text} {}\n", sign(&Keys::new("other")))).is_none());
        assert!(keys.check(&format!("{} {}\n", text.replace("100", "0"), sign(&keys))).is_none());
        let live = format!("LIVE abcd {}", hex(hmac::sign(&keys.ask, b"LIVE abcd").as_ref()));
        assert_eq!((keys.signed(&live), keys.check(&live)), (Some("LIVE abcd"), None));
        for bad in ["", "\n", "MF1", "GET / HTTP/1.1\r\n", "MF1 a 1 1 1 1 zz", "MF1 a 1 1 1 1 é1"] {
            assert!(keys.check(bad).is_none());
        }
    }

    #[test]
    fn the_answer_belongs_to_its_question() {
        let keys = Keys::new("secret");
        let sealed = keys.seal("abcd", "hello".into()).unwrap();
        let open = |nonce: &str| {
            let iv = aead::Nonce::try_assume_unique_for_key(&sealed[..12]).unwrap();
            let mut data = sealed[12..].to_vec();
            keys.answer.open_in_place(iv, aead::Aad::from(nonce.as_bytes()), &mut data).map(|d| d.to_vec())
        };
        assert_eq!(open("abcd").unwrap(), b"hello");
        assert!(open("abce").is_err());
    }
}
