//! pasteway: share the Wayland clipboard with a phone over HTTPS.
//!
//!   pasteway init     create token and a cert in ~/.config/pasteway (Tailscale's if enabled)
//!   pasteway serve    run the daemon
//!   pasteway url      print the pairing URL (token in the fragment)
//!   pasteway pause    stop auto-push until `pasteway resume`
//!   pasteway resume
//!   pasteway toggle   pause/resume with a notification
//!   pasteway send FILE...   queue files for the phone to download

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

const MAX: usize = 1 << 20; // bytes per text item
const MAX_MEDIA: usize = 20 << 20; // bytes per image, video, audio or pdf
const MAX_FILE: u64 = 100 << 20; // bytes per file sent to the phone
const MAX_OUTBOX: u64 = 300 << 20; // bytes waiting for the phone, in total
const FILE_TTL: u64 = 24 * 3600; // seconds a file waits before it is dropped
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
    fseq: u64, // moves when the set of files waiting for the phone changes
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

/// Media the laptop clipboard can carry as-is. Anything else posted to /send is treated as text.
fn is_media(content_type: &str) -> bool {
    let t = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let ok_chars = t.bytes().all(|b| b.is_ascii_alphanumeric() || b"/.+-_".contains(&b));
    ok_chars && (["image/", "video/", "audio/"].iter().any(|p| t.starts_with(p)) || t == "application/pdf")
}

/// The type of common files by their first bytes, for uploads that arrive without a useful type.
fn sniff_media(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else {
        None
    }
}

fn clip_set(text: &str) -> bool {
    clip_set_bytes(text.as_bytes(), "text/plain;charset=utf-8")
}

fn clip_set_bytes(data: &[u8], mime: &str) -> bool {
    // wl-copy forks into the background, so do not wait on its stdout
    let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(data).is_err() {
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

/// Files waiting for the phone. Kept under the runtime dir (memory-backed, gone at logout).
fn outbox_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(conf_dir).join("pasteway-outbox")
}

struct OutFile {
    name: String,
    size: u64,
    age: u64,
}

/// Newest first; drops expired files.
fn list_files() -> Vec<OutFile> {
    let now = std::time::SystemTime::now();
    let mut out = Vec::new();
    for e in fs::read_dir(outbox_dir()).into_iter().flatten().flatten() {
        let (Ok(meta), Ok(name)) = (e.metadata(), e.file_name().into_string()) else { continue };
        if !meta.is_file() || name.starts_with('.') {
            continue;
        }
        let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).map_or(0, |d| d.as_secs());
        if age > FILE_TTL {
            let _ = fs::remove_file(e.path());
            continue;
        }
        out.push(OutFile { name, size: meta.len(), age });
    }
    out.sort_by_key(|f| f.age);
    out
}

fn files_json() -> serde_json::Value {
    list_files().iter().map(|f| json!({ "name": f.name, "size": f.size, "age": f.age })).collect::<Vec<_>>().into()
}

