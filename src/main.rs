//! pasteway: share the Wayland clipboard with a phone over HTTPS.
//!
//!   pasteway init     create token and a cert in ~/.config/pasteway (Tailscale's if enabled)
//!   pasteway serve    run the daemon
//!   pasteway url      print the pairing URL (token in the fragment)
//!   pasteway pause    stop auto-push until `pasteway resume`
//!   pasteway resume
//!   pasteway toggle   pause/resume with a notification

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use std::{env, fs, process, thread};

use serde_json::json;
use subtle::ConstantTimeEq;
use tiny_http::{Header, Method, Request, Response, Server, SslConfig};

const MAX: usize = 1 << 20; // bytes per item
const WAIT: Duration = Duration::from_secs(25);

const INDEX: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const MANIFEST: &str = include_str!("../web/manifest.json");
const SW_JS: &str = include_str!("../web/sw.js");
const ICON_192: &[u8] = include_bytes!("../web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../web/icon-512.png");

struct Latest {
    seq: u64,
    text: String,
}

struct Shared {
    latest: Mutex<Latest>,
    cond: Condvar,
    token: String,
}

fn die(msg: &str) -> ! {
    eprintln!("pasteway: {msg}");
    process::exit(1)
}

fn conf_dir() -> PathBuf {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| die("no HOME"));
    base.join("pasteway")
}

fn paused_flag() -> PathBuf {
    let base = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(conf_dir);
    base.join("pasteway.paused")
}

/// Run a command, feed it `input`, return stdout on success.
fn run(cmd: &str, args: &[&str], input: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(data).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

fn notify(msg: &str) {
    let _ = run("notify", &[msg], None);
}

fn host() -> String {
    // tailscale address; override with PASTEWAY_BIND
    if let Ok(b) = env::var("PASTEWAY_BIND") {
        return b;
    }
    run("tailscale", &["ip", "-4"], None)
        .and_then(|o| String::from_utf8(o).ok())
        .and_then(|s| s.split_whitespace().next().map(str::to_string))
        .unwrap_or_else(|| die("no tailscale address; set PASTEWAY_BIND"))
}

fn port() -> u16 {
    env::var("PASTEWAY_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8443)
}

fn token() -> String {
    fs::read_to_string(conf_dir().join("token"))
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|_| die("run `pasteway init` first"))
}

/// This machine's MagicDNS name, when the tailnet has HTTPS certificates enabled for it.
fn ts_domain() -> Option<String> {
    let out = run("tailscale", &["status", "--json"], None)?;
    let v: serde_json::Value = serde_json::from_slice(&out).ok()?;
    let name = v["Self"]["DNSName"].as_str()?.trim_end_matches('.').to_string();
    v["CertDomains"].as_array()?.iter().any(|d| d.as_str() == Some(&name)).then_some(name)
}

/// Fetch or renew the Tailscale certificate (a real Let's Encrypt cert, trusted by Chrome).
fn ts_cert(domain: &str) -> bool {
    let dir = conf_dir();
    Command::new("tailscale")
        .args(["cert", "--cert-file"])
        .arg(dir.join("cert.pem"))
        .arg("--key-file")
        .arg(dir.join("key.pem"))
        .arg(domain)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The name the phone should use, when the cert is Tailscale's.
fn cert_host() -> Option<String> {
    fs::read_to_string(conf_dir().join("host")).ok().map(|h| h.trim().to_string()).filter(|h| !h.is_empty())
}

fn write_private(path: &PathBuf, data: &[u8], exclusive: bool) -> std::io::Result<()> {
    let mut o = fs::OpenOptions::new();
    o.write(true).mode(0o600);
    if exclusive {
        o.create_new(true);
    } else {
        o.create(true).truncate(true);
    }
    o.open(path)?.write_all(data)
}

fn init() {
    let dir = conf_dir();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap_or_else(|e| die(&e.to_string()));

    let tok = dir.join("token");
    if !tok.exists() {
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw).unwrap_or_else(|e| die(&e.to_string()));
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        write_private(&tok, format!("{hex}\n").as_bytes(), true).unwrap_or_else(|e| die(&e.to_string()));
    }

    let hostfile = dir.join("host");
    if let Some(domain) = ts_domain() {
        if ts_cert(&domain) {
            fs::write(&hostfile, format!("{domain}\n")).unwrap_or_else(|e| die(&e.to_string()));
            println!("created {0}/token and a Tailscale certificate for {domain}\nChrome trusts it, nothing to install. Next: pasteway url", dir.display());
            return;
        }
        eprintln!("pasteway: `tailscale cert` failed (try `sudo tailscale set --operator=$USER` once); using a self-signed cert");
    } else {
        eprintln!("pasteway: HTTPS certificates are not enabled for this tailnet (admin console, DNS, HTTPS Certificates); using a self-signed cert");
    }
    let _ = fs::remove_file(&hostfile);

    // a CA cert, so Android's "install a CA certificate" accepts it
    let mut params = rcgen::CertificateParams::new(vec![host()]).unwrap_or_else(|e| die(&e.to_string()));
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::DigitalSignature];
    params.distinguished_name.push(rcgen::DnType::CommonName, "pasteway");
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(825);
    let key = rcgen::KeyPair::generate().unwrap_or_else(|e| die(&e.to_string()));
    let cert = params.self_signed(&key).unwrap_or_else(|e| die(&e.to_string()));
    write_private(&dir.join("key.pem"), key.serialize_pem().as_bytes(), false).unwrap_or_else(|e| die(&e.to_string()));
    fs::write(dir.join("cert.pem"), cert.pem()).unwrap_or_else(|e| die(&e.to_string()));

    println!(
        "created {0}/token, cert.pem, key.pem\ninstall {0}/cert.pem on the phone as a CA certificate, then: pasteway url",
        dir.display()
    );
}

