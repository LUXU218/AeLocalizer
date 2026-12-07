//! E3.7b-F isolated fault harness.
//!
//! The harness runs the real E3.7b write/restore state machine against a
//! 21-byte test buffer. It never opens After Effects and never writes AE
//! memory. A scripted backend injects failures before bytes, partial writes,
//! unknown/timeout results and restore failures.

#![cfg(windows)]

use std::{
    cell::RefCell,
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
};

use aelocalizer_popup_write::host::{
    MEM_COMMIT, MEM_PRIVATE, PAGE_READWRITE, Region, WriteAttempt,
};
use aelocalizer_popup_write::{
    Error as WriteError, MemoryBackend, RecordIdentity, WriteState, apply_target_with_backend,
    restore_with_backend, sha256_hex,
};
use serde::Serialize;

const IDENTITY_ADDRESS: u64 = 0x1000;
const POINTER: u64 = 0x2000;
const PARENT: u64 = 0x3000;
const POPUP_VT: u64 = 0xAAA0;
const CAPACITY: usize = 21;
const ORIGINAL: &[u8] = b"Straight|Fade|Center";
const ORIGINAL_CAPACITY_HEX: &str = "53747261696768747c466164657c43656e74657200";
const ORIGINAL_CAPACITY_SHA256: &str =
    "ff0e15fc49fa6fc04bd6f98e06aea97e30faa6dd5a93a826597748016c4dc434";
const TARGET_HEX: &str = "d6b1cfdf7cbda5d2fe7cd6d0d0c4";
const TARGET_ON_CAPACITY_SHA256: &str =
    "c983c82d028369b00def3a1bcd7d3f7b5b82bd1ac6439a6bd272d8129f2c0835";
const GUID_HEX: &str = "0312b3e79220d7c28cb15e48491d7f3e";
const GUID: [u8; 16] = [
    0x03, 0x12, 0xb3, 0xe7, 0x92, 0x20, 0xd7, 0xc2, 0x8c, 0xb1, 0x5e, 0x48, 0x49, 0x1d, 0x7f, 0x3e,
];

#[derive(Clone, Debug)]
enum Fault {
    FailBefore,
    Partial(usize),
    Unknown(usize),
    Complete,
    CompleteButCorrupt,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultEvent {
    pub result: String,
    pub written: usize,
    pub detail: String,
    pub data_hex: String,
    pub buffer_after_hex: String,
    pub buffer_after_sha256: String,
}

struct FakeMemory {
    head: Vec<u8>,
    buffer: RefCell<Vec<u8>>,
    schedule: RefCell<VecDeque<Fault>>,
    events: RefCell<Vec<FaultEvent>>,
}

impl FakeMemory {
    fn new(faults: Vec<Fault>) -> Self {
        let mut head = vec![0u8; 120];
        head[0..8].copy_from_slice(&POPUP_VT.to_le_bytes());
        head[8..24].copy_from_slice(&GUID);
        head[32..40].copy_from_slice(&PARENT.to_le_bytes());
        head[112..120].copy_from_slice(&POINTER.to_le_bytes());
        let mut buffer = vec![0u8; CAPACITY];
        buffer[..ORIGINAL.len()].copy_from_slice(ORIGINAL);
        Self {
            head,
            buffer: RefCell::new(buffer),
            schedule: RefCell::new(faults.into()),
            events: RefCell::new(Vec::new()),
        }
    }

    fn buffer_hex(&self) -> String {
        hex::encode(self.buffer.borrow().as_slice())
    }

    fn buffer_sha256(&self) -> String {
        sha256_hex(self.buffer.borrow().as_slice())
    }

    fn events(&self) -> Vec<FaultEvent> {
        self.events.borrow().clone()
    }

    fn push_fault(&self, fault: Fault) {
        self.schedule.borrow_mut().push_back(fault);
    }
}

impl MemoryBackend for FakeMemory {
    fn read(&self, address: u64, size: usize) -> Result<Vec<u8>, WriteError> {
        if address == IDENTITY_ADDRESS && size <= self.head.len() {
            return Ok(self.head[..size].to_vec());
        }
        if address == POINTER && size <= CAPACITY {
            return Ok(self.buffer.borrow()[..size].to_vec());
        }
        Err(WriteError::Message(format!(
            "fault backend refuses read at 0x{address:X} size {size}"
        )))
    }

    fn region_at(&self, address: u64) -> Option<Region> {
        (address == POINTER).then_some(Region {
            base: POINTER,
            size: 0x1000,
            state: MEM_COMMIT,
            protect: PAGE_READWRITE,
            kind: MEM_PRIVATE,
        })
    }

