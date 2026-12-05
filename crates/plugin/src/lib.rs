//! omsi_ibis_mirror — milestone 2 (variables mirrored to phones over a small built-in web server).
//!
//! OMSI calls the exported functions below on its main thread, once per frame
//! per listed variable. They must be tiny: copy the value into shared state and
//! return. All slow work (file I/O, later the network) happens on a separate thread.
//!
//! Interface (from the OMSI plugin docs and openOMSI's PLUGINS.md), all stdcall:
//!   PluginStart(owner)                                  required
//!   PluginFinalize()                                    required
//!   AccessVariable(index: u16, value: *mut f32, write: *mut bool)
//!   AccessSystemVariable(index: u16, value: *mut f32, write: *mut bool)
//!   AccessStringVariable(index: u16, text: *mut u16, write: *mut bool)
//!   AccessTrigger(index: u16, active: *mut bool)
//! `index` is the position in the matching list of the plugin's .opl file.

mod server;

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const OPL_NAME: &str = "omsi_ibis_mirror.opl";
const LOG_NAME: &str = "omsi_ibis_mirror.log";
/// Test channel for milestone 1.5: write trigger names into this file to "press" them.
const CMD_NAME: &str = "omsi_ibis_mirror.cmd";
const INI_NAME: &str = "omsi_ibis_mirror.ini";
/// How many frames a pressed key stays active (rising edge on the first, release after the last).
const PRESS_FRAMES: u8 = 3;
/// Longest string we keep per string variable (characters).
const MAX_STR_CHARS: usize = 512;

// ---------------------------------------------------------------- .opl parsing

/// The lists declared in our .opl file, in file order (the order defines the indexes).
#[derive(Default, Debug)]
pub(crate) struct Lists {
    pub vars: Vec<String>,
    pub strings: Vec<String>,
    pub sysvars: Vec<String>,
    pub triggers: Vec<String>,
}

/// Parses the OPL layout: `[tag]`, then a count, then that many names.
/// Unknown tags (like `[dll]`) are skipped; a missing or bad count just ends the section.
fn parse_opl(text: &str) -> Lists {
    let mut lists = Lists::default();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut pending: Option<&str> = None;
    loop {
        let tag = match pending.take().or_else(|| lines.next()) {
            Some(t) => t,
            None => break,
        };
        let target: Option<&mut Vec<String>> = match tag.to_ascii_lowercase().as_str() {
            "[varlist]" => Some(&mut lists.vars),
            "[stringvarlist]" => Some(&mut lists.strings),
            "[systemvarlist]" => Some(&mut lists.sysvars),
            "[triggers]" => Some(&mut lists.triggers),
            _ => None,
        };
        let Some(target) = target else { continue };
        let Some(count) = lines.next().and_then(|c| c.parse::<usize>().ok()) else {
            continue;
        };
        for _ in 0..count {
            match lines.next() {
                // A new tag before the promised count: the file is short, stop this list.
                Some(l) if l.starts_with('[') => {
                    pending = Some(l);
                    break;
                }
                Some(l) => target.push(l.to_string()),
                None => break,
            }
        }
    }
    lists
}

// ---------------------------------------------------------------- settings (.ini)

/// Optional `omsi_ibis_mirror.ini` next to the DLL. Missing file or bad lines fall back to defaults.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub port: u16,
    /// Empty means no PIN. Letters and digits only, up to 16 characters.
    pub pin: String,
    /// Only accept connections from the local network (private ranges and this PC).
    pub lan_only: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { port: 8765, pin: String::new(), lan_only: true }
    }
}

fn parse_settings(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "port" => {
                if let Ok(p) = value.parse::<u16>() {
                    if p >= 1024 {
                        s.port = p;
                    }
                }
            }
            "pin" => s.pin = value.chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect(),
            "lan_only" => s.lan_only = !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"),
            _ => {}
        }
    }
    s
}

// ----------------------------------------------------------------- shared state

