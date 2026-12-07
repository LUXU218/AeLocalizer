use std::{env, fs, path::PathBuf, process::ExitCode};

use aelocalizer_popup_fault::run_all;

fn main() -> ExitCode {
    let mut out = None;
    let mut work = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("fault-state");
    let args: Vec<String> = env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--out" if index + 1 < args.len() => {
                out = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            "--work" if index + 1 < args.len() => {
                work = PathBuf::from(&args[index + 1]);
                index += 2;
            }
            "--help" | "-h" => {
                println!("usage: aelocalizer-popup-fault [--work <dir>] [--out <report.json>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown or incomplete argument: {other}");
                return ExitCode::from(2);
            }
        }
    }
    fs::create_dir_all(&work).ok();
    let report = run_all(&work);
    let text = match serde_json::to_string_pretty(&report) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("serialize failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(path) = out {
        if let Some(parent) = path.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            eprintln!("create output directory failed: {error}");
            return ExitCode::FAILURE;
        }
        if let Err(error) = fs::write(&path, &text) {
            eprintln!("write {} failed: {error}", path.display());
            return ExitCode::FAILURE;
        }
    }
    println!("{text}");
    if report.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
