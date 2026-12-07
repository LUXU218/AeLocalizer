use std::{
    env,
    io::{self, BufRead, Read, Write},
    process::ExitCode,
    sync::mpsc,
    thread,
    time::Duration,
};

use aelocalizer_desktop::{Command, Workbench, execute};
use aelocalizer_platform::{settings, updater};
use serde_json::{Value, json};

const USAGE: &str =
    "用法：AeLocalizerService [--self-check | --command <JSON> | --serve [--client-pid <PID>]]";
const MAX_COMMAND_BYTES: usize = 8 * 1024 * 1024;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        #[cfg(windows)]
        [mode, action, path] if mode == "--compat-plugin" => {
            let enabled = match action.to_str() {
                Some("enable") => true,
                Some("disable") => false,
                _ => return usage(),
            };
            match aelocalizer_platform::compatibility::set_enabled(path.as_ref(), enabled, false) {
                Ok(_) => ExitCode::SUCCESS,
                Err(error) => command_error(&error.to_string()),
            }
        }
        [mode] if mode == "--self-check" => self_check(),
        [mode, line] if mode == "--command" => match line.to_str() {
            Some(line) => match Workbench::for_service(None) {
                Ok(mut app) => run_once(&mut app, line),
                Err(error) => command_error(&error.to_string()),
            },
            None => command_error("命令应为 UTF-8 文本"),
        },
        [mode] if mode == "--serve" => start_service(None),
        [mode, flag, pid]
            if mode == "--serve" && matches!(flag.to_str(), Some("--client-pid" | "--ui-pid")) =>
        {
            let Some(pid) = pid.to_str().and_then(|pid| pid.parse::<u32>().ok()) else {
                return usage();
            };
            start_service(Some(pid))
        }
        [flag] if matches!(flag.to_str(), Some("--help" | "-h")) => {
            write_exit_code(&mut io::stdout().lock(), USAGE, true)
        }
        _ => usage(),
    }
}

fn start_service(client_pid: Option<u32>) -> ExitCode {
    match Workbench::for_service(client_pid) {
        Ok(app) => serve(app),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn write_line(stdout: &mut impl Write, line: &str) -> io::Result<()> {
    writeln!(stdout, "{line}")?;
    stdout.flush()
}

fn write_exit_code(stdout: &mut impl Write, line: &str, success: bool) -> ExitCode {
    if write_line(stdout, line).is_ok() && success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn command_error(message: &str) -> ExitCode {
    let response = json!({ "ok": false, "error": message });
    write_exit_code(&mut io::stdout().lock(), &response.to_string(), false)
}

fn run_once(app: &mut Workbench, line: &str) -> ExitCode {
    let response = execute(app, line);
    let success =
        serde_json::from_str::<Value>(&response).is_ok_and(|response| response["ok"] == true);
    write_exit_code(&mut io::stdout().lock(), &response, success)
}

fn serve(mut app: Workbench) -> ExitCode {
    let result = serve_commands(&mut app, &mut io::stdin().lock(), &mut io::stdout().lock());
    let cleanup = shutdown(app);
    if let Err(error) = cleanup {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("服务管道读取或写入失败：{error}");
            ExitCode::FAILURE
        }
    }
}

fn serve_commands(
    app: &mut Workbench,
    stdin: &mut impl BufRead,
    stdout: &mut impl Write,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if stdin
            .by_ref()
            .take((MAX_COMMAND_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)?
            == 0
        {
            return Ok(());
        }
        if bytes.len() > MAX_COMMAND_BYTES && !bytes.ends_with(b"\n") {
            stdin.skip_until(b'\n')?;
            write_line(stdout, r#"{"ok":false,"error":"命令超过 8 MiB"}"#)?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            write_line(stdout, r#"{"ok":false,"error":"命令应为 UTF-8 文本"}"#)?;
            continue;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, "exit" | "quit") {
            return Ok(());
        }
        write_line(stdout, &execute(app, line))?;
    }
}

fn shutdown(mut app: Workbench) -> Result<(), String> {
    let (send, result) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("aelocalizer-service-shutdown".into())
        .spawn(move || {
            let restored = app.shutdown_service().map_err(|error| error.to_string());
            drop(app);
            let _ = send.send(restored);
        })
        .map_err(|error| format!("无法启动服务退出处理：{error}"))?;
    match result.recv_timeout(SHUTDOWN_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err("服务退出等待超时，无法确认汉化引擎已恢复原文".into())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("服务退出处理意外中断".into()),
    }
}

fn self_check() -> ExitCode {
    let mut app = Workbench::local(settings::data_root());
    let report = match app.handle(Command::State) {
        Ok(state) => json!({
            "ok": true,
            "version": updater::APP_VERSION,
            "dataRoot": app.root(),
            "installs": state["installs"],
            "aeVersion": state["aeVersion"],
        }),
        Err(error) => json!({ "ok": false, "error": error.to_string() }),
    };
    write_exit_code(
        &mut io::stdout().lock(),
        &report.to_string(),
        report["ok"] == true,
    )
}
