//! omsi_ibis_mirror — milestone 1.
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

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const OPL_NAME: &str = "omsi_ibis_mirror.opl";
const LOG_NAME: &str = "omsi_ibis_mirror.log";
/// Test channel for milestone 1.5: write trigger names into this file to "press" them.
const CMD_NAME: &str = "omsi_ibis_mirror.cmd";
/// How many frames a pressed key stays active (rising edge on the first, release after the last).
const PRESS_FRAMES: u8 = 3;
/// Longest string we keep per string variable (characters).
const MAX_STR_CHARS: usize = 512;

// ---------------------------------------------------------------- .opl parsing

/// The lists declared in our .opl file, in file order (the order defines the indexes).
#[derive(Default, Debug)]
struct Lists {
    vars: Vec<String>,
    strings: Vec<String>,
    sysvars: Vec<String>,
    triggers: Vec<String>,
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

// ----------------------------------------------------------------- shared state

struct State {
    lists: Lists,
    /// f32 bit patterns, written by OMSI's callbacks, read by the logger thread.
    vars: Vec<AtomicU32>,
    sysvars: Vec<AtomicU32>,
    /// Strings change rarely. The callback uses `try_lock` and skips a frame if busy.
    strings: Vec<Mutex<String>>,
    /// Frames left to hold each trigger active; set by the logger thread, consumed in AccessTrigger.
    press: Vec<AtomicU8>,
    stop: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
    dir: PathBuf,
}

static STATE: OnceLock<State> = OnceLock::new();

fn new_floats(n: usize) -> Vec<AtomicU32> {
    // NaN marks "never received", so the first real value always shows as a change.
    (0..n).map(|_| AtomicU32::new(f32::NAN.to_bits())).collect()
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

// ------------------------------------------------------------------ logger thread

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

fn logger_loop(state: &'static State) {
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
    let mut str_seen = vec![false; state.strings.len()];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut tick: u64 = 0;

    // One tick = 50 ms. Logging and the command file every 250 ms, one key press every 150 ms.
    while !state.stop.load(Ordering::Relaxed) {
        let t = started.elapsed().as_secs_f32();

        if tick % 5 == 0 {
            for (i, a) in state.vars.iter().enumerate() {
                let bits = a.load(Ordering::Relaxed);
                if bits != last_vars[i] {
                    last_vars[i] = bits;
                    let _ = writeln!(file, "[{t:8.2}] var    {} = {}", state.lists.vars[i], f32::from_bits(bits));
                }
            }
            // System variables like Time change every frame: log only changes of 1.0 or more.
            for (i, a) in state.sysvars.iter().enumerate() {
                let cur = f32::from_bits(a.load(Ordering::Relaxed));
                if cur.is_nan() {
                    continue;
                }
                if last_sys[i].is_nan() || (cur - last_sys[i]).abs() >= 1.0 {
                    last_sys[i] = cur;
                    let _ = writeln!(file, "[{t:8.2}] sysvar {} = {cur}", state.lists.sysvars[i]);
                }
            }
            for (i, m) in state.strings.iter().enumerate() {
                // A blocking lock is fine here: this is not OMSI's thread.
                let cur = m.lock().map(|g| g.clone()).unwrap_or_default();
                if !cur.is_empty() {
                    str_seen[i] = true;
                }
                if cur != last_str[i] {
                    let _ = writeln!(file, "[{t:8.2}] string {} = {cur:?}", state.lists.strings[i]);
                    last_str[i] = cur;
                }
            }

            // Test channel: trigger names written to the .cmd file are queued, then the file is removed.
            if let Ok(text) = std::fs::read_to_string(&cmd_path) {
                let _ = std::fs::remove_file(&cmd_path);
                let (keys, unknown) = parse_keys(&text, &state.lists.triggers);
                queue.extend(keys);
                for word in unknown {
                    let _ = writeln!(file, "[{t:8.2}] key    unknown trigger {word:?} (not in [triggers])");
                }
            }
            let _ = file.flush();
        }

        if tick % 3 == 0 {
            if let Some(i) = queue.pop_front() {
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
    let never_strs: Vec<&str> = str_seen
        .iter()
        .enumerate()
        .filter(|(_, seen)| !**seen)
        .map(|(i, _)| state.lists.strings[i].as_str())
        .collect();
    let _ = writeln!(file, "--- never received a value: vars {never_vars:?}; strings (never non-empty) {never_strs:?}");
    let _ = writeln!(file, "--- session end");
    let _ = file.flush();
}

// ------------------------------------------------------------------ OMSI exports

/// `owner` is a Delphi TComponent in real OMSI and nil under openOMSI. We never touch it.
#[unsafe(no_mangle)]
pub extern "system" fn PluginStart(_owner: *mut c_void) {
    if STATE.get().is_some() {
        return;
    }
    let dir = dll_dir();
    let lists = std::fs::read_to_string(dir.join(OPL_NAME))
        .map(|t| parse_opl(&t))
        .unwrap_or_default();

    let state = State {
        vars: new_floats(lists.vars.len()),
        sysvars: new_floats(lists.sysvars.len()),
        strings: (0..lists.strings.len()).map(|_| Mutex::new(String::new())).collect(),
        press: (0..lists.triggers.len()).map(|_| AtomicU8::new(0)).collect(),
        lists,
        stop: AtomicBool::new(false),
        thread: Mutex::new(None),
        dir,
    };
    if STATE.set(state).is_err() {
        return;
    }
    let state: &'static State = STATE.get().unwrap();
    if let Ok(handle) = std::thread::Builder::new()
        .name("ibis-mirror-log".into())
        .spawn(move || logger_loop(state))
    {
        if let Ok(mut slot) = state.thread.lock() {
            *slot = Some(handle);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn PluginFinalize() {
    if let Some(state) = STATE.get() {
        state.stop.store(true, Ordering::Relaxed);
        let handle = state.thread.lock().ok().and_then(|mut s| s.take());
        if let Some(h) = handle {
            let _ = h.join();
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
        .map(|p| p.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok())
        .unwrap_or(false);
    unsafe { *active = on };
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
}