    fn write(&self, address: u64, data: &[u8]) -> WriteAttempt {
        if address != POINTER || data.is_empty() || data.len() > CAPACITY {
            return WriteAttempt::failed("fault backend refuses invalid write");
        }
        let fault = self
            .schedule
            .borrow_mut()
            .pop_front()
            .unwrap_or(Fault::Complete);
        let mut buffer = self.buffer.borrow_mut();
        let attempt = match fault {
            Fault::FailBefore => WriteAttempt::failed("injected failure before bytes"),
            Fault::Partial(count) => {
                let count = count.min(data.len());
                if count == 0 {
                    WriteAttempt::failed("injected empty partial write")
                } else {
                    buffer[..count].copy_from_slice(&data[..count]);
                    WriteAttempt::partial(count, "injected partial write then failure")
                }
            }
            Fault::Unknown(count) => {
                let count = count.min(data.len());
                buffer[..count].copy_from_slice(&data[..count]);
                WriteAttempt::unknown(count, "injected timeout/unknown result")
            }
            Fault::Complete => {
                buffer[..data.len()].copy_from_slice(data);
                WriteAttempt::complete(data.len())
            }
            Fault::CompleteButCorrupt => {
                buffer[..data.len()].copy_from_slice(data);
                let last = data.len() - 1;
                buffer[last] ^= 0xFF;
                WriteAttempt::complete(data.len())
            }
        };
        drop(buffer);
        let event = FaultEvent {
            result: attempt.result.label().into(),
            written: attempt.written,
            detail: attempt.detail.clone(),
            data_hex: hex::encode(data),
            buffer_after_hex: self.buffer_hex(),
            buffer_after_sha256: self.buffer_sha256(),
        };
        self.events.borrow_mut().push(event);
        attempt
    }
}

struct Env {
    backend: FakeMemory,
    state: WriteState,
    state_path: PathBuf,
    initial_capacity_hex: String,
    initial_capacity_sha256: String,
}

impl Env {
    fn new(root: &Path, name: &str, faults: Vec<Fault>) -> Self {
        let dir = root.join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let state_path = dir.join("state.json");
        let mut state = base_state();
        state.save(&state_path).unwrap();
        Self {
            backend: FakeMemory::new(faults),
            initial_capacity_hex: state.original_capacity.clone(),
            initial_capacity_sha256: state.original_capacity_sha256.clone(),
            state,
            state_path,
        }
    }

    fn on(&mut self) -> Result<(), String> {
        apply_target_with_backend(
            &self.backend,
            &self.state_path,
            &mut self.state,
            &hex::decode(TARGET_HEX).unwrap(),
        )
        .map_err(|error| error.to_string())
    }

    fn off(&mut self) -> Result<(), String> {
        restore_with_backend(&self.backend, &self.state_path, &mut self.state)
            .map_err(|error| error.to_string())
    }

    fn phase_on_disk(&self) -> String {
        WriteState::load(&self.state_path)
            .map(|state| state.phase)
            .unwrap_or_else(|_| "missing".into())
    }