/// Current clipboard text, or None (empty, non-text, or password manager).
fn clip_get() -> Option<String> {
    let types = String::from_utf8(run("wl-paste", &["--list-types"], None)?).ok()?;
    let types: Vec<&str> = types.split_whitespace().collect();
    if types.is_empty() || types.contains(&"x-kde-passwordManagerHint") {
        return None;
    }
    if !types.iter().any(|t| t.starts_with("text/") || *t == "STRING" || *t == "UTF8_STRING") {
        return None;
    }
    let out = run("wl-paste", &["--no-newline", "--type", "text"], None)?;
    if out.is_empty() || out.len() > MAX {
        return None;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn clip_set(text: &str) -> bool {
    // wl-copy forks into the background, so do not wait on its stdout
    let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() {
            return false;
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Every text entry in the cliphist database as id + preview, same list as clipmenu.
fn history() -> serde_json::Value {
    let out = run("cliphist", &["list"], None).unwrap_or_default();
    let items: Vec<_> = String::from_utf8_lossy(&out)
        .lines()
        .filter(|l| !l.contains("\t[[ binary data"))
        .filter_map(|l| l.split_once('\t'))
        .map(|(id, text)| json!({ "id": id, "text": text }))
        .collect();
    items.into()
}

/// Full text of one cliphist entry.
fn entry(id: &str) -> Option<String> {
    let out = run("cliphist", &["decode"], Some(format!("{id}\t").as_bytes()))?;
    (out.len() <= MAX).then(|| String::from_utf8_lossy(&out).into_owned())
}

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

fn publish(sh: &Shared, text: String) {
    let mut l = sh.latest.lock().unwrap();
    l.seq += 1;
    l.text = text;
    sh.cond.notify_all();
}

/// Auto-push: poll the clipboard, publish new text.
fn watch(sh: Arc<Shared>) {
    let mut last = clip_get(); // whatever is already copied at startup is not pushed
    loop {
        thread::sleep(Duration::from_millis(700));
        if paused_flag().exists() {
            continue;
        }
        let Some(text) = clip_get() else { continue };
        if last.as_deref() != Some(&text) {
            last = Some(text.clone());
            if sh.latest.lock().unwrap().text != text {
                publish(&sh, text);
            }
        }
    }
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn reply(rq: Request, code: u16, ctype: &str, body: impl Into<Vec<u8>>) {
    let r = Response::from_data(body)
        .with_status_code(code)
        .with_header(header("Content-Type", ctype))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header(
            "Content-Security-Policy",
            "default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'",
        ));
    let _ = rq.respond(r);
}

fn authed(sh: &Shared, rq: &Request) -> bool {
    let got = rq
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().strip_prefix("Bearer ").unwrap_or("").to_string())
        .unwrap_or_default();
    got.as_bytes().ct_eq(sh.token.as_bytes()).into()
}

fn latest_json(l: &Latest) -> String {
    json!({ "seq": l.seq, "text": l.text }).to_string()
}

fn handle(sh: &Shared, mut rq: Request) {
    let url = rq.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let method = rq.method().clone();

    match (&method, path) {
        (Method::Get, "/") => return reply(rq, 200, "text/html; charset=utf-8", INDEX),
        (Method::Get, "/app.js") => return reply(rq, 200, "text/javascript; charset=utf-8", APP_JS),
        (Method::Get, "/manifest.json") => return reply(rq, 200, "application/manifest+json", MANIFEST),
        (Method::Get, "/sw.js") => return reply(rq, 200, "text/javascript; charset=utf-8", SW_JS),
        (Method::Get, "/icon-192.png") => return reply(rq, 200, "image/png", ICON_192),
        (Method::Get, "/icon-512.png") => return reply(rq, 200, "image/png", ICON_512),
        _ => {}
    }
    if !authed(sh, &rq) {
        return reply(rq, 401, "text/plain", "");
    }

    match (&method, path) {
        (Method::Get, "/latest") => {
            let (seq, text) = {
                let l = sh.latest.lock().unwrap();
                (l.seq, l.text.clone())
            };
            // history() runs outside the lock
            let body = json!({ "seq": seq, "text": text, "items": history() });
            reply(rq, 200, "application/json", body.to_string())
        }
        (Method::Get, p) if p.starts_with("/item/") && is_id(&p[6..]) => match entry(&p[6..]) {
            Some(t) => reply(rq, 200, "text/plain; charset=utf-8", t),
            None => reply(rq, 404, "text/plain", ""),
        },
        (Method::Get, "/wait") => {
            // long poll: answer once the sequence moves past ?seq=N, or after WAIT
            let seen: Option<u64> = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("seq="))
                .and_then(|v| v.parse().ok());
            let guard = sh.latest.lock().unwrap();
            // no seq: answer at once with the current one
            let (l, _) = sh.cond.wait_timeout_while(guard, WAIT, |l| seen == Some(l.seq)).unwrap();
            let body = latest_json(&l);
            drop(l);
            reply(rq, 200, "application/json", body)
        }
        (Method::Post, "/send" | "/delete") => {
            let mut body = Vec::new();
            let _ = rq.as_reader().take(MAX as u64 + 1).read_to_end(&mut body);
            if body.is_empty() {
                return reply(rq, 400, "text/plain", "");
            }
            if body.len() > MAX {
                return reply(rq, 413, "text/plain", "");
            }
            let text = String::from_utf8_lossy(&body).into_owned();
            if path == "/delete" {
                // body is a cliphist id; same entry clipmenu would show
                if !is_id(&text) {
                    return reply(rq, 400, "text/plain", "");
                }
                let _ = run("cliphist", &["delete"], Some(format!("{text}\t").as_bytes()));
                return reply(rq, 204, "text/plain", "");
            }
            if !clip_set(&text) {
                return reply(rq, 500, "text/plain", "");
            }
            publish(sh, text); // keeps seq moving; watcher sees the same text and skips
            notify("received from phone");
            reply(rq, 204, "text/plain", "")
        }
        _ => reply(rq, 404, "text/plain", ""),
    }
}

fn der_len(n: usize) -> Vec<u8> {
    match n {
        0..=127 => vec![n as u8],
        128..=255 => vec![0x81, n as u8],
        _ => vec![0x82, (n >> 8) as u8, n as u8],
    }
}

/// Tailscale writes an `EC PRIVATE KEY` (SEC1, P-256) but the TLS server only reads PKCS#8, so
/// wrap the same key bytes in a PKCS#8 envelope. The file on disk is left as it is.
fn sec1_to_pkcs8_pem(pem: &str) -> Result<Vec<u8>, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    const P256: [u8; 10] = [0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let sec1 = STANDARD.decode(body.trim()).map_err(|e| format!("key.pem: {e}"))?;
    if !sec1.windows(P256.len()).any(|w| w == P256) {
        return Err("key.pem: only P-256 EC keys are supported".into());
    }
    // AlgorithmIdentifier { ecPublicKey, prime256v1 }
    let mut inner = vec![0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
    inner.extend_from_slice(&P256);
    inner.push(0x04);
    inner.extend(der_len(sec1.len()));
    inner.extend_from_slice(&sec1);
    let mut der = vec![0x30];
    der.extend(der_len(inner.len()));
    der.extend(inner);
    let b64 = STANDARD.encode(der);
    let mut out = String::from("-----BEGIN PRIVATE KEY-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str("-----END PRIVATE KEY-----\n");
    Ok(out.into_bytes())
}

fn serve() {
    let dir = conf_dir();
    // Let's Encrypt certs last 90 days; tailscale renews on demand
    if let Some(domain) = cert_host() {
        if !ts_cert(&domain) {
            eprintln!("pasteway: could not renew the Tailscale certificate, using the one on disk");
        }
    }
    let key = fs::read(dir.join("key.pem")).unwrap_or_else(|_| die("run `pasteway init` first"));
    let key = if key.starts_with(b"-----BEGIN EC PRIVATE KEY-----") {
        sec1_to_pkcs8_pem(&String::from_utf8_lossy(&key)).unwrap_or_else(|e| die(&e))
    } else {
        key
    };
    let tls = SslConfig {
        certificate: fs::read(dir.join("cert.pem")).unwrap_or_else(|_| die("run `pasteway init` first")),
        private_key: key,
    };
    let ip = host();
    let server = Server::https((ip.as_str(), port()), tls).unwrap_or_else(|e| die(&format!("listen: {e}")));
    let sh = Arc::new(Shared {
        latest: Mutex::new(Latest { seq: 0, text: String::new() }),
        cond: Condvar::new(),
        token: token(),
    });
    let w = sh.clone();
    thread::spawn(move || watch(w));
    println!("pasteway listening on https://{ip}:{}", port());
    for rq in server.incoming_requests() {
        let sh = sh.clone();
        thread::spawn(move || handle(&sh, rq));
    }
}

fn main() {
    match env::args().nth(1).as_deref() {
        Some("init") => init(),
        Some("serve") => serve(),
        Some("url") => println!("https://{}:{}/#{}", cert_host().unwrap_or_else(host), port(), token()),
        Some("pause") => {
            let _ = fs::write(paused_flag(), "");
        }
        Some("resume") => {
            let _ = fs::remove_file(paused_flag());
        }
        Some("toggle") => {
            let f = paused_flag();
            if f.exists() {
                let _ = fs::remove_file(&f);
                notify("pasteway auto-push on");
            } else {
                let _ = fs::write(&f, "");
                notify("pasteway auto-push paused");
            }
        }
        _ => {
            eprintln!("usage: pasteway init|serve|url|pause|resume|toggle");
            process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        assert_eq!(der_len(5), [5]);
        assert_eq!(der_len(147), [0x81, 147]);
        assert_eq!(der_len(300), [0x82, 1, 44]);
    }

    #[test]
    fn ids() {
        assert!(is_id("202"));
        assert!(!is_id(""));
        assert!(!is_id("1;rm"));
        assert!(!is_id("123456789012345678901"));
    }
}