pub(crate) struct State {
    pub lists: Lists,
    /// f32 bit patterns, written by OMSI's callbacks, read by the worker thread.
    pub vars: Vec<AtomicU32>,
    pub sysvars: Vec<AtomicU32>,
    /// Strings change rarely. The callback uses `try_lock` and skips a frame if busy.
    pub strings: Vec<Mutex<String>>,
    /// True once OMSI has called us for that string at least once, even with an empty text.
    /// Tells the phone which strings really exist on the current bus.
    pub str_seen: Vec<AtomicBool>,
    /// Frames left to hold each trigger active; set by the worker, consumed in AccessTrigger.
    pub press: Vec<AtomicU8>,
    /// Trigger indexes waiting to be pressed (from a phone or the .cmd file).
    pub keyq: Mutex<VecDeque<usize>>,
    /// One channel per connected phone; the worker broadcasts changes through them.
    pub subs: Mutex<Vec<mpsc::Sender<String>>>,
    /// Every thread we start, so PluginFinalize can join them before the DLL is unloaded.
    pub threads: Mutex<Vec<JoinHandle<()>>>,
    pub stop: AtomicBool,
    pub dir: PathBuf,
    pub settings: Settings,
}

static STATE: OnceLock<State> = OnceLock::new();

fn new_floats(n: usize) -> Vec<AtomicU32> {
    // NaN marks "never received", so the first real value always shows as a change.
    (0..n).map(|_| AtomicU32::new(f32::NAN.to_bits())).collect()
}

// ----------------------------------------------------------------------- JSON bits

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends `"name":raw` to a JSON object body, with a comma if it is not the first entry.
fn push_kv(buf: &mut String, name: &str, raw: &str) {
    if !buf.is_empty() {
        buf.push(',');
    }
    json_str(buf, name);
    buf.push(':');
    buf.push_str(raw);
}

fn num_map(names: &[String], vals: &[AtomicU32]) -> String {
    let mut o = String::new();
    for (i, a) in vals.iter().enumerate() {
        let v = f32::from_bits(a.load(Ordering::Relaxed));
        if v.is_finite() {
            push_kv(&mut o, &names[i], &format!("{v}"));
        }
    }
    o
}

impl State {
    /// Sends one message to every connected phone; drops phones that have gone away.
    pub(crate) fn broadcast(&self, msg: &str) {
        if let Ok(mut subs) = self.subs.lock() {
            subs.retain(|tx| tx.send(msg.to_string()).is_ok());
        }
    }

    /// Queues a key press by trigger name. False if the name is unknown or the queue is full.
    pub(crate) fn queue_key(&self, name: &str) -> bool {
        let Some(i) = self.lists.triggers.iter().position(|t| t.eq_ignore_ascii_case(name)) else {
            return false;
        };
        match self.keyq.lock() {
            Ok(mut q) if q.len() < 64 => {
                q.push_back(i);
                true
            }
            _ => false,
        }
    }

    /// Everything a phone needs right after connecting.
    pub(crate) fn snapshot_json(&self) -> String {
        let mut keys = String::new();
        for (i, k) in self.lists.triggers.iter().enumerate() {
            if i > 0 {
                keys.push(',');
            }
            json_str(&mut keys, k);
        }
        let vars = num_map(&self.lists.vars, &self.vars);
        let sys = num_map(&self.lists.sysvars, &self.sysvars);
        let mut strs = String::new();
        for (i, m) in self.strings.iter().enumerate() {
            if !self.str_seen[i].load(Ordering::Relaxed) {
                continue; // not on this bus: leave it out so phones can tell
            }
            let cur = m.lock().map(|g| g.clone()).unwrap_or_default();
            let mut raw = String::new();
            json_str(&mut raw, &cur);
            push_kv(&mut strs, &self.lists.strings[i], &raw);
        }
        [
            "{\"t\":\"full\",\"keys\":[",
            keys.as_str(),
            "],\"vars\":{",
            vars.as_str(),
            "},\"sys\":{",
            sys.as_str(),
            "},\"str\":{",
            strs.as_str(),
            "}}",
        ]
        .concat()
    }
}

