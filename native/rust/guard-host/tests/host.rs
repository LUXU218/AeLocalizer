use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use aelocalizer_guard_core::{HostIdentity, HostProbe, HostStatus, mapping::Mapping};
use aelocalizer_guard_host::{
    EXIT_LOCKED, GuardHost, HostConfig, LanguageOutcome, LanguagePort, NamedMutex,
    io::{read_json, write_json},
};
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct FakeLanguage {
    applied: Mutex<Vec<String>>,
    closed: AtomicBool,
    ready: AtomicBool,
    release_apply: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl FakeLanguage {
    fn apply_mode(&self, mode: &str) {
        if let Some(gate) = self.release_apply.lock().unwrap().take() {
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.applied.lock().unwrap().push(mode.to_owned());
        self.ready.store(mode == "on", Ordering::SeqCst);
    }

    fn close_now(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

impl LanguagePort for FakeLanguage {
    fn apply(
        &mut self,
        mode: &str,
        _host: &HostIdentity,
        _generation: u64,
        _mapping: &Mapping,
    ) -> LanguageOutcome {
        self.apply_mode(mode);
        LanguageOutcome {
            ready: true,
            error: String::new(),
        }
    }

    fn refresh(&mut self, _mode: &str, _generation: u64, _mapping: &Mapping) -> LanguageOutcome {
        LanguageOutcome {
            ready: true,
            error: String::new(),
        }
    }

    fn diagnostics(&mut self) -> Value {
        json!({"draw": {"seen_rev": 0}, "map_error": ""})
    }

    fn observe(&mut self) -> Value {
        json!({"seen": {"Example": true}, "applied": {"Example": true}})
    }

    fn close(&mut self) -> bool {
        self.close_now();
        true
    }
}

struct FakeProbe {
    host: HostIdentity,
    alive: AtomicBool,
}

impl FakeProbe {
    fn new(host: HostIdentity) -> Self {
        Self {
            host,
            alive: AtomicBool::new(true),
        }
    }
}

impl HostProbe for FakeProbe {
    fn validate(&self, value: &Value) -> Option<HostIdentity> {
        (value.get("pid").and_then(Value::as_u64) == Some(u64::from(self.host.pid)))
            .then(|| self.host.clone())
    }

    fn status(&self, _host: &HostIdentity) -> HostStatus {
        if self.alive.load(Ordering::SeqCst) {
            HostStatus::Alive
        } else {
            HostStatus::Dead
        }
    }
}

fn host_identity() -> HostIdentity {
    HostIdentity {
        pid: 4242,
        ctime: 638_000_000_000_000_000,
        image: "C:\\Program Files\\Adobe\\AfterFX.exe".to_owned(),
    }
}

fn request(host: &HostIdentity, mode: &str, generation: u64, id: &str) -> Value {
    json!({
        "protocol": "aeloc-managed-guard/1",
        "gen": generation,
        "request_id": id,
        "host": host,
        "mode": mode,
    })
}

fn wait_for(path: &Path, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(value)) = read_json(path) {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {path:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(20));
    }
}

fn ready_host(root: &Path) -> (HostConfig, Arc<FakeProbe>, Arc<FakeLanguage>, HostIdentity) {
    let dict = root.join("engine_dict");
    fs::create_dir_all(&dict).unwrap();
    fs::write(dict.join("extra_overrides.json"), b"{}").unwrap();
    let host = host_identity();
    let probe = Arc::new(FakeProbe::new(host.clone()));
    let language = Arc::new(FakeLanguage::default());
    (HostConfig::new(root, Some(dict)), probe, language, host)
}

#[test]
fn control_plane_accepts_and_stops_without_pretending_ready() {
    let folder = tempdir().unwrap();
    let root = folder.path().join("config");
    let (config, probe, language, host) = ready_host(&root);
    let paths = config.paths.clone();
    let guarded = GuardHost::new(config, probe, Box::new(TestLanguage(language.clone()))).unwrap();
    let handle = thread::spawn(move || guarded.run());

    let status = wait_for(&paths.status, Duration::from_secs(3));
    assert_eq!(status["protocol"], "aeloc-managed-guard/1");
    assert_eq!(status["control_ready"], true);
    assert_eq!(status["language_ready"], false);
    assert_eq!(status["state"], "ready");

    write_json(&paths.request, &request(&host, "on", 1, "req-on")).unwrap();
    wait_until(
        || {
            read_json(&paths.status)
                .ok()
                .flatten()
                .is_some_and(|value| value["phase"] == "language-applied")
        },
        Duration::from_secs(3),
    );
    let status = read_json(&paths.status).unwrap().unwrap();
    assert_eq!(status["mode"], "on");
    assert_eq!(status["language_ready"], true);
    assert_eq!(status["applied_gen"], 1);
    assert_eq!(status["pending"], false);

    let (release, gate) = std::sync::mpsc::channel();
    *language.release_apply.lock().unwrap() = Some(gate);
    write_json(&paths.request, &request(&host, "off", 2, "req-off")).unwrap();
    wait_until(
        || {
            read_json(&paths.status)
                .unwrap()
                .is_some_and(|value| value["ack_gen"] == 2)
        },
        Duration::from_secs(3),
    );
    let pending = read_json(&paths.status).unwrap().unwrap();
    assert_eq!(pending["applied_gen"], 1);
    assert_eq!(pending["pending"], true);
    assert_eq!(pending["language_ready"], false);
    assert!(pending.get("request_timing").is_none());
    release.send(()).unwrap();
    wait_until(
        || {
            read_json(&paths.status)
                .unwrap()
                .is_some_and(|value| value["applied_gen"] == 2)
        },
        Duration::from_secs(3),
    );
    let status = read_json(&paths.status).unwrap().unwrap();
    let timing = &status["request_timing"];
    assert_eq!(timing["generation"], 2);
    assert!(timing["received_at_unix_us"].is_number());
    assert!(timing["request_file_age_us"].is_number());
    assert!(
        timing["request_handling_us"].as_u64().unwrap() >= timing["language_us"].as_u64().unwrap()
    );

    write_json(&paths.request, &request(&host, "stop", 3, "req-stop")).unwrap();
    let exit = handle.join().unwrap();
    assert_eq!(exit.code, 0, "{}", exit.message);
    assert!(!paths.lock.exists());
    assert!(!paths.lock_id.exists());
    let status = read_json(&paths.status).unwrap().unwrap();
    assert_eq!(status["ready"], false);
    assert_eq!(status["control_ready"], false);
    assert_eq!(status["backend"], "rust");
    assert_eq!(status["state"], "stopped");
    let stop = &status["stop_timing"];
    assert_eq!(stop["source"], "request");
    assert_eq!(stop["generation"], 3);
    assert!(stop["attempts"].as_u64().unwrap() >= 1);
    let stages: u64 = [
        "recorded_restore_us",
        "title_close_us",
        "popup_close_us",
        "language_close_us",
    ]
    .iter()
    .map(|stage| stop[*stage].as_u64().unwrap())
    .sum();
    assert!(stop["elapsed_us"].as_u64().unwrap() >= stages);
    assert!(language.closed.load(Ordering::SeqCst));
}

struct TestLanguage(Arc<FakeLanguage>);

impl LanguagePort for TestLanguage {
    fn apply(
        &mut self,
        mode: &str,
        _host: &HostIdentity,
        _generation: u64,
        _mapping: &Mapping,
    ) -> LanguageOutcome {
        self.0.apply_mode(mode);
        LanguageOutcome {
            ready: true,
            error: String::new(),
        }
    }

    fn refresh(&mut self, _mode: &str, _generation: u64, _mapping: &Mapping) -> LanguageOutcome {
        LanguageOutcome {
            ready: true,
            error: String::new(),
        }
    }

    fn diagnostics(&mut self) -> Value {
        json!({"draw": {"seen_rev": 0}, "map_error": ""})
    }

    fn observe(&mut self) -> Value {
        json!({"seen": {"Example": true}, "applied": {"Example": true}})
    }

    fn close(&mut self) -> bool {
        self.0.close_now();
        true
    }
}

#[test]
fn stop_flag_stops_and_releases_the_lock() {
    let folder = tempdir().unwrap();
    let root = folder.path().join("config");
    let (config, probe, language, _host) = ready_host(&root);
    let paths = config.paths.clone();
    let guarded = GuardHost::new(config, probe, Box::new(TestLanguage(language))).unwrap();
    let handle = thread::spawn(move || guarded.run());
    wait_for(&paths.status, Duration::from_secs(3));
    fs::write(&paths.stop_flag, b"1").unwrap();
    let exit = handle.join().unwrap();
    assert_eq!(exit.code, 0, "{}", exit.message);
    assert!(!paths.stop_flag.exists());
    assert!(!paths.lock.exists());
    let status = read_json(&paths.status).unwrap().unwrap();
    assert_eq!(status["stop_timing"]["source"], "flag");
    assert!(status["stop_timing"]["generation"].is_null());
    assert!(status["stop_timing"]["file_age_us"].is_number());
}

#[test]
fn invalid_request_is_rejected_without_committing_mode() {
    let folder = tempdir().unwrap();
    let root = folder.path().join("config");
    let (config, probe, language, host) = ready_host(&root);
    let paths = config.paths.clone();
    let guarded = GuardHost::new(config, probe, Box::new(TestLanguage(language.clone()))).unwrap();
    let handle = thread::spawn(move || guarded.run());
    wait_for(&paths.status, Duration::from_secs(3));

    write_json(&paths.request, &request(&host, "on", 0, "bad-gen")).unwrap();
    wait_until(
        || {
            read_json(&paths.status)
                .ok()
                .flatten()
                .is_some_and(|value| value["state"] == "rejected")
        },
        Duration::from_secs(3),
    );
    let status = read_json(&paths.status).unwrap().unwrap();
    assert_eq!(status["mode"], "off");
    assert_eq!(status["language_ready"], false);
    assert_eq!(status["error"], "gen");
    assert!(language.applied.lock().unwrap().is_empty());

    fs::write(&paths.stop_flag, b"1").unwrap();
    assert_eq!(handle.join().unwrap().code, 0);
}

#[test]
fn second_host_on_same_root_is_refused() {
    let folder = tempdir().unwrap();
    let root = folder.path().join("config");
    let (config, probe, language, _host) = ready_host(&root);
    let paths = config.paths.clone();
    let first = GuardHost::new(config, probe, Box::new(TestLanguage(language))).unwrap();
    let mutex_root = root.clone();
    assert!(NamedMutex::acquire(&mutex_root).is_none());
    drop(first);
    let (config, probe, language, _host) = ready_host(&root);
    let second = GuardHost::new(config, probe, Box::new(TestLanguage(language))).unwrap();
    assert_eq!(
        GuardHost::new(
            HostConfig::new(&root, None),
            Arc::new(FakeProbe::new(host_identity())),
            Box::new(UnavailableLanguageForTest),
        )
        .err()
        .map(|exit| exit.code),
        Some(EXIT_LOCKED)
    );
    assert!(paths.lock.exists());
    drop(second);
}

struct UnavailableLanguageForTest;

impl LanguagePort for UnavailableLanguageForTest {
    fn apply(
        &mut self,
        _mode: &str,
        _host: &HostIdentity,
        _generation: u64,
        _mapping: &Mapping,
    ) -> LanguageOutcome {
        LanguageOutcome::unavailable("not-connected")
    }

    fn refresh(&mut self, _mode: &str, _generation: u64, _mapping: &Mapping) -> LanguageOutcome {
        LanguageOutcome::unavailable("not-connected")
    }

    fn close(&mut self) -> bool {
        true
    }
}
