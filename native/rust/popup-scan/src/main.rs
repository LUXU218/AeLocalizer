use std::{env, fs, path::PathBuf};

use aelocalizer_popup_scan::scan;

fn main() {
    let mut pid = env::var("AELOC_AE_PID")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let mut data_root = env::var("AELOC_DATA_ROOT")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut out = None;
    let args: Vec<String> = env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--pid" if index + 1 < args.len() => {
                pid = args[index + 1].parse().unwrap_or(0);
                index += 2;
            }
            "--data-root" if index + 1 < args.len() => {
                data_root = PathBuf::from(&args[index + 1]);
                index += 2;
            }
            "--out" if index + 1 < args.len() => {
                out = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            "--help" | "-h" => {
                println!(
                    "usage: aelocalizer-popup-scan --pid <AE_PID> --data-root <profile-dir> [--out <json>]"
                );
                return;
            }
            other => {
                eprintln!("unknown or incomplete argument: {other}");
                std::process::exit(2);
            }
        }
    }
    if pid == 0 {
        eprintln!("missing --pid or AELOC_AE_PID");
        std::process::exit(2);
    }
    match scan(pid, &data_root) {
        Ok(result) => match serde_json::to_string_pretty(&result) {
            Ok(text) => {
                if let Some(path) = out {
                    if let Some(parent) = path.parent()
                        && let Err(error) = fs::create_dir_all(parent)
                    {
                        eprintln!("create output directory failed: {error}");
                        std::process::exit(1);
                    }
                    if let Err(error) = fs::write(&path, text) {
                        eprintln!("write {} failed: {error}", path.display());
                        std::process::exit(1);
                    }
                    println!(
                        "{{\"out\":\"{}\",\"pid\":{},\"records\":{},\"rows\":{},\"parades\":{},\"roots\":{}}}",
                        path.display(),
                        result.pid,
                        result.records.len(),
                        result.diagnostics.rows,
                        result.diagnostics.parades,
                        result.diagnostics.roots
                    );
                } else {
                    println!("{text}");
                }
            }
            Err(error) => {
                eprintln!("serialize failed: {error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            eprintln!("scan failed: {error}");
            std::process::exit(1);
        }
    }
}