/// Starts a thread and remembers its handle so PluginFinalize can join it.
pub(crate) fn spawn(state: &'static State, name: &str, f: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = std::thread::Builder::new().name(name.into()).spawn(f) {
        if let Ok(mut list) = state.threads.lock() {
            list.retain(|h| !h.is_finished());
            list.push(handle);
        }
    }
}

/// One-off log line from any thread (used for rare server events).
pub(crate) fn log_line(dir: &Path, msg: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(dir.join(LOG_NAME)) {
        let _ = writeln!(f, "[server  ] {msg}");
    }
}

// -------------------------------------------------------------- locating the DLL

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    pub const FROM_ADDRESS: u32 = 0x4;
    pub const UNCHANGED_REFCOUNT: u32 = 0x2;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetModuleHandleExW(flags: u32, addr: *const c_void, out: *mut *mut c_void) -> i32;
        pub fn GetModuleFileNameW(module: *mut c_void, buf: *mut u16, size: u32) -> u32;
    }
}

/// Folder that holds this DLL (and so our .opl and the log), or the current dir as fallback.
fn dll_dir() -> PathBuf {
    #[cfg(windows)]
    unsafe {
        let mut module: *mut c_void = std::ptr::null_mut();
        let anchor = PluginFinalize as *const c_void;
        if win::GetModuleHandleExW(win::FROM_ADDRESS | win::UNCHANGED_REFCOUNT, anchor, &mut module) != 0 {
            let mut buf = [0u16; 1024];
            let n = win::GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
            if n > 0 && n < buf.len() {
                use std::os::windows::ffi::OsStringExt;
                let p = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
                if let Some(parent) = p.parent() {
                    return parent.to_path_buf();
                }
            }
        }
    }
    PathBuf::from(".")
}

// ------------------------------------------------------------------ worker thread

/// Splits a command file into trigger indexes (case-insensitive) and unknown words.
fn parse_keys(text: &str, triggers: &[String]) -> (Vec<usize>, Vec<String>) {
    let mut found = Vec::new();
    let mut unknown = Vec::new();
    for word in text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
    {
        match triggers.iter().position(|t| t.eq_ignore_ascii_case(word)) {
            Some(i) => found.push(i),
            None => unknown.push(word.to_string()),
        }
    }
    (found, unknown)
}