    fn cycles_on_disk(&self) -> u32 {
        WriteState::load(&self.state_path)
            .map(|state| state.cycles_completed)
            .unwrap_or(0)
    }
}

fn base_state() -> WriteState {
    let target = hex::decode(TARGET_HEX).unwrap();
    WriteState {
        schema: "aeloc-e37b-popup-write-state/1".into(),
        pid: 9999,
        creation_time: 123,
        image: "fault-buffer.exe".into(),
        ae_version: "fault-buffer".into(),
        flt_sha256: "00".repeat(32),
        tdb_sha256: "00".repeat(32),
        identity: RecordIdentity {
            effect_match_name: "CC Light Burst 2.5".into(),
            match_name: "CC Light Burst 2.5-0004".into(),
            address: IDENTITY_ADDRESS,
            guid: GUID_HEX.into(),
            parent: PARENT,
            pointer: POINTER,
            offset: 0x70,
            capacity: CAPACITY as u64,
            popup_vt: POPUP_VT,
        },
        original_raw: hex::encode(ORIGINAL),
        original_text: "Straight|Fade|Center".into(),
        original_capacity: ORIGINAL_CAPACITY_HEX.into(),
        original_capacity_sha256: ORIGINAL_CAPACITY_SHA256.into(),
        target_raw: TARGET_HEX.into(),
        target_text: "直线|渐隐|中心".into(),
        target_sha256: sha256_hex(&target),
        mapping_sha256: "00".repeat(32),
        scoped_sha256: None,
        plan_sha256: None,
        phase: "armed".into(),
        cycles_completed: 0,
        last_capacity_sha256: ORIGINAL_CAPACITY_SHA256.into(),
        created_unix_ms: 0,
        updated_unix_ms: 0,
        history: Vec::new(),
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioReport {
    pub name: String,
    pub passed: bool,
    pub action_error: Option<String>,
    pub state_phase: String,
    pub not_on: bool,
    pub restored_exact: bool,
    pub severe_error: bool,
    pub initial_capacity_sha256: String,
    pub final_capacity_hex: String,
    pub final_capacity_sha256: String,
    pub write_attempts: usize,
    pub events: Vec<FaultEvent>,
    pub checks: Vec<String>,
    pub failed_checks: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultReport {
    pub schema: &'static str,
    pub work_root: String,
    pub scenarios: Vec<ScenarioReport>,
    pub failures: Vec<String>,
}

fn check(checks: &mut Vec<String>, failed: &mut Vec<String>, condition: bool, message: &str) {
    checks.push(format!(
        "{}: {message}",
        if condition { "PASS" } else { "FAIL" }
    ));
    if !condition {
        failed.push(message.into());
    }
}

fn finish(
    name: &str,
    env: &Env,
    action_error: Option<String>,
    checks: Vec<String>,
    mut failed: Vec<String>,
) -> ScenarioReport {
    let state_phase = env.phase_on_disk();
    let final_capacity_hex = env.backend.buffer_hex();
    let severe_error = action_error
        .as_deref()
        .is_some_and(|error| error.contains("安全恢复失败") || error.contains("恢复写入失败"));
    if action_error.is_some() && state_phase == "on" {
        failed.push("failure path left state on".into());
    }
    ScenarioReport {
        name: name.into(),
        passed: failed.is_empty(),
        action_error,
        not_on: state_phase != "on",
        restored_exact: final_capacity_hex == env.initial_capacity_hex,
        severe_error,
        initial_capacity_sha256: env.initial_capacity_sha256.clone(),
        final_capacity_sha256: env.backend.buffer_sha256(),
        final_capacity_hex,
        state_phase,
        write_attempts: env.backend.events().len(),
        events: env.backend.events(),
        checks,
        failed_checks: failed,
    }
}

fn scenario_normal(root: &Path) -> ScenarioReport {
    let mut env = Env::new(root, "normal_roundtrip", Vec::new());
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let on = env.on();
    check(&mut checks, &mut failed, on.is_ok(), "normal on succeeds");
    check(
        &mut checks,
        &mut failed,
        env.state.phase == "on",
        "normal on phase is on",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_sha256() == TARGET_ON_CAPACITY_SHA256,
        "normal on buffer hash matches AE baseline",
    );
    let off = env.off();
    check(&mut checks, &mut failed, off.is_ok(), "normal off succeeds");
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "off",
        "normal off phase is off",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "normal off restored exact bytes",
    );
    check(
        &mut checks,
        &mut failed,
        env.cycles_on_disk() == 1,
        "normal off increments cycle count",
    );
    finish(
        "normal_roundtrip",
        &env,
        off.err().or(on.err()),
        checks,
        failed,
    )
}

fn scenario_write_fail(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "write_fail_before_bytes",
        vec![Fault::FailBefore, Fault::Complete],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("已安全恢复原文"),
        "write failure triggers safe restore",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restored",
        "state is failed-restored, not on",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "write failure restored exact bytes",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.events().len() == 2,
        "write failure attempted target then restore",
    );
    finish("write_fail_before_bytes", &env, Some(error), checks, failed)
}

fn scenario_partial_write(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "partial_write_then_restore",
        vec![Fault::Partial(7), Fault::Complete],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("partial"),
        "partial write result is reported",
    );
    check(
        &mut checks,
        &mut failed,
        error.contains("已安全恢复原文"),
        "partial write triggers safe restore",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.events()[0].written == 7,
        "partial write records 7 written bytes",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restored",
        "partial write state is failed-restored",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "partial write restored exact bytes",
    );
    finish(
        "partial_write_then_restore",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_unknown_write(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "unknown_write_then_restore",
        vec![Fault::Unknown(10), Fault::Complete],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("unknown"),
        "unknown result is reported",
    );
    check(
        &mut checks,
        &mut failed,
        error.contains("已安全恢复原文"),
        "unknown result triggers safe restore",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restored",
        "unknown result state is failed-restored",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "unknown result restored exact bytes",
    );
    finish(
        "unknown_write_then_restore",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_unknown_full_write(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "unknown_full_write_no_fake_success",
        vec![Fault::Unknown(15), Fault::Complete],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        env.backend.events()[0].result == "unknown",
        "full unknown write remains unknown",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restored",
        "unknown full write is not reported as on",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "unknown full write was restored, not accepted",
    );
    finish(
        "unknown_full_write_no_fake_success",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_restore_fail_after_partial(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "restore_fail_after_partial",
        vec![Fault::Partial(7), Fault::FailBefore],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("安全恢复失败"),
        "restore failure is reported as severe",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restore-required",
        "unrecoverable state requires restore",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() != ORIGINAL_CAPACITY_HEX,
        "partial bytes remain after failed restore",
    );
    let before = env.backend.events().len();
    let second = env.on();
    check(
        &mut checks,
        &mut failed,
        second.is_err(),
        "subsequent on is rejected in fail-closed state",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.events().len() == before,
        "fail-closed rejection performs no write",
    );
    finish(
        "restore_fail_after_partial",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_restore_fail_then_manual_retry(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "restore_fail_then_manual_retry",
        vec![Fault::Partial(7), Fault::FailBefore],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("安全恢复失败"),
        "automatic restore failure is reported as severe",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restore-required",
        "state requires a manual restore",
    );
    let before = env.backend.events().len();
    let second = env.on();
    check(
        &mut checks,
        &mut failed,
        second.is_err(),
        "subsequent on is rejected before manual restore",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.events().len() == before,
        "rejected on performed no write",
    );
    let retry = env.off();
    check(
        &mut checks,
        &mut failed,
        retry.is_ok(),
        "explicit off can retry after automatic restore failure",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "off",
        "manual retry reaches off",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "manual retry restores exact bytes",
    );
    finish(
        "restore_fail_then_manual_retry",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_off_restore_fail(root: &Path) -> ScenarioReport {
    let mut env = Env::new(root, "off_restore_fail_then_retry", Vec::new());
    env.on().unwrap();
    env.backend.push_fault(Fault::FailBefore);
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.off().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("恢复写入失败"),
        "off restore failure is reported",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "restore-failed",
        "off restore failure is not off and not on",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_sha256() == TARGET_ON_CAPACITY_SHA256,
        "failed off leaves target bytes for retry",
    );
    let retry = env.off();
    check(
        &mut checks,
        &mut failed,
        retry.is_ok(),
        "off retry succeeds",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "off",
        "off retry reaches off",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "off retry restores exact bytes",
    );
    finish(
        "off_restore_fail_then_retry",
        &env,
        Some(error),
        checks,
        failed,
    )
}

fn scenario_off_unknown(root: &Path) -> ScenarioReport {
    let mut env = Env::new(root, "off_unknown_then_retry", Vec::new());
    env.on().unwrap();
    env.backend.push_fault(Fault::Unknown(7));
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.off().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("恢复写入失败(unknown)"),
        "off unknown restore is reported",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "restore-failed",
        "off unknown restore is not off",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() != ORIGINAL_CAPACITY_HEX,
        "off unknown restore left partial bytes",
    );
    let retry = env.off();
    check(
        &mut checks,
        &mut failed,
        retry.is_ok(),
        "off unknown retry succeeds",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "off unknown retry restores exact bytes",
    );
    finish("off_unknown_then_retry", &env, Some(error), checks, failed)
}

fn scenario_complete_but_corrupt(root: &Path) -> ScenarioReport {
    let mut env = Env::new(
        root,
        "complete_but_corrupt",
        vec![Fault::CompleteButCorrupt, Fault::Complete],
    );
    let mut checks = Vec::new();
    let mut failed = Vec::new();
    let error = env.on().unwrap_err();
    check(
        &mut checks,
        &mut failed,
        error.contains("校验失败"),
        "corrupted complete write is detected",
    );
    check(
        &mut checks,
        &mut failed,
        env.phase_on_disk() == "failed-restored",
        "corrupted write is not accepted as on",
    );
    check(
        &mut checks,
        &mut failed,
        env.backend.buffer_hex() == ORIGINAL_CAPACITY_HEX,
        "corrupted write was safely restored",
    );
    finish("complete_but_corrupt", &env, Some(error), checks, failed)
}

pub fn run_all(root: &Path) -> FaultReport {
    let mut scenarios = Vec::new();
    for scenario in [
        scenario_normal,
        scenario_write_fail,
        scenario_partial_write,
        scenario_unknown_write,
        scenario_unknown_full_write,
        scenario_restore_fail_after_partial,
        scenario_restore_fail_then_manual_retry,
        scenario_off_restore_fail,
        scenario_off_unknown,
        scenario_complete_but_corrupt,
    ] {
        scenarios.push(scenario(root));
    }
    let failures = scenarios
        .iter()
        .filter(|scenario| !scenario.passed)
        .flat_map(|scenario| {
            scenario
                .failed_checks
                .iter()
                .map(move |check| format!("{}: {check}", scenario.name))
        })
        .collect();
    FaultReport {
        schema: "aeloc-e37b-fault-report/1",
        work_root: root.display().to_string(),
        scenarios,
        failures,
    }
}
