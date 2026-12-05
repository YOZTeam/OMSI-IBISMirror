//! Tiny built-in web server, std only: serves the phone page over HTTP and live data over
//! WebSocket on the same port. Each phone gets its own thread; all threads are registered
//! in `State::threads` so PluginFinalize can join them before the DLL is unloaded.

use crate::State;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

const INDEX_HTML: &str = include_str!("../web/index.html");
/// Shipped with the DLL so the MAN buses work even without an ibis-profiles folder.
const BUILTIN_PROFILE: &str = include_str!("../../../profiles/man-ibis.json");
const BUILTIN_PROFILE_FILE: &str = "man-ibis.json";
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Page for the PC itself (never served to phones, it shows the PIN).
const CONNECT_HTML: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>IBIS mirror: connect a phone</title>
<style>
body{font:16px/1.5 system-ui,sans-serif;background:#cfc9b8;color:#2b2b27;margin:0;padding:32px;display:flex;justify-content:center}
main{max-width:34rem}h1{font-size:1.4rem;margin:0 0 .6rem}
.url{display:block;font:600 1.5rem/1.3 ui-monospace,Consolas,monospace;background:#c9d18c;color:#1f2a12;padding:14px 16px;border-radius:6px;margin:14px 0;word-break:break-all;text-decoration:none}
button{font:inherit;padding:9px 16px;border:0;border-radius:6px;background:#2e3132;color:#ece7d8;cursor:pointer}
button:focus-visible,a:focus-visible{outline:3px solid #1f5f9a;outline-offset:2px}
p{margin:.5rem 0}small{color:#5b584c}
</style></head><body><main>
<h1>Open this address on your phone</h1>
<a class="url" id="u" href="__URL__">__URL__</a>
<button id="c" type="button">Copy address</button>
<p>Phones connected now: __COUNT__</p>
<p><small>The phone and this PC must be on the same Wi-Fi. If Windows asked about the firewall, allow private networks.
If the address does not load, check this PC's address with <code>ipconfig</code> and use that instead.</small></p>
<p><a href="/">Open the IBIS page on this PC</a></p>
</main><script>
document.getElementById("c").onclick=async function(){try{await navigator.clipboard.writeText("__URL__");this.textContent="Copied"}catch{this.textContent="Copy failed: select the address and copy it"}};
</script></body></html>"#;

pub(crate) fn start(state: &'static State) {
    crate::spawn(state, "ibis-mirror-http", move || accept_loop(state));
}

/// The PC's address on the local network. Connecting a UDP socket sends nothing;
/// it only makes the OS pick the outgoing interface.
pub(crate) fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

/// Loopback, private and link-local addresses: this PC and the home network.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

fn accept_loop(state: &'static State) {
    let port = state.settings.port;
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(l) => l,
        Err(e) => {
            crate::log_line(
                &state.dir,
                &format!("cannot listen on port {port}: {e}. Change `port=` in omsi_ibis_mirror.ini."),
            );
            return;
        }
    };
    let _ = listener.set_nonblocking(true);
    let ip = lan_ip().unwrap_or_else(|| "<PC-IP>".into());
    let pin = if state.settings.pin.is_empty() { String::new() } else { format!("?pin={}", state.settings.pin) };
    crate::log_line(&state.dir, &format!("phone address: http://{ip}:{port}/{pin}"));
    crate::log_line(&state.dir, &format!("on this PC, open http://localhost:{port}/connect for the address and a copy button"));

    while !state.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                if state.settings.lan_only && !is_local(peer.ip()) {
                    continue; // dropped: not on the local network
                }
                let _ = stream.set_nonblocking(false);
                let peer_ip = peer.ip();
                crate::spawn(state, "ibis-mirror-conn", move || handle(stream, peer_ip, state));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

// ---------------------------------------------------------------- HTTP

fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 8192 {
            return None;
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v)
}

fn handle(mut stream: TcpStream, peer: IpAddr, state: &'static State) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_nodelay(true);
    let Some(head) = read_head(&mut stream) else { return };

    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if method != "GET" {
        return respond(&mut stream, "405 Method Not Allowed", "text/plain", "GET only");
    }

    match path {
        "/ws" => {
            let pin = &state.settings.pin;
            if !pin.is_empty() && query_param(query, "pin") != Some(pin.as_str()) {
                return respond(&mut stream, "403 Forbidden", "text/plain", "Wrong or missing PIN");
            }
            let Some(key) = header(&head, "Sec-WebSocket-Key") else {
                return respond(&mut stream, "400 Bad Request", "text/plain", "WebSocket key missing");
            };
            let accept = accept_key(key);
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if stream.write_all(reply.as_bytes()).is_ok() {
                ws_session(stream, state);
            }
        }
        "/connect" => {
            if !peer.is_loopback() {
                return respond(&mut stream, "403 Forbidden", "text/plain", "Open this page on the PC that runs OMSI");
            }
            let port = state.settings.port;
            let ip = lan_ip().unwrap_or_else(|| "PC-IP".into());
            let pin = if state.settings.pin.is_empty() { String::new() } else { format!("?pin={}", state.settings.pin) };
            let count = state.subs.lock().map(|s| s.len()).unwrap_or(0);
            let body = CONNECT_HTML
                .replace("__URL__", &format!("http://{ip}:{port}/{pin}"))
                .replace("__COUNT__", &count.to_string());
            respond(&mut stream, "200 OK", "text/html; charset=utf-8", &body);
        }
        "/api/profiles" => {
            let body = profiles_json(&state.dir);
            respond(&mut stream, "200 OK", "application/json; charset=utf-8", &body);
        }
        "/" | "/index.html" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML),
        _ => respond(&mut stream, "404 Not Found", "text/plain", "Not found"),
    }
}

/// Profiles are plain JSON files that only the phone's browser parses. The plugin hands the raw text over
/// as `{"files":[{"name":..,"builtin":..,"text":".."}]}`, so a broken file can only break itself.
/// A file in `ibis-profiles/` with the built-in's name replaces the built-in.
fn profiles_json(dir: &std::path::Path) -> String {
    const MAX_FILES: usize = 32;
    const MAX_BYTES: u64 = 256 * 1024;
    let mut files: Vec<(String, String, bool)> = Vec::new(); // name, text, builtin
    if let Ok(entries) = std::fs::read_dir(dir.join("ibis-profiles")) {
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
            .collect();
        paths.sort();
        for path in paths.into_iter().take(MAX_FILES) {
            let small = std::fs::metadata(&path).map(|m| m.len() <= MAX_BYTES).unwrap_or(false);
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let (true, Ok(text)) = (small, std::fs::read_to_string(&path)) {
                files.push((name, text, false));
            }
        }
    }
    if !files.iter().any(|(n, _, _)| n.eq_ignore_ascii_case(BUILTIN_PROFILE_FILE)) {
        files.insert(0, (BUILTIN_PROFILE_FILE.to_string(), BUILTIN_PROFILE.to_string(), true));
    }

    let mut out = String::from("{\"files\":[");
    for (i, (name, text, builtin)) in files.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        crate::json_str(&mut out, name);
        out.push_str(&format!(",\"builtin\":{builtin},\"text\":"));
        crate::json_str(&mut out, text);
        out.push('}');
    }
    out.push_str("]}");
    out
}

// ---------------------------------------------------------------- WebSocket session

fn ws_session(mut stream: TcpStream, state: &'static State) {
    let (tx, rx) = mpsc::channel::<String>();
    // Subscribe first, then send the snapshot, so no change falls between the two.
    match state.subs.lock() {
        Ok(mut subs) => subs.push(tx),
        Err(_) => return,
    }
    crate::log_line(&state.dir, "phone connected");
    if send_frame(&mut stream, 0x1, state.snapshot_json().as_bytes()).is_err() {
        return;
    }

    let poll = Some(Duration::from_millis(40));
    let _ = stream.set_read_timeout(poll);
    let mut probe = [0u8; 1];
    while !state.stop.load(Ordering::Relaxed) {
        // peek() waits at most 40 ms, so outgoing updates are delayed by at most that.
        match stream.peek(&mut probe) {
            Ok(0) => break,
            Ok(_) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let frame = read_frame(&mut stream);
                let _ = stream.set_read_timeout(poll);
                match frame {
                    Some((0x1, payload)) => {
                        let text = String::from_utf8_lossy(&payload);
                        if let Some(name) = text.strip_prefix("key ") {
                            if !state.queue_key(name.trim()) {
                                crate::log_line(&state.dir, &format!("key {:?} refused (unknown or queue full)", name.trim()));
                            }
                        }
                    }
                    Some((0x9, payload)) => {
                        if send_frame(&mut stream, 0xA, &payload).is_err() {
                            break;
                        }
                    }
                    Some((0x8, _)) | None => break,
                    Some(_) => {}
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
        while let Ok(msg) = rx.try_recv() {
            if send_frame(&mut stream, 0x1, msg.as_bytes()).is_err() {
                crate::log_line(&state.dir, "phone disconnected");
                return;
            }
        }
    }
    crate::log_line(&state.dir, "phone disconnected");
}

fn send_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    stream.write_all(&encode_frame(opcode, payload))
}

/// Server-to-client frames are never masked.
fn encode_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 10);
    f.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => f.push(n as u8),
        n if n <= 0xFFFF => {
            f.push(126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    f.extend_from_slice(payload);
    f
}

/// Reads one client frame. Only short, unfragmented, masked frames are accepted:
/// that is all a keypad needs. Anything else ends the session.
fn read_frame(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    stream.read_exact(&mut h).ok()?;
    let opcode = h[0] & 0x0F;
    let fin = h[0] & 0x80 != 0;
    let masked = h[1] & 0x80 != 0;
    let mut len = (h[1] & 0x7F) as u64;
    if len == 126 {
        let mut b = [0u8; 2];
        stream.read_exact(&mut b).ok()?;
        len = u16::from_be_bytes(b) as u64;
    } else if len == 127 {
        let mut b = [0u8; 8];
        stream.read_exact(&mut b).ok()?;
        len = u64::from_be_bytes(b);
    }
    if !fin || !masked || len > 4096 {
        return None;
    }
    let mut mask = [0u8; 4];
    stream.read_exact(&mut mask).ok()?;
    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload).ok()?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Some((opcode, payload))
}

// ---------------------------------------------------------------- handshake maths (RFC 6455)

fn accept_key(client_key: &str) -> String {
    base64(&sha1(format!("{client_key}{WS_GUID}").as_bytes()))
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k): (u32, u32) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let b1 = *c.get(1).unwrap_or(&0) as u32;
        let b2 = *c.get(2).unwrap_or(&0) as u32;
        let n = ((c[0] as u32) << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vectors() {
        let hex = |d: [u8; 20]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn websocket_accept_key_matches_rfc_6455_example() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn frames_encode_with_the_right_length_header() {
        assert_eq!(encode_frame(0x1, b"hi"), [0x81, 2, b'h', b'i']);
        let long = vec![b'x'; 200];
        let f = encode_frame(0x1, &long);
        assert_eq!(&f[..4], &[0x81, 126, 0, 200]);
        assert_eq!(f.len(), 204);
    }

    #[test]
    fn header_lookup_ignores_case() {
        let head = "GET /ws HTTP/1.1\r\nHost: x\r\nsec-websocket-key: abc==\r\n\r\n";
        assert_eq!(header(head, "Sec-WebSocket-Key"), Some("abc=="));
        assert_eq!(header(head, "Origin"), None);
    }

    #[test]
    fn local_network_check() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for ok in ["127.0.0.1", "192.168.1.20", "10.0.0.5", "172.16.3.4", "169.254.1.1", "::1", "fd00::1", "fe80::1"] {
            assert!(is_local(ip(ok)), "{ok} should count as local");
        }
        for bad in ["8.8.8.8", "100.64.0.1", "2001:db8::1"] {
            assert!(!is_local(ip(bad)), "{bad} should not count as local");
        }
    }

    #[test]
    fn query_parameters_are_found_by_name() {
        assert_eq!(query_param("pin=ab12&x=1", "pin"), Some("ab12"));
        assert_eq!(query_param("x=1&pin=ab12", "pin"), Some("ab12"));
        assert_eq!(query_param("", "pin"), None);
    }

    #[test]
    fn builtin_profile_is_listed_and_overridable() {
        let dir = std::env::temp_dir().join("omsi-ibis-mirror-test-profiles");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ibis-profiles")).unwrap();

        let plain = profiles_json(&dir);
        assert!(plain.starts_with("{\"files\":[{\"name\":\"man-ibis.json\",\"builtin\":true"));

        std::fs::write(dir.join("ibis-profiles").join("MAN-IBIS.JSON"), "{\"id\":\"mine\"}").unwrap();
        std::fs::write(dir.join("ibis-profiles").join("other.json"), "{ not json").unwrap();
        std::fs::write(dir.join("ibis-profiles").join("readme.txt"), "ignored").unwrap();
        let both = profiles_json(&dir);
        assert!(both.contains("\"builtin\":false"));
        assert!(!both.contains("\"builtin\":true"), "the user's file replaces the built-in");
        assert!(both.contains("other.json") && !both.contains("readme.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