/// Not OMSI's thread: watches the shared values, logs and broadcasts changes, runs key presses.
fn worker_loop(state: &'static State) {
    let started = Instant::now();
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.dir.join(LOG_NAME))
    else {
        return;
    };
    let cmd_path = state.dir.join(CMD_NAME);
    let _ = writeln!(
        file,
        "--- session start: {} vars, {} string vars, {} system vars, {} triggers",
        state.lists.vars.len(),
        state.lists.strings.len(),
        state.lists.sysvars.len(),
        state.lists.triggers.len()
    );

    let mut last_vars = vec![f32::NAN.to_bits(); state.vars.len()];
    let mut last_sys = vec![f32::NAN; state.sysvars.len()];
    let mut last_str: Vec<String> = vec![String::new(); state.strings.len()];
    let mut last_seen = vec![false; state.strings.len()];
    let mut tick: u64 = 0;

    // One tick = 50 ms (20 updates per second to phones).
    // The command file is read every 250 ms, one queued key is pressed every 150 ms.
    while !state.stop.load(Ordering::Relaxed) {
        let t = started.elapsed().as_secs_f32();
        let (mut dv, mut ds, mut dstr) = (String::new(), String::new(), String::new());

        for (i, a) in state.vars.iter().enumerate() {
            let bits = a.load(Ordering::Relaxed);
            if bits != last_vars[i] {
                last_vars[i] = bits;
                let v = f32::from_bits(bits);
                let _ = writeln!(file, "[{t:8.2}] var    {} = {v}", state.lists.vars[i]);
                if v.is_finite() {
                    push_kv(&mut dv, &state.lists.vars[i], &format!("{v}"));
                }
            }
        }
        // System variables like Time change every frame: only report changes of 1.0 or more.
        for (i, a) in state.sysvars.iter().enumerate() {
            let cur = f32::from_bits(a.load(Ordering::Relaxed));
            if cur.is_nan() {
                continue;
            }
            if last_sys[i].is_nan() || (cur - last_sys[i]).abs() >= 1.0 {
                last_sys[i] = cur;
                let _ = writeln!(file, "[{t:8.2}] sysvar {} = {cur}", state.lists.sysvars[i]);
                if cur.is_finite() {
                    push_kv(&mut ds, &state.lists.sysvars[i], &format!("{cur}"));
                }
            }
        }
        for (i, m) in state.strings.iter().enumerate() {
            // A blocking lock is fine here: this is not OMSI's thread.
            let cur = m.lock().map(|g| g.clone()).unwrap_or_default();
            let seen = state.str_seen[i].load(Ordering::Relaxed);
            // Also report a string the first time it exists, even if it is empty.
            if cur != last_str[i] || (seen && !last_seen[i]) {
                last_seen[i] = seen;
                let _ = writeln!(file, "[{t:8.2}] string {} = {cur:?}", state.lists.strings[i]);
                let mut raw = String::new();
                json_str(&mut raw, &cur);
                push_kv(&mut dstr, &state.lists.strings[i], &raw);
                last_str[i] = cur;
            }
        }
        if !(dv.is_empty() && ds.is_empty() && dstr.is_empty()) {
            let msg = [
                "{\"t\":\"d\",\"vars\":{",
                dv.as_str(),
                "},\"sys\":{",
                ds.as_str(),
                "},\"str\":{",
                dstr.as_str(),
                "}}",
            ]
            .concat();
            state.broadcast(&msg);
        }

        if tick % 5 == 0 {
            // Test channel: trigger names written to the .cmd file are queued, then the file is removed.
            if let Ok(text) = std::fs::read_to_string(&cmd_path) {
                let _ = std::fs::remove_file(&cmd_path);
                let (keys, unknown) = parse_keys(&text, &state.lists.triggers);
                if let Ok(mut q) = state.keyq.lock() {
                    for i in keys {
                        if q.len() < 64 {
                            q.push_back(i);
                        }
                    }
                }
                for word in unknown {
                    let _ = writeln!(file, "[{t:8.2}] key    unknown trigger {word:?} (not in [triggers])");
                }
            }
            let _ = file.flush();
        }

        if tick % 3 == 0 {
            let next = state.keyq.lock().ok().and_then(|mut q| q.pop_front());
            if let Some(i) = next {
                state.press[i].store(PRESS_FRAMES, Ordering::Relaxed);
                let _ = writeln!(file, "[{t:8.2}] key    press {}", state.lists.triggers[i]);
            }
        }

        std::thread::sleep(Duration::from_millis(50));
        tick += 1;
    }

    // Which listed names never delivered anything? Those do not exist on this bus.
    let never_vars: Vec<&str> = state
        .vars
        .iter()
        .enumerate()
        .filter(|(_, a)| a.load(Ordering::Relaxed) == f32::NAN.to_bits())
        .map(|(i, _)| state.lists.vars[i].as_str())
        .collect();
    let never_strs: Vec<&str> = state
        .str_seen
        .iter()
        .enumerate()
        .filter(|(_, seen)| !seen.load(Ordering::Relaxed))
        .map(|(i, _)| state.lists.strings[i].as_str())
        .collect();
    let _ = writeln!(file, "--- never received a value: vars {never_vars:?}; strings (never called) {never_strs:?}");
    let _ = writeln!(file, "--- session end");
    let _ = file.flush();
}

// ------------------------------------------------------------------ OMSI exports

/// `owner` is a Delphi TComponent in real OMSI and nil under openOMSI. We never touch it.
#[unsafe(no_mangle)]
pub extern "system" fn PluginStart(_owner: *mut c_void) {
    let dir = dll_dir();
    let lists = std::fs::read_to_string(dir.join(OPL_NAME))
        .map(|t| parse_opl(&t))
        .unwrap_or_default();
    let settings = std::fs::read_to_string(dir.join(INI_NAME))
        .map(|t| parse_settings(&t))
        .unwrap_or_default();
    let _ = init(dir, lists, settings);
}

