#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{env, path::Path, process::ExitCode};

use aelocalizer_platform::updater::{run_install_helper, run_service_install_helper};

fn main() -> ExitCode {
    let mut arguments = env::args_os().skip(1);
    let Some(pid) = arguments
        .next()
        .and_then(|pid| pid.to_str()?.parse::<u32>().ok())
    else {
        return ExitCode::FAILURE;
    };
    let (Some(stage), Some(target), Some(log)) =
        (arguments.next(), arguments.next(), arguments.next())
    else {
        return ExitCode::FAILURE;
    };
    let owner = arguments.next();
    if arguments.next().is_some() {
        return ExitCode::FAILURE;
    }

    let (stage, target, log) = (Path::new(&stage), Path::new(&target), Path::new(&log));
    let result = match owner.as_deref() {
        None => run_install_helper(pid, stage, target, log),
        Some(owner) if owner == "--service" => {
            run_service_install_helper(pid, stage, target, log, None)
        }
        Some(owner) => {
            let Some(client_pid) = owner.to_str().and_then(|pid| pid.parse::<u32>().ok()) else {
                return ExitCode::FAILURE;
            };
            run_service_install_helper(pid, stage, target, log, Some(client_pid))
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
