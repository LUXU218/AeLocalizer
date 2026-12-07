use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde_json::Value;
use tempfile::tempdir;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_AeLocalizerService")
}

#[test]
fn self_check_reports_version_and_data_root() {
    let folder = tempdir().unwrap();
    let output = Command::new(exe())
        .arg("--self-check")
        .env("AELOC_DATA_ROOT", folder.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(
        report["version"],
        aelocalizer_platform::updater::APP_VERSION
    );
    assert_eq!(report["dataRoot"], folder.path().to_string_lossy().as_ref());
}

#[test]
fn command_mode_round_trips_dictionary_words() {
    let folder = tempdir().unwrap();
    let run = |line: &str| -> Value {
        let output = Command::new(exe())
            .arg("--command")
            .arg(line)
            .env("AELOC_DATA_ROOT", folder.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let saved = run(r#"{"command":"save-word","key":"S_Glow","zh":"S_辉光"}"#);
    assert_eq!(saved["data"]["count"], 1);
    let found = run(r#"{"command":"dictionary","query":"辉光"}"#);
    assert_eq!(found["data"]["rows"].as_array().unwrap().len(), 1);
}

#[test]
fn command_mode_reports_errors_without_panicking() {
    let folder = tempdir().unwrap();
    let output = Command::new(exe())
        .arg("--command")
        .arg(r#"{"command":"scan","version":"../custom"}"#)
        .env("AELOC_DATA_ROOT", folder.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(report["error"].as_str().unwrap().contains("After Effects"));
}

#[test]
fn serve_mode_handles_multiple_lines() {
    let folder = tempdir().unwrap();
    let mut child = Command::new(exe())
        .arg("--serve")
        .env("AELOC_DATA_ROOT", folder.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(
            b"{\"command\":\"state\"}\n{\"command\":\"save-word\",\"key\":\"S_Glow\",\"zh\":\"S_\xe8\xbe\x89\xe5\x85\x89\"}\nexit\n",
        )
        .unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[1]["data"]["count"], 1);
}

#[test]
fn picker_preferences_round_trip_through_the_headless_service() {
    let folder = tempdir().unwrap();
    fs::write(
        folder.path().join("quick-effects.ini"),
        "[General]\nhotkey=Meta+Shift+PgDown\nselectedOnly=true\nfavorites=First, Second\n",
    )
    .unwrap();
    let mut child = Command::new(exe())
        .arg("--serve")
        .env("AELOC_DATA_ROOT", folder.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        r#"{"command":"picker-settings"}"#,
        r#"{"command":"picker-save-settings","settings":{"hotkey":"Ctrl+Ctrl+Space"}}"#,
        r#"{"command":"picker-save-settings","settings":{"selectedOnly":false,"englishFirst":true}}"#,
        r#"{"command":"picker-toggle-favorite","id":"First"}"#,
        r#"{"command":"picker-toggle-favorite","id":"Third"}"#,
    ];
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), requests.len());
    assert_eq!(replies[0]["data"]["selectedOnly"], true);
    assert_eq!(replies[1]["ok"], false);
    assert_eq!(replies[2]["data"]["hotkey"], "Meta+Shift+PgDown");
    assert_eq!(replies[3]["data"]["favorites"], serde_json::json!(["Second"]));
    assert_eq!(
        replies[4]["data"]["favorites"],
        serde_json::json!(["Third", "Second"])
    );

    let reopened = Command::new(exe())
        .args(["--command", r#"{"command":"picker-settings"}"#])
        .env("AELOC_DATA_ROOT", folder.path())
        .output()
        .unwrap();
    assert!(reopened.status.success());
    let saved: Value = serde_json::from_slice(&reopened.stdout).unwrap();
    assert_eq!(saved, replies[4]);
    assert_eq!(saved["data"]["selectedOnly"], false);
    assert_eq!(saved["data"]["englishFirst"], true);
}

#[test]
fn serve_recovers_after_bad_utf8_and_finishes_on_eof() {
    let folder = tempdir().unwrap();
    let mut child = Command::new(exe())
        .arg("--serve")
        .env("AELOC_DATA_ROOT", folder.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\xff\n{\"command\":\"state\"}")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["ok"], false);
    assert_eq!(replies[1]["ok"], true);
}

const LEGACY_SETTINGS: &[u8] = br#"{"auto_scan":false}"#;

fn service_package(package: &Path, marker: &str) -> PathBuf {
    fs::create_dir_all(package.join("resources")).unwrap();
    fs::write(package.join("resources").join(marker), b"").unwrap();
    let service = package.join("AeLocalizerService.exe");
    fs::copy(exe(), &service).unwrap();
    service
}

fn legacy_profile(local: &Path) -> PathBuf {
    let legacy = local.join("AeLocalizer");
    fs::create_dir_all(&legacy).unwrap();
    let settings = legacy.join("settings.json");
    fs::write(&settings, LEGACY_SETTINGS).unwrap();
    settings
}

fn service_command(service: &Path, local: &Path) -> Command {
    let mut command = Command::new(service);
    command
        .env("LOCALAPPDATA", local)
        .env_remove("AELOC_DATA_ROOT");
    command
}

#[test]
fn headless_service_modes_import_the_legacy_portable_profile() {
    for mode in ["--serve", "--command"] {
        let folder = tempdir().unwrap();
        let service = service_package(&folder.path().join("package"), "rust-portable");
        let local = folder.path().join("local");
        let legacy = legacy_profile(&local);
        let rust_root = local.join("AeLocalizer-Rust");

        let check = service_command(&service, &local)
            .arg("--self-check")
            .output()
            .unwrap();
        assert!(check.status.success());
        let report: Value = serde_json::from_slice(&check.stdout).unwrap();
        assert_eq!(report["dataRoot"], rust_root.to_string_lossy().as_ref());
        assert!(!rust_root.exists());

        let mut command = service_command(&service, &local);
        command.arg(mode);
        let request = r#"{"command":"settings-ui"}"#;
        let output = if mode == "--serve" {
            let mut service = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(service.stdin.take().unwrap(), "{request}").unwrap();
            service.wait_with_output().unwrap()
        } else {
            command.arg(request).output().unwrap()
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], true);
        assert_eq!(report["data"]["appearance"]["autoScan"], false);
        assert_eq!(fs::read(legacy).unwrap(), LEGACY_SETTINGS);
        assert_eq!(
            fs::read(rust_root.join("settings.json")).unwrap(),
            LEGACY_SETTINGS,
        );
    }
}

#[test]
fn preview_and_override_profiles_skip_legacy_migration() {
    let folder = tempdir().unwrap();
    let local = folder.path().join("local");
    let legacy = legacy_profile(&local);
    let preview = service_package(&folder.path().join("preview"), "rust-preview");
    let portable = service_package(&folder.path().join("portable"), "rust-portable");
    let isolated = folder.path().join("isolated");
    for (service, profile, data_override) in [
        (&preview, local.join("AeLocalizer-RustPreview"), None),
        (&portable, isolated.clone(), Some(&isolated)),
    ] {
        let mut command = service_command(service, &local);
        if let Some(data_override) = data_override {
            command.env("AELOC_DATA_ROOT", data_override);
        }
        let output = command
            .args([
                "--command",
                r#"{"command":"save-word","key":"S_Glow","zh":"辉光"}"#,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(profile.join("store.json").is_file());
        assert!(!profile.join("settings.json").exists());
    }
    assert!(!local.join("AeLocalizer-Rust").exists());
    assert_eq!(fs::read(legacy).unwrap(), LEGACY_SETTINGS);
}

#[test]
fn service_accepts_an_optional_same_install_client() {
    let folder = tempdir().unwrap();
    let package = folder.path().join("package");
    let service = service_package(&package, "rust-portable");
    let client = package.join("OtherClient.exe");
    fs::copy(exe(), &client).unwrap();
    let local = folder.path().join("local");
    let legacy = legacy_profile(&local);

    let foreign = service_command(&service, &local)
        .args(["--serve", "--client-pid", &std::process::id().to_string()])
        .output()
        .unwrap();
    assert!(!foreign.status.success());
    assert!(!local.join("AeLocalizer-Rust").exists());

    let mut mock_client = Command::new(client)
        .arg("--serve")
        .env("AELOC_DATA_ROOT", folder.path().join("mock-client"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = mock_client.id().to_string();
    let outputs = ["--client-pid", "--ui-pid"].map(|flag| {
        service_command(&service, &local)
            .args(["--serve", flag, &pid])
            .output()
            .unwrap()
    });
    drop(mock_client.stdin.take());
    assert!(mock_client.wait().unwrap().success());
    for output in outputs {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(fs::read(legacy).unwrap(), LEGACY_SETTINGS);
    assert_eq!(
        fs::read(local.join("AeLocalizer-Rust/settings.json")).unwrap(),
        LEGACY_SETTINGS,
    );
}