/// Builds the shared state and starts the worker and server threads. Used by the plugin and the simulator.
fn init(dir: PathBuf, lists: Lists, settings: Settings) -> Option<&'static State> {
    if STATE.get().is_some() {
        return None;
    }
    let state = State {
        vars: new_floats(lists.vars.len()),
        sysvars: new_floats(lists.sysvars.len()),
        strings: (0..lists.strings.len()).map(|_| Mutex::new(String::new())).collect(),
        str_seen: (0..lists.strings.len()).map(|_| AtomicBool::new(false)).collect(),
        press: (0..lists.triggers.len()).map(|_| AtomicU8::new(0)).collect(),
        keyq: Mutex::new(VecDeque::new()),
        subs: Mutex::new(Vec::new()),
        threads: Mutex::new(Vec::new()),
        stop: AtomicBool::new(false),
        dir,
        settings,
        lists,
    };
    STATE.set(state).ok()?;
    let state: &'static State = STATE.get()?;
    spawn(state, "ibis-mirror-worker", move || worker_loop(state));
    server::start(state);
    Some(state)
}

#[unsafe(no_mangle)]
pub extern "system" fn PluginFinalize() {
    if let Some(state) = STATE.get() {
        state.stop.store(true, Ordering::Relaxed);
        // Join every thread we started: none may still run when OMSI unloads this DLL.
        loop {
            let next = state.threads.lock().ok().and_then(|mut t| t.pop());
            match next {
                Some(h) => {
                    let _ = h.join();
                }
                None => break,
            }
        }
    }
}

/// Called every frame for each entry of `[varlist]` while the player drives a vehicle.
///
/// # Safety
/// OMSI passes valid pointers; we still null-check.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AccessVariable(index: u16, value: *mut f32, write: *mut bool) {
    let Some(state) = STATE.get() else { return };
    if value.is_null() {
        return;
    }
    if let Some(slot) = state.vars.get(index as usize) {
        slot.store(unsafe { *value }.to_bits(), Ordering::Relaxed);
    }
    if !write.is_null() {
        unsafe { *write = false }; // milestone 1 is read-only
    }
}

/// Called every frame for each entry of `[systemvarlist]` (clock, weather, ...).
///
/// # Safety
/// OMSI passes valid pointers; we still null-check.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AccessSystemVariable(index: u16, value: *mut f32, write: *mut bool) {
    let Some(state) = STATE.get() else { return };
    if value.is_null() {
        return;
    }
    if let Some(slot) = state.sysvars.get(index as usize) {
        slot.store(unsafe { *value }.to_bits(), Ordering::Relaxed);
    }
    if !write.is_null() {
        unsafe { *write = false };
    }
}

/// Called every frame for each entry of `[stringvarlist]`.
/// `text` is a NUL-terminated UTF-16 buffer sized for the *current* text only
/// (per openOMSI's docs), so we only ever read it, never write past its end.
///
/// # Safety
/// OMSI passes a valid NUL-terminated buffer; we bound the read anyway.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AccessStringVariable(index: u16, text: *const u16, write: *mut bool) {
    let Some(state) = STATE.get() else { return };
    if !write.is_null() {
        unsafe { *write = false };
    }
    if text.is_null() {
        return;
    }
    let Some(slot) = state.strings.get(index as usize) else { return };
    state.str_seen[index as usize].store(true, Ordering::Relaxed);

    // Read up to the terminator, with a hard cap so a bad buffer can't run away.
    let mut len = 0usize;
    while len < MAX_STR_CHARS && unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let units = unsafe { std::slice::from_raw_parts(text, len) };

    // Never block OMSI's thread: if the logger holds the lock, skip this frame.
    if let Ok(mut guard) = slot.try_lock() {
        let new = String::from_utf16_lossy(units);
        if *guard != new {
            *guard = new;
        }
    }
}