fn pct_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// `pasteway send [FILE...]`: queue files for the phone. With no arguments it takes the files
/// that are copied in the file manager (the clipboard's text/uri-list).
fn send_files(args: Vec<String>) {
    let mut paths: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();
    if paths.is_empty() {
        let list = run("wl-paste", &["--type", "text/uri-list"], None).unwrap_or_default();
        paths = String::from_utf8_lossy(&list)
            .lines()
            .filter_map(|l| l.trim().strip_prefix("file://"))
            .filter_map(pct_decode)
            .map(PathBuf::from)
            .collect();
        if paths.is_empty() {
            die("usage: pasteway send FILE... (or copy files in the file manager first)");
        }
    }
    let dir = outbox_dir();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap_or_else(|e| die(&e.to_string()));
    let mut total: u64 = list_files().iter().map(|f| f.size).sum();
    for p in paths {
        let Ok(meta) = fs::metadata(&p) else { eprintln!("pasteway: cannot read {}", p.display()); continue };
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(|n| n.trim_start_matches('.').to_string()).filter(|n| !n.is_empty()) else {
            eprintln!("pasteway: skipping {}", p.display());
            continue;
        };
        if !meta.is_file() {
            eprintln!("pasteway: {} is not a regular file", p.display());
        } else if meta.len() > MAX_FILE {
            eprintln!("pasteway: {name} is larger than {} MiB", MAX_FILE >> 20);
        } else if total + meta.len() > MAX_OUTBOX {
            eprintln!("pasteway: the outbox is full ({} MiB), remove files on the phone first", MAX_OUTBOX >> 20);
        } else {
            // never overwrite: name, name-1, name-2 ...
            let mut dest = dir.join(&name);
            let mut n = 0;
            while dest.exists() {
                n += 1;
                dest = dir.join(format!("{n}-{name}"));
            }
            match fs::copy(&p, &dest) {
                Ok(_) => {
                    let _ = fs::set_permissions(&dest, std::os::unix::fs::PermissionsExt::from_mode(0o600));
                    total += meta.len();
                    println!("queued {} ({} KB)", dest.file_name().unwrap().to_string_lossy(), meta.len().div_ceil(1024));
                }
                Err(e) => eprintln!("pasteway: {name}: {e}"),
            }
        }
    }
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
    let mut files_sig: Vec<(String, u64)> = list_files().into_iter().map(|f| (f.name, f.size)).collect();
    loop {
        thread::sleep(Duration::from_millis(700));
        // files queued with `pasteway send` appear on the phone without waiting for a pull
        let sig: Vec<(String, u64)> = list_files().into_iter().map(|f| (f.name, f.size)).collect();
        if sig != files_sig {
            files_sig = sig;
            let mut l = sh.latest.lock().unwrap();
            l.fseq += 1;
            sh.cond.notify_all();
        }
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
    json!({ "seq": l.seq, "text": l.text, "fseq": l.fseq }).to_string()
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
            let body = json!({ "seq": seq, "text": text, "items": history(), "files": files_json() });
            reply(rq, 200, "application/json", body.to_string())
        }
        (Method::Get, p) if p.starts_with("/item/") && is_id(&p[6..]) => match entry(&p[6..]) {
            Some(t) => reply(rq, 200, "text/plain; charset=utf-8", t),
            None => reply(rq, 404, "text/plain", ""),
        },
        (Method::Get, "/files") => reply(rq, 200, "application/json", files_json().to_string()),
        (Method::Get, p) if p.starts_with("/file/") => {
            // only names that are listed in the outbox are served, never a path built from the request
            let want = pct_decode(&p[6..]).unwrap_or_default();
            let Some(f) = list_files().into_iter().find(|f| f.name == want) else {
                return reply(rq, 404, "text/plain", "no such file");
            };
            let Ok(file) = fs::File::open(outbox_dir().join(&f.name)) else {
                return reply(rq, 404, "text/plain", "no such file");
            };
            let r = Response::from_file(file)
                .with_header(header("Content-Type", "application/octet-stream"))
                .with_header(header("Content-Disposition", &format!("attachment; filename*=UTF-8''{}", pct_encode(&f.name))))
                .with_header(header("Cache-Control", "no-store"))
                .with_header(header("X-Content-Type-Options", "nosniff"));
            let _ = rq.respond(r);
        }
        (Method::Get, "/wait") => {
            // long poll: answer once the sequence moves past ?seq=N, or after WAIT
            let seen: Option<u64> = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("seq="))
                .and_then(|v| v.parse().ok());
            let seen_files: Option<u64> = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("fseq="))
                .and_then(|v| v.parse().ok());
            let guard = sh.latest.lock().unwrap();
            // no seq: answer at once with the current one
            let (l, _) = sh
                .cond
                .wait_timeout_while(guard, WAIT, |l| seen == Some(l.seq) && seen_files.is_none_or(|f| f == l.fseq))
                .unwrap();
            let body = latest_json(&l);
            drop(l);
            reply(rq, 200, "application/json", body)
        }
        (Method::Post, "/rmfile") => {
            let mut body = Vec::new();
            let _ = rq.as_reader().take(1024).read_to_end(&mut body);
            let want = String::from_utf8_lossy(&body).into_owned();
            match list_files().into_iter().find(|f| f.name == want) {
                Some(f) => {
                    let _ = fs::remove_file(outbox_dir().join(&f.name));
                    reply(rq, 204, "text/plain", "")
                }
                None => reply(rq, 404, "text/plain", "no such file"),
            }
        }
        (Method::Post, "/send" | "/delete") => {
            let ctype = rq
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .map(|h| h.value.as_str().to_string())
                .unwrap_or_default();
            let mut media = path == "/send" && is_media(&ctype);
            // a file shortcut may label its body "text/plain" or "application/octet-stream", so
            // /send reads up to the media limit and decides from the bytes
            let cap = if path == "/send" { MAX_MEDIA } else { MAX };
            let mut body = Vec::new();
            let _ = rq.as_reader().take(cap as u64 + 1).read_to_end(&mut body);
            if body.is_empty() {
                return reply(rq, 400, "text/plain", "empty body: send the text or file as the raw request body");
            }
            if body.len() > cap {
                return reply(rq, 413, "text/plain", if path == "/send" { "file is larger than 20 MiB" } else { "body is too large" });
            }
            let mut mime = ctype.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            if path == "/send" && !media && std::str::from_utf8(&body).is_err() {
                match sniff_media(&body) {
                    Some(m) => {
                        mime = m.to_string();
                        media = true;
                    }
                    None => return reply(rq, 415, "text/plain", "binary body: send it with an image, video, audio or pdf content type"),
                }
            }
            if path == "/send" && !media && body.len() > MAX {
                return reply(rq, 413, "text/plain", "text is larger than 1 MiB");
            }
            if path == "/send" {
                eprintln!("send: type={} bytes={} media={media}", if mime.is_empty() { "-" } else { &mime }, body.len());
            }
            if media {
                // images and files go straight to the clipboard with their own type; they are not
                // pushed to other pages, which only show text
                if ["image/jpeg", "image/webp", "image/gif"].contains(&mime.as_str()) {
                    if let Some(png) = run("magick", &["-[0]", "png:-"], Some(&body)) {
                        body = png;
                        mime = "image/png".to_string();
                    }
                }
                if !clip_set_bytes(&body, &mime) {
                    return reply(rq, 500, "text/plain", "");
                }
                notify(&format!("received {mime} ({} KB) from phone", body.len().div_ceil(1024)));
                return reply(rq, 204, "text/plain", "");
            }
            let text = String::from_utf8_lossy(&body).into_owned();
            if path == "/delete" {
                // body is a cliphist id; same entry clipmenu would show
                if !is_id(&text) {
                    return reply(rq, 400, "text/plain", "body must be a numeric cliphist id");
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
        latest: Mutex::new(Latest { seq: 0, text: String::new(), fseq: 0 }),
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
        Some("send") => send_files(env::args().skip(2).collect()),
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
            eprintln!("usage: pasteway init|serve|url|pause|resume|toggle|send");
            process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_types() {
        assert!(is_media("image/png"));
        assert!(is_media("Image/JPEG; charset=binary"));
        assert!(is_media("application/pdf"));
        assert!(is_media("video/mp4"));
        // text, forms and unknown types keep the text path
        assert!(!is_media("text/plain"));
        assert!(!is_media("application/x-www-form-urlencoded"));
        assert!(!is_media("application/octet-stream"));
        assert!(!is_media(""));
        assert!(!is_media("image/png\n--type x"));
    }

    #[test]
    fn percent_coding() {
        assert_eq!(pct_decode("a%20b%2Fc").as_deref(), Some("a b/c"));
        assert_eq!(pct_decode("%zz"), None);
        assert_eq!(pct_decode("%4"), None);
        assert_eq!(pct_encode("my file (1).txt"), "my%20file%20%281%29.txt");
        assert_eq!(pct_decode(&pct_encode("naïve é.txt")).as_deref(), Some("naïve é.txt"));
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff_media(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_media(&[0xFF, 0xD8, 0xFF, 0xE0, 0]), Some("image/jpeg"));
        assert_eq!(sniff_media(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_media(b"RIFF\x10\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_media(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(sniff_media(b"RIFF\x10\0\0\0WAVEfmt "), None);
        assert_eq!(sniff_media(b"hello"), None);
        assert_eq!(sniff_media(b""), None);
    }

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
