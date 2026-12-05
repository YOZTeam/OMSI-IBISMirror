//! Replays an `omsi_ibis_mirror.log` through the real worker and web server, without OMSI.
//! Use it to develop the phone page or a profile, or to show the project to someone.

use std::path::{Path, PathBuf};

fn usage() {
    println!(
        "Usage: simulator <log file> [--opl <file>] [--ini <file>] [--speed <factor>] [--loop]\n\n\
         <log file>   an omsi_ibis_mirror.log written by the plugin\n\
         --opl        variable lists to use (default: omsi_ibis_mirror.opl next to the log,\n\
         \x20            else plugin/omsi_ibis_mirror.opl)\n\
         --ini        optional settings file (port, pin, lan_only)\n\
         --speed      replay speed, 2 = twice as fast (default 1)\n\
         --loop       start again when the log ends"
    );
}

fn read(path: &Path, what: &str) -> String {
    match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Cannot read {what} {}: {e}", path.display());
            std::process::exit(1);
        }
    }
}

fn main() {
    let mut log: Option<PathBuf> = None;
    let mut opl: Option<PathBuf> = None;
    let mut ini: Option<PathBuf> = None;
    let mut speed = 1.0f32;
    let mut looping = false;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--opl" => opl = args.next().map(PathBuf::from),
            "--ini" => ini = args.next().map(PathBuf::from),
            "--speed" => speed = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0),
            "--loop" => looping = true,
            "-h" | "--help" => return usage(),
            other => log = Some(PathBuf::from(other)),
        }
    }
    let Some(log) = log else {
        usage();
        std::process::exit(2);
    };

    let opl = opl.unwrap_or_else(|| {
        let beside = log.with_file_name("omsi_ibis_mirror.opl");
        if beside.exists() { beside } else { PathBuf::from("plugin/omsi_ibis_mirror.opl") }
    });
    let ini_text = ini.map(|p| read(&p, "settings file")).unwrap_or_default();

    omsi_ibis_mirror::simulate(&read(&opl, "variable list"), &read(&log, "log"), speed, looping, &ini_text);
}