/// Uses up one frame of a pending key press. True while the key should read as pressed.
/// A compare-exchange loop instead of `fetch_update`, which newer Rust versions renamed.
fn take_press(p: &AtomicU8) -> bool {
    let mut cur = p.load(Ordering::Relaxed);
    while cur > 0 {
        match p.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

/// Called every frame for each entry of `[triggers]`. A key press is `active = true`
/// for PRESS_FRAMES frames (OMSI fires the trigger on the rising edge), then false.
///
/// # Safety
/// OMSI passes a valid pointer; we null-check.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn AccessTrigger(index: u16, active: *mut bool) {
    if active.is_null() {
        return;
    }
    let on = STATE
        .get()
        .and_then(|st| st.press.get(index as usize))
        .map(take_press)
        .unwrap_or(false);
    unsafe { *active = on };
}

// ------------------------------------------------------------------ replay (simulator)

enum Kind {
    Var,
    Sys,
    Str,
}

struct Event {
    t: f32,
    kind: Kind,
    name: String,
    num: f32,
    text: String,
}

/// Undoes Rust's `{:?}` string escaping, which is how the log writes string values.
fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some('u') => {
                if it.next() == Some('{') {
                    let mut hex = String::new();
                    for h in it.by_ref() {
                        if h == '}' {
                            break;
                        }
                        hex.push(h);
                    }
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
            }
            Some(other) => out.push(other), // covers \\ \" \'
            None => {}
        }
    }
    out
}

/// Reads the change lines of a session log. Everything else (key presses, headers) is skipped.
fn parse_log(log: &str) -> Vec<Event> {
    let mut out = Vec::new();
    for line in log.lines() {
        let Some(rest) = line.strip_prefix('[') else { continue };
        let Some((time, rest)) = rest.split_once(']') else { continue };
        let Ok(t) = time.trim().parse::<f32>() else { continue };
        let Some((kind, rest)) = rest.trim_start().split_once(char::is_whitespace) else { continue };
        let Some((name, value)) = rest.trim_start().split_once(" = ") else { continue };
        let value = value.trim_end();
        let ev = match kind {
            "var" | "sysvar" => {
                let Ok(num) = value.parse::<f32>() else { continue };
                let kind = if kind == "var" { Kind::Var } else { Kind::Sys };
                Event { t, kind, name: name.to_string(), num, text: String::new() }
            }
            "string" => {
                let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else { continue };
                Event { t, kind: Kind::Str, name: name.to_string(), num: 0.0, text: unescape(inner) }
            }
            _ => continue,
        };
        out.push(ev);
    }
    out
}

fn apply(state: &State, ev: &Event) {
    match ev.kind {
        Kind::Var => {
            if let Some(i) = state.lists.vars.iter().position(|n| *n == ev.name) {
                state.vars[i].store(ev.num.to_bits(), Ordering::Relaxed);
            }
        }
        Kind::Sys => {
            if let Some(i) = state.lists.sysvars.iter().position(|n| *n == ev.name) {
                state.sysvars[i].store(ev.num.to_bits(), Ordering::Relaxed);
            }
        }
        Kind::Str => {
            if let Some(i) = state.lists.strings.iter().position(|n| *n == ev.name) {
                state.str_seen[i].store(true, Ordering::Relaxed);
                if let Ok(mut g) = state.strings[i].lock() {
                    *g = ev.text.clone();
                }
            }
        }
    }
}

/// In OMSI, AccessTrigger consumes key presses. The simulator just reports them.
fn drain_presses(state: &State) {
    for (i, p) in state.press.iter().enumerate() {
        if p.swap(0, Ordering::Relaxed) > 0 {
            println!("key pressed on the phone: {}", state.lists.triggers[i]);
        }
    }
}

