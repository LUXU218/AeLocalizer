use std::{env, fs, path::PathBuf, process::ExitCode};

use aelocalizer_popup_write::{
    CommonOptions, run_check, run_cycles, run_off, run_on, write_report,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_help();
        return Ok(());
    }
    let command = args.remove(0);
    let options = parse_options(&args)?;
    match command.as_str() {
        "check" => {
            let report = run_check(&options).map_err(|error| error.to_string())?;
            emit(&options, &report)
        }
        "on" => {
            require_state(&options)?;
            let report = run_on(&options).map_err(|error| error.to_string())?;
            emit(&options, &report)
        }
        "off" => {
            require_state(&options)?;
            let report = run_off(&options).map_err(|error| error.to_string())?;
            emit(&options, &report)
        }
        "cycle" => {
            require_state(&options)?;
            let cycles = options_cycles(&args)?;
            let report = run_cycles(&options, cycles).map_err(|error| error.to_string())?;
            emit(&options, &report)
        }
        other => Err(format!("未知命令: {other}")),
    }
}

fn parse_options(args: &[String]) -> Result<CommonOptions, String> {
    let mut pid = env::var("AELOC_AE_PID")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut data_root = env::var("AELOC_DATA_ROOT")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_default();
    let mut dict_dir = env::var("AELOC_ENGINE_DICT")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_default();
    let mut address = 0u64;
    let mut effect = "CC Light Burst 2.5".to_string();
    let mut parameter = "CC Light Burst 2.5-0004".to_string();
    let mut expect_text = None;
    let mut plan = None;
    let mut state_path = PathBuf::new();
    let mut out = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{flag} 缺少参数"))?;
        match flag {
            "--pid" => pid = value.parse().map_err(|_| "无效 --pid")?,
            "--data-root" => data_root = PathBuf::from(value),
            "--dict" => dict_dir = PathBuf::from(value),
            "--address" => address = parse_u64(value)?,
            "--effect" => effect = value.clone(),
            "--parameter" => parameter = value.clone(),
            "--expect-text" => expect_text = Some(value.clone()),
            "--plan" => plan = Some(PathBuf::from(value)),
            "--state" => state_path = PathBuf::from(value),
            "--out" => out = Some(PathBuf::from(value)),
            "--cycles" => {}
            other => return Err(format!("未知参数: {other}")),
        }
        index += 2;
    }
    if pid == 0 {
        return Err("缺少 --pid 或 AELOC_AE_PID".into());
    }
    if data_root.as_os_str().is_empty() {
        return Err("缺少 --data-root 或 AELOC_DATA_ROOT".into());
    }
    if dict_dir.as_os_str().is_empty() {
        return Err("缺少 --dict 或 AELOC_ENGINE_DICT".into());
    }
    if address == 0 {
        return Err("缺少 --address".into());
    }
    Ok(CommonOptions {
        pid,
        data_root,
        dict_dir,
        address,
        effect,
        parameter,
        expect_text,
        plan,
        state_path,
        out,
    })
}

fn options_cycles(args: &[String]) -> Result<u32, String> {
    let mut cycles = 3u32;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--cycles" {
            cycles = args
                .get(index + 1)
                .ok_or("--cycles 缺少参数")?
                .parse()
                .map_err(|_| "无效 --cycles")?;
            index += 2;
        } else {
            index += 2;
        }
    }
    Ok(cycles)
}

fn require_state(options: &CommonOptions) -> Result<(), String> {
    if options.state_path.as_os_str().is_empty() {
        return Err("on/off/cycle 必须提供 --state".into());
    }
    if let Some(parent) = options.state_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| format!("创建 state 目录失败: {error}"))?;
    }
    Ok(())
}

fn emit(options: &CommonOptions, report: &impl serde::Serialize) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(report).map_err(|error| format!("序列化报告失败: {error}"))?;
    if let Some(path) = &options.out {
        write_report(path, report).map_err(|error| error.to_string())?;
    }
    println!("{text}");
    Ok(())
}

fn parse_u64(value: &str) -> Result<u64, String> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|_| format!("无效地址: {value}"))
    } else {
        value.parse().map_err(|_| format!("无效地址: {value}"))
    }
}

fn print_help() {
    println!(
        "usage: aelocalizer-popup-write <check|on|off|cycle> --pid <AE_PID> --data-root <profile-dir> --dict <engine_dict> --address <0xADDR> --state <state.json> [--effect ...] [--parameter ...] [--expect-text ...] [--plan plan.json] [--out report.json] [--cycles 3]"
    );
}
