//! Entry point for the opt-in Rust managed guard control plane.

#[cfg(all(windows, target_env = "msvc"))]
fn main() {
    use std::path::PathBuf;

    use aelocalizer_guard_host::{GuardHost, HostConfig};

    let mut data_root: Option<PathBuf> = None;
    let mut engine_dict: Option<PathBuf> = None;
    let mut language_agent: Option<PathBuf> = None;
    let mut popup_backend: Option<String> = None;
    let mut title_backend: Option<String> = None;
    let mut self_check = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--self-check" => self_check = true,
            "--data-root" => {
                let Some(value) = args.next() else {
                    eprintln!("--data-root requires a path");
                    std::process::exit(64);
                };
                data_root = Some(PathBuf::from(value));
            }
            "--engine-dict" => {
                let Some(value) = args.next() else {
                    eprintln!("--engine-dict requires a path");
                    std::process::exit(64);
                };
                engine_dict = Some(PathBuf::from(value));
            }
            "--language-agent" => {
                let Some(value) = args.next() else {
                    eprintln!("--language-agent requires a path");
                    std::process::exit(64);
                };
                language_agent = Some(PathBuf::from(value));
            }
            "--popup-backend" => {
                let Some(value) = args.next() else {
                    eprintln!("--popup-backend requires rust or off");
                    std::process::exit(64);
                };
                popup_backend = Some(value);
            }
            "--title-backend" => {
                let Some(value) = args.next() else {
                    eprintln!("--title-backend requires rust or off");
                    std::process::exit(64);
                };
                title_backend = Some(value);
            }
            "-h" | "--help" => {
                println!(
                    "AeLocalizer managed guard control plane\n\
                     --data-root <path> --engine-dict <path> [--language-agent <path>] \
                     [--popup-backend rust|off] [--title-backend rust|off] [--self-check]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(64);
            }
        }
    }

    if self_check {
        return;
    }

    let mut config = match (data_root, engine_dict) {
        (Some(root), dict) => {
            let mut config = HostConfig::new(root, dict);
            config.language_agent = language_agent;
            config
        }
        (None, dict) => match HostConfig::from_env() {
            Ok(mut config) => {
                if let Some(dict) = dict {
                    config.paths.engine_dict = dict.clone();
                    config.paths.stop_flag = dict.join("STOP_NOW.flag");
                }
                if language_agent.is_some() {
                    config.language_agent = language_agent;
                }
                config
            }
            Err(error) => {
                eprintln!("cannot resolve data root: {error}");
                std::process::exit(64);
            }
        },
    };
    if let Some(value) = popup_backend {
        match value.to_ascii_lowercase().as_str() {
            "rust" | "native" => config.popup_enabled = true,
            "off" | "python" => config.popup_enabled = false,
            _ => {
                eprintln!("--popup-backend must be rust or off");
                std::process::exit(64);
            }
        }
    } else {
        config.popup_enabled = std::env::var("AELOC_POPUP_BACKEND")
            .ok()
            .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "rust" | "native"));
    }
    if let Some(value) = title_backend {
        match value.to_ascii_lowercase().as_str() {
            "rust" | "native" => config.title_enabled = true,
            "off" | "python" => config.title_enabled = false,
            _ => {
                eprintln!("--title-backend must be rust or off");
                std::process::exit(64);
            }
        }
    } else {
        config.title_enabled = std::env::var("AELOC_TITLE_BACKEND")
            .ok()
            .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "rust" | "native"));
    }

    let exit = match GuardHost::with_production_language(config) {
        Ok(host) => host.run(),
        Err(exit) => exit,
    };
    if exit.code != 0 {
        eprintln!("{}", exit.message);
    }
    std::process::exit(exit.code);
}

#[cfg(not(all(windows, target_env = "msvc")))]
fn main() {
    eprintln!("aelocalizer-guard-host requires Windows MSVC");
    std::process::exit(1);
}