/// Replays a session log through the real worker and web server, without OMSI.
/// Used by the `simulator` binary; blocks until the process is stopped.
#[doc(hidden)]
pub fn simulate(opl: &str, log: &str, speed: f32, looping: bool, ini: &str) {
    let dir = std::env::temp_dir().join("omsi-ibis-mirror-sim");
    let _ = std::fs::create_dir_all(&dir);
    let settings = parse_settings(ini);
    let port = settings.port;
    let Some(state) = init(dir, parse_opl(opl), settings) else {
        eprintln!("Could not start (already running?)");
        return;
    };
    let events = parse_log(log);
    let speed = speed.max(0.01);
    println!("Replaying {} events at x{speed}{}.", events.len(), if looping { ", looping" } else { "" });
    println!("Open http://localhost:{port}/ on this PC, or http://{}:{port}/ on a phone.", server::lan_ip().unwrap_or_else(|| "<PC-IP>".into()));

    loop {
        let t0 = Instant::now();
        for ev in &events {
            let due = Duration::from_secs_f32(ev.t / speed);
            while t0.elapsed() < due {
                drain_presses(state);
                std::thread::sleep(Duration::from_millis(10));
            }
            apply(state, ev);
        }
        if !looping {
            break;
        }
        for _ in 0..100 {
            drain_presses(state);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    println!("Replay finished. The last state stays on screen. Press Ctrl+C to quit.");
    loop {
        drain_presses(state);
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_sections_in_order() {
        let opl = "comment line\n[dll]\nomsi_ibis_mirror.dll\n\n[varlist]\n2\nVelocity\ndoor_0\n\n\
                   [stringvarlist]\n1\nIBIS\n[systemvarlist]\n1\nTime\n[triggers]\n0\n";
        let l = parse_opl(opl);
        assert_eq!(l.vars, ["Velocity", "door_0"]);
        assert_eq!(l.strings, ["IBIS"]);
        assert_eq!(l.sysvars, ["Time"]);
        assert!(l.triggers.is_empty());
    }

    #[test]
    fn short_list_does_not_swallow_next_section() {
        let l = parse_opl("[varlist]\n3\nVelocity\n[stringvarlist]\n1\nIBIS\n");
        assert_eq!(l.vars, ["Velocity"]);
        assert_eq!(l.strings, ["IBIS"]);
    }

    #[test]
    fn command_words_map_to_trigger_indexes() {
        let names: Vec<String> = ["IBIS_0", "IBIS_7", "IBIS_eingabe"].map(String::from).to_vec();
        let (keys, unknown) = parse_keys("ibis_7, IBIS_0\nIBIS_eingabe nope", &names);
        assert_eq!(keys, [1, 0, 2]);
        assert_eq!(unknown, ["nope"]);
    }

    #[test]
    fn json_strings_are_escaped() {
        let mut o = String::new();
        json_str(&mut o, "a\"b\\c\nd");
        assert_eq!(o, "\"a\\\"b\\\\c\\u000ad\"");
    }

    #[test]
    fn kv_pairs_get_commas() {
        let mut o = String::new();
        push_kv(&mut o, "a", "1");
        push_kv(&mut o, "b", "\"x\"");
        assert_eq!(o, "\"a\":1,\"b\":\"x\"");
    }

    #[test]
    fn settings_defaults_and_overrides() {
        let d = parse_settings("");
        assert_eq!((d.port, d.pin.as_str(), d.lan_only), (8765, "", true));
        let s = parse_settings("# comment\nPort = 9000\npin = ab-12 !\nlan_only = false\nnonsense\n");
        assert_eq!((s.port, s.pin.as_str(), s.lan_only), (9000, "ab12", false));
        // ports below 1024 and unparsable ports are ignored
        assert_eq!(parse_settings("port=80").port, 8765);
        assert_eq!(parse_settings("port=abc").port, 8765);
    }

    #[test]
    fn log_lines_are_parsed_for_replay() {
        let log = "--- session start: 1 vars\n\
                   [    0.31] var    IBIS_mode = 0\n\
                   [    1.50] sysvar Time = 43800.15\n\
                   [    2.00] string IBIS = \"E.-Dorf \\\"Test\\\" @076\"\n\
                   [    2.10] key    press IBIS_7\n\
                   [server  ] phone connected\n";
        let ev = parse_log(log);
        assert_eq!(ev.len(), 3);
        assert_eq!((ev[0].name.as_str(), ev[0].num), ("IBIS_mode", 0.0));
        assert_eq!(ev[1].t, 1.5);
        assert_eq!(ev[2].text, "E.-Dorf \"Test\" @076");
    }

    #[test]
    fn unescape_handles_unicode_and_quotes() {
        assert_eq!(unescape("a\\u{e9}b\\n"), "a\u{e9}b\n");
    }
}
