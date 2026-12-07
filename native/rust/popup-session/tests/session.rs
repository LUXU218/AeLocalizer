use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use aelocalizer_popup_scan::DiscoveryState;
use aelocalizer_popup_session::{
    BackendRecord, KnownScan, Phase, PopupBackend, PopupSession, Result, ScanMeta, SessionError,
    Target, Translator,
};
use aelocalizer_popup_write::RecordIdentity;

fn target() -> Target {
    Target {
        pid: 4242,
        creation_time: 123,
        image: "AfterFX.exe".into(),
    }
}

#[derive(Clone, Debug)]
enum Fault {
    Complete,
    FailBefore,
    Partial(usize),
}

#[derive(Clone)]
struct FakeRecord {
    identity: RecordIdentity,
    original: Vec<u8>,
    original_capacity: Vec<u8>,
}

#[derive(Clone)]
struct Shared {
    buffer: HashMap<u64, Vec<u8>>,
    writes: VecDeque<Fault>,
    restores: VecDeque<Fault>,
    write_log: Vec<String>,
    restore_log: Vec<String>,
    full_scans: usize,
    known_scans: usize,
    known_prepares: usize,
    known_cancels: usize,
    next_known: Option<(Vec<BackendRecord>, HashSet<u64>)>,
}

impl Shared {
    fn new(records: &[BackendRecord]) -> Self {
        Self {
            buffer: records
                .iter()
                .map(|record| (record.identity.address, record.original_capacity.clone()))
                .collect(),
            writes: VecDeque::new(),
            restores: VecDeque::new(),
            write_log: Vec::new(),
            restore_log: Vec::new(),
            full_scans: 0,
            known_scans: 0,
            known_prepares: 0,
            known_cancels: 0,
            next_known: None,
        }
    }

    fn buffer(&self, address: u64) -> Vec<u8> {
        self.buffer.get(&address).cloned().unwrap_or_default()
    }
}

struct FakeBackend {
    records: Vec<FakeRecord>,
    shared: Arc<Mutex<Shared>>,
    live_scan: bool,
}

impl FakeBackend {
    fn new(records: Vec<FakeRecord>, shared: Arc<Mutex<Shared>>) -> Self {
        Self {
            records,
            shared,
            live_scan: false,
        }
    }

    fn live(mut self) -> Self {
        self.live_scan = true;
        self
    }
}

impl PopupBackend for FakeBackend {
    fn prepare_known_scan(&mut self, _discovery: &DiscoveryState, _visible_streams: &[u64]) {
        self.shared.lock().unwrap().known_prepares += 1;
    }

    fn cancel_prepared_known_scan(&mut self) {
        self.shared.lock().unwrap().known_cancels += 1;
    }

    fn scan_meta(&self) -> ScanMeta {
        ScanMeta {
            diagnostics: serde_json::json!({"encoding": "mbcs"}),
            ..ScanMeta::default()
        }
    }

    fn scan(&mut self, _target: &Target) -> Result<Vec<BackendRecord>> {
        self.shared.lock().unwrap().full_scans += 1;
        Ok(self
            .records
            .iter()
            .map(|record| {
                if !self.live_scan {
                    return BackendRecord {
                        identity: record.identity.clone(),
                        original: record.original.clone(),
                        original_capacity: record.original_capacity.clone(),
                    };
                }
                let capacity = self.shared.lock().unwrap().buffer(record.identity.address);
                let end = capacity
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(capacity.len());
                let mut full = capacity.clone();
                full.resize(record.identity.capacity as usize, 0);
                BackendRecord {
                    identity: record.identity.clone(),
                    original: capacity[..end].to_vec(),
                    original_capacity: full,
                }
            })
            .collect())
    }

    fn scan_known(
        &mut self,
        _target: &Target,
        _discovery: &DiscoveryState,
        _visible_streams: &[u64],
    ) -> Result<Option<KnownScan>> {
        let mut shared = self.shared.lock().unwrap();
        shared.known_scans += 1;
        Ok(shared
            .next_known
            .take()
            .map(|(records, conflicting_pointers)| KnownScan {
                records,
                conflicting_pointers,
            }))
    }

    fn read(&mut self, identity: &RecordIdentity) -> Result<Vec<u8>> {
        Ok(self.shared.lock().unwrap().buffer(identity.address))
    }

    fn write(&mut self, identity: &RecordIdentity, expected: &[u8], target: &[u8]) -> Result<()> {
        let mut shared = self.shared.lock().unwrap();
        shared.write_log.push(format!(
            "{} -> {}",
            identity.address,
            String::from_utf8_lossy(target)
        ));
        let current = shared.buffer(identity.address);
        if !current.starts_with(expected) {
            return Err(SessionError::Message("expected mismatch".into()));
        }
        match shared.writes.pop_front().unwrap_or(Fault::Complete) {
            Fault::Complete => {
                let buffer = shared.buffer.get_mut(&identity.address).unwrap();
                buffer[..target.len()].copy_from_slice(target);
                buffer[target.len()] = 0;
                Ok(())
            }
            Fault::FailBefore => Err(SessionError::Message("injected write failure".into())),
            Fault::Partial(count) => {
                let count = count.min(target.len());
                let buffer = shared.buffer.get_mut(&identity.address).unwrap();
                buffer[..count].copy_from_slice(&target[..count]);
                Err(SessionError::Message(format!(
                    "injected partial write {count}"
                )))
            }
        }
    }

    fn restore(
        &mut self,
        identity: &RecordIdentity,
        expected: Option<&[u8]>,
        original: &[u8],
        original_capacity: &[u8],
    ) -> Result<()> {
        if original.len() + 1 > identity.capacity as usize {
            return Err(SessionError::Message("capacity-exceeded".into()));
        }
        let mut shared = self.shared.lock().unwrap();
        shared.restore_log.push(format!(
            "{} -> {}",
            identity.address,
            String::from_utf8_lossy(original)
        ));
        let current = shared.buffer(identity.address);
        if let Some(expected) = expected
            && !current.starts_with(expected)
        {
            return Err(SessionError::Message("restore expected mismatch".into()));
        }
        match shared.restores.pop_front().unwrap_or(Fault::Complete) {
            Fault::Complete => {
                let buffer = shared.buffer.get_mut(&identity.address).unwrap();
                if buffer.len() < original.len() + 1 {
                    *buffer = original_capacity.to_vec();
                } else {
                    buffer[..original.len()].copy_from_slice(original);
                    buffer[original.len()] = 0;
                }
                Ok(())
            }
            Fault::FailBefore => Err(SessionError::Message("injected restore failure".into())),
            Fault::Partial(count) => {
                let count = count.min(original.len());
                let buffer = shared.buffer.get_mut(&identity.address).unwrap();
                buffer[..count].copy_from_slice(&original[..count]);
                Err(SessionError::Message(format!(
                    "injected partial restore {count}"
                )))
            }
        }
    }
}

struct FakeTranslator {
    key: String,
    targets: HashMap<Vec<u8>, Vec<u8>>,
}

impl Translator for FakeTranslator {
    fn key(&self) -> String {
        self.key.clone()
    }

    fn translate(&self, original: &[u8], _effect: &str, _parameter: &str) -> Result<Vec<u8>> {
        Ok(self
            .targets
            .get(original)
            .cloned()
            .unwrap_or_else(|| original.to_vec()))
    }
}

fn identity(address: u64, guid: &str, capacity: u64) -> RecordIdentity {
    RecordIdentity {
        effect_match_name: "Effect".into(),
        match_name: format!("Effect-{address:X}"),
        address,
        guid: guid.into(),
        parent: 0x100,
        pointer: 0x1000 + address,
        offset: 0x70,
        capacity,
        popup_vt: 0x9000,
    }
}

fn record(address: u64, guid: &str, original: &[u8]) -> FakeRecord {
    let mut capacity = original.to_vec();
    capacity.push(0);
    capacity.resize(capacity.len() + 8, 0);
    FakeRecord {
        identity: identity(address, guid, capacity.len() as u64),
        original: original.to_vec(),
        original_capacity: capacity,
    }
}

fn records() -> Vec<FakeRecord> {
    vec![
        record(0x2000, "aabb", b"Red|Green"),
        record(0x2100, "ccdd", b"Blue|Open"),
    ]
}

fn translator(key: &str, red: &[u8], blue: &[u8]) -> FakeTranslator {
    let mut targets = HashMap::new();
    targets.insert(b"Red|Green".to_vec(), red.to_vec());
    targets.insert(b"Blue|Open".to_vec(), blue.to_vec());
    FakeTranslator {
        key: key.into(),
        targets,
    }
}

fn setup(faults: Vec<Fault>, restore_faults: Vec<Fault>) -> (PopupSession, Arc<Mutex<Shared>>) {
    let records = records();
    let backend_records: Vec<BackendRecord> = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    let shared = Arc::new(Mutex::new(Shared::new(&backend_records)));
    shared.lock().unwrap().writes = faults.into();
    shared.lock().unwrap().restores = restore_faults.into();
    let backend = FakeBackend::new(records, shared.clone());
    (
        PopupSession::with_backend(target(), Box::new(backend)),
        shared,
    )
}

fn assert_text(shared: &Arc<Mutex<Shared>>, address: u64, expected: &[u8]) {
    let actual = shared.lock().unwrap().buffer(address);
    assert!(actual.starts_with(expected), "buffer={}", hex_fmt(&actual));
    assert_eq!(actual[expected.len()], 0, "missing NUL");
}

fn queue_known(
    shared: &Arc<Mutex<Shared>>,
    records: &[FakeRecord],
    conflicts: impl IntoIterator<Item = u64>,
) {
    let mut shared = shared.lock().unwrap();
    let snapshots = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    shared.next_known = Some((snapshots, conflicts.into_iter().collect()));
}

#[test]
fn warm_enable_checks_fresh_records_and_uses_current_dictionary() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    session
        .apply_on(&translator("one", b"R|G", b"B|O"))
        .unwrap();
    session.restore().unwrap();
    assert_text(&shared, 0x2000, b"Red|Green");
    let changed = record(0x2000, "aabb", b"Red|Green|Gold");
    let appended = record(0x2200, "eeff", b"Black|White");
    {
        let mut shared = shared.lock().unwrap();
        shared
            .buffer
            .insert(0x2000, changed.original_capacity.clone());
        shared
            .buffer
            .insert(0x2200, appended.original_capacity.clone());
    }
    let mut known = records();
    known[0] = changed;
    known.push(appended);
    queue_known(&shared, &known, []);
    let mut updated = translator("two", b"RED|GREEN", b"BLUE|OPEN");
    updated
        .targets
        .insert(b"Red|Green|Gold".to_vec(), b"RED|GREEN|GOLD".to_vec());
    updated
        .targets
        .insert(b"Black|White".to_vec(), b"BLACK|WHITE".to_vec());
    session.apply_on(&updated).unwrap();
    assert!(session.background_discovery_pending());
    assert_text(&shared, 0x2000, b"RED|GREEN|GOLD");
    assert_text(&shared, 0x2200, b"BLACK|WHITE");
    session.restore().unwrap();
    assert!(!session.background_discovery_pending());
    assert_text(&shared, 0x2000, b"Red|Green|Gold");
    assert_text(&shared, 0x2200, b"Black|White");
    let shared = shared.lock().unwrap();
    assert_eq!((shared.full_scans, shared.known_scans), (1, 1));
}

#[test]
fn known_scan_can_prefetch_only_after_restore_and_off_discards_it() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let discovery = DiscoveryState::new();
    let t = translator("one", b"R|G", b"B|O");
    session.prepare_known_scan(&discovery, &[100]);
    session.apply_on(&t).unwrap();
    session.prepare_known_scan(&discovery, &[100]);
    assert_eq!(shared.lock().unwrap().known_prepares, 0);
    session.restore().unwrap();
    session.prepare_known_scan(&discovery, &[100]);
    assert_eq!(shared.lock().unwrap().known_prepares, 1);
    session.restore().unwrap();
    assert_text(&shared, 0x2000, b"Red|Green");
    let shared = shared.lock().unwrap();
    assert_eq!(shared.known_cancels, 2);
    assert_eq!((shared.full_scans, shared.known_scans), (1, 0));
}

#[test]
fn incomplete_background_scan_keeps_verification_and_off_available() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let t = translator("one", b"R|G", b"B|O");
    session.apply_on(&t).unwrap();
    shared
        .lock()
        .unwrap()
        .buffer
        .insert(0x2000, records()[0].original_capacity.clone());
    session
        .apply_on_with_discovery(&t, &DiscoveryState::new(), &[1234], true)
        .unwrap();
    assert_eq!(session.phase(), Phase::Applied);
    assert_eq!(
        session.diagnostics()["background_scan_error"],
        "popup-discovery-cache-unavailable"
    );
    assert_text(&shared, 0x2000, b"R|G");
    session.restore().unwrap();
    assert_text(&shared, 0x2000, b"Red|Green");
    assert!(!session.background_discovery_pending());
    assert_eq!(session.diagnostics()["background_scan_error"], "");
}

#[test]
fn warm_miss_scans_full_and_lost_session_does_not_reuse() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let t = translator("one", b"R|G", b"B|O");
    session.apply_on(&t).unwrap();
    session.restore().unwrap();
    session.apply_on(&t).unwrap();
    assert!(!session.background_discovery_pending());
    assert!(session.session_lost(true));
    session.apply_on(&t).unwrap();
    let shared = shared.lock().unwrap();
    assert_eq!((shared.full_scans, shared.known_scans), (3, 1));
}

#[test]
fn background_scan_restores_a_new_alias_and_leaves_other_owners_active() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let mut t = translator("one", b"R|G", b"B|O");
    t.targets
        .insert(b"Black|White".to_vec(), b"BLACK|WHITE".to_vec());
    session.apply_on(&t).unwrap();
    let appended = record(0x2200, "eeff", b"Black|White");
    shared
        .lock()
        .unwrap()
        .buffer
        .insert(0x2200, appended.original_capacity.clone());
    let prior = records();
    queue_known(&shared, &[appended], [prior[0].identity.pointer]);
    session
        .apply_on_with_discovery(&t, &DiscoveryState::new(), &[], true)
        .unwrap();
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"B|O");
    assert_text(&shared, 0x2200, b"BLACK|WHITE");
    session.restore().unwrap();
    assert_text(&shared, 0x2100, b"Blue|Open");
    assert_text(&shared, 0x2200, b"Black|White");
    let shared = shared.lock().unwrap();
    assert_eq!((shared.full_scans, shared.known_scans), (1, 1));
}

#[test]
fn capture_reports_original_menu_options_while_translation_is_active() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    session
        .apply_on(&translator("fixture", b"R|G", b"B|O"))
        .unwrap();
    assert_text(&shared, 0x2000, b"R|G");
    let definitions = session.capture_definitions();
    assert_eq!(definitions.len(), 2);
    let red = definitions
        .iter()
        .find(|definition| definition.options == ["Red", "Green"])
        .unwrap();
    assert_eq!(red.encoding, "mbcs");
    assert_eq!(
        red.capacity,
        record(0x2000, "aabb", b"Red|Green").identity.capacity
    );
    assert!(!red.display_only);
}

fn hex_fmt(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn roundtrip_is_idempotent() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    let first = session.apply_on(&t).unwrap();
    assert_eq!(first.changed, 2);
    assert_eq!(first.written, 2);
    assert_eq!(session.phase(), Phase::Applied);
    assert_text(&shared, 0x2000, b"RedX|GreenX");

    let writes = shared.lock().unwrap().write_log.len();
    session.apply_on(&t).unwrap();
    assert_eq!(shared.lock().unwrap().write_log.len(), writes);

    session.restore().unwrap();
    assert_eq!(session.phase(), Phase::Off);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");

    let restores = shared.lock().unwrap().restore_log.len();
    assert!(session.close());
    assert!(session.close());
    assert_eq!(shared.lock().unwrap().restore_log.len(), restores);
}

#[test]
fn off_with_no_recovery_file_leaves_the_scanner_idle() {
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(Mutex::new(Shared::new(&[])));
    let mut session = PopupSession::with_backend_and_store(
        target(),
        Box::new(FakeBackend::new(records(), shared)),
        Some(dir.path().to_path_buf()),
    );
    session.restore().unwrap();
    assert_eq!(session.phase(), Phase::Off);
    assert_eq!(session.diagnostics()["records"], 0);
}

#[test]
fn partial_write_recovers_then_can_retry() {
    let (mut session, shared) = setup(vec![Fault::Partial(4)], Vec::new());
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    assert!(session.apply_on(&t).is_err());
    assert_eq!(session.phase(), Phase::FailedRestored);
    assert!(session.error().contains("已安全恢复原文"));
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");

    session.apply_on(&t).unwrap();
    assert_eq!(session.phase(), Phase::Applied);
    assert_text(&shared, 0x2000, b"RedX|GreenX");
    session.restore().unwrap();
}

#[test]
fn restore_failure_blocks_on_until_retry() {
    let (mut session, shared) = setup(Vec::new(), vec![Fault::FailBefore]);
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    session.apply_on(&t).unwrap();
    assert!(session.restore().is_err());
    assert_eq!(session.phase(), Phase::FailedRestoreRequired);
    assert!(session.phase().blocks_on());

    let writes = shared.lock().unwrap().write_log.len();
    assert!(session.apply_on(&t).is_err());
    assert_eq!(shared.lock().unwrap().write_log.len(), writes);
    assert_text(&shared, 0x2000, b"RedX|GreenX");

    session.restore().unwrap();
    assert_eq!(session.phase(), Phase::Off);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn session_loss_restores_or_abandons_by_host_state() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    session.apply_on(&t).unwrap();
    assert!(session.session_lost(true));
    assert_eq!(session.phase(), Phase::Off);
    assert_text(&shared, 0x2000, b"Red|Green");

    session.apply_on(&t).unwrap();
    assert!(session.session_lost(false));
    assert_eq!(session.phase(), Phase::Closed);
    assert_text(&shared, 0x2000, b"RedX|GreenX");
}

#[test]
fn dead_target_discards_only_its_own_persistent_records() {
    use aelocalizer_popup_session::{BaselineEntry, BaselineStore};

    let data = tempfile::tempdir().unwrap();
    let mut store = BaselineStore::load(data.path());
    let entry = BaselineEntry {
        raw: "656e".into(),
        last: "7a68".into(),
        capacity: 3,
        address: 0x100,
        guid: "00112233445566778899aabbccddeeff".into(),
        parent: 0x200,
        pointer: 0x300,
    };
    let expired = "version|flt|tdb|utf8|Effect|Parameter|4242|123|100|300";
    let reused_pid = "version|flt|tdb|utf8|Effect|Parameter|4242|124|100|300";
    let legacy = "version|flt|tdb|utf8|Effect|Parameter";
    for key in [expired, reused_pid, legacy] {
        store.insert(key.into(), entry.clone());
    }
    store.save().unwrap();
    let shared = Arc::new(Mutex::new(Shared::new(&[])));
    let mut session = PopupSession::with_backend_and_store(
        target(),
        Box::new(FakeBackend::new(Vec::new(), shared)),
        Some(data.path().into()),
    );
    assert!(session.session_lost(false));
    let on_disk = BaselineStore::load(data.path());
    assert!(on_disk.get(expired).is_none());
    assert_eq!(on_disk.get(reused_pid), Some(&entry));
    assert_eq!(on_disk.get(legacy), Some(&entry));
}

#[test]
fn agent_loss_requires_matching_bytes_before_recovery() {
    let (mut session, shared) = setup(Vec::new(), vec![Fault::FailBefore]);
    session
        .apply_on(&translator("one", b"RedX|GreenX", b"BlueX|OpenX"))
        .unwrap();
    assert!(!session.session_lost(true));
    let translated = shared.lock().unwrap().buffer(0x2000);
    let mut changed = translated.clone();
    changed[..8].copy_from_slice(b"New|Val\0");
    shared
        .lock()
        .unwrap()
        .buffer
        .insert(0x2000, changed.clone());

    assert!(
        session.restore().is_err(),
        "unexpected bytes must not be overwritten"
    );
    assert!(session.needs_restore());
    assert_eq!(shared.lock().unwrap().buffer(0x2000), changed);

    shared.lock().unwrap().buffer.insert(0x2000, translated);
    assert_eq!(session.restore().unwrap().restored, 2);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn agent_loss_during_partial_write_does_not_overwrite_a_changed_value() {
    let (mut session, shared) = setup(
        vec![Fault::Partial(4)],
        vec![Fault::FailBefore, Fault::FailBefore],
    );
    let mapping = translator("one", b"RedX|GreenX", b"BlueX|OpenX");
    assert!(session.apply_on(&mapping).is_err());
    assert_eq!(session.phase(), Phase::FailedRestoreRequired);
    assert!(!session.session_lost(true));

    let mut changed = shared.lock().unwrap().buffer(0x2000);
    changed[..8].copy_from_slice(b"New|Val\0");
    {
        let mut shared = shared.lock().unwrap();
        shared.restores.clear();
        shared.buffer.insert(0x2000, changed.clone());
    }

    assert!(session.restore().is_err());
    assert!(session.needs_restore());
    assert_eq!(shared.lock().unwrap().buffer(0x2000), changed);
}

#[test]
fn close_retries_restore_failure() {
    let (mut session, shared) = setup(Vec::new(), vec![Fault::FailBefore]);
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    session.apply_on(&t).unwrap();
    assert!(!session.close());
    assert_eq!(session.phase(), Phase::FailedRestoreRequired);
    assert!(session.close());
    assert_eq!(session.phase(), Phase::Closed);
    assert_text(&shared, 0x2000, b"Red|Green");
}

#[test]
fn rebind_same_target_reopens_and_new_target_restores_first() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");

    session.apply_on(&t).unwrap();
    session.restore().unwrap();
    assert!(session.close());
    assert_eq!(session.phase(), Phase::Closed);

    session.rebind(target()).unwrap();
    assert_eq!(session.phase(), Phase::Idle);
    session.apply_on(&t).unwrap();
    assert_eq!(session.phase(), Phase::Applied);
    assert_text(&shared, 0x2000, b"RedX|GreenX");

    let mut other = target();
    other.pid = 5555;
    session.rebind(other).unwrap();
    assert_eq!(session.phase(), Phase::Idle);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn mapping_change_restores_then_reapplies() {
    let (mut session, shared) = setup(Vec::new(), Vec::new());
    let first = translator("one", b"RedX|GreenX", b"BlueX|OpenX");
    let second = translator("two", b"RedY|GreenY", b"BlueY|OpenY");

    session.apply_on(&first).unwrap();
    session.apply_on(&second).unwrap();
    assert_eq!(session.phase(), Phase::Applied);
    assert_text(&shared, 0x2000, b"RedY|GreenY");
    assert_text(&shared, 0x2100, b"BlueY|OpenY");

    session.restore().unwrap();
    assert_text(&shared, 0x2000, b"Red|Green");
}

#[test]
fn restored_profile_scans_on_enable_but_not_on_initial_off() {
    let dir = tempfile::tempdir().unwrap();
    let clean = aelocalizer_popup_session::BaselineStore::load(dir.path());
    clean.save().unwrap();
    let (_, shared) = setup(Vec::new(), Vec::new());
    let backend = FakeBackend::new(records(), shared.clone()).live();
    let mut session = PopupSession::with_backend_and_store(
        target(),
        Box::new(backend),
        Some(dir.path().to_path_buf()),
    );

    assert_eq!(session.restore().unwrap().scanned, 0);
    let on = session
        .apply_on(&translator("one", b"R|G", b"B|O"))
        .unwrap();
    assert_eq!(on.scanned, 2);
    assert_eq!(on.written, 2);
    assert_eq!(session.restore().unwrap().restored, 2);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn first_off_reads_a_baseline_published_after_binding() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = setup(Vec::new(), Vec::new());
    let bind = || {
        PopupSession::with_backend_and_store(
            target(),
            Box::new(FakeBackend::new(records(), shared.clone()).live()),
            Some(dir.path().to_path_buf()),
        )
    };
    let mut recovery = bind();
    let mut previous = bind();
    previous
        .apply_on(&translator("one", b"R|G", b"B|O"))
        .unwrap();
    drop(previous);

    let off = recovery.restore().unwrap();
    assert_eq!(off.scanned, 2);
    assert_eq!(off.restored, 2);
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn persisted_baseline_restores_after_abnormal_exit() {
    let dir = tempfile::tempdir().unwrap();
    let records = records();
    let backend_records: Vec<BackendRecord> = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    let shared = Arc::new(Mutex::new(Shared::new(&backend_records)));
    let backend = FakeBackend::new(records.clone(), shared.clone()).live();
    let t = translator("one", b"RedX|GreenX", b"BlueX|OpenX");
    {
        let mut first = PopupSession::with_backend_and_store(
            target(),
            Box::new(backend),
            Some(dir.path().to_path_buf()),
        );
        first.apply_on(&t).unwrap();
        assert_eq!(first.phase(), Phase::Applied);
        assert_text(&shared, 0x2000, b"RedX|GreenX");
        // Dropped without restore: the next guard must recover from disk.
    }

    let backend = FakeBackend::new(records, shared.clone()).live();
    let mut second = PopupSession::with_backend_and_store(
        target(),
        Box::new(backend),
        Some(dir.path().to_path_buf()),
    );
    second.restore().unwrap();
    assert_eq!(second.phase(), Phase::Off);
    assert!(!second.needs_restore());
    assert_text(&shared, 0x2000, b"Red|Green");
    assert_text(&shared, 0x2100, b"Blue|Open");
}

#[test]
fn restarted_guard_restores_shortened_popup_from_the_saved_owner() {
    let dir = tempfile::tempdir().unwrap();
    let records = records();
    let buffers: Vec<BackendRecord> = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    let shared = Arc::new(Mutex::new(Shared::new(&buffers)));
    let mut first = PopupSession::with_backend_and_store(
        target(),
        Box::new(FakeBackend::new(records.clone(), shared.clone()).live()),
        Some(dir.path().to_path_buf()),
    );
    first
        .apply_on(&translator("shorter", b"R|G", b"B|O"))
        .unwrap();
    assert_text(&shared, 0x2000, b"R|G");

    // A new scan sees only the current C strings and their terminators.
    // The buffers under them are still the original live allocations.
    let mut rescanned = records;
    for record in &mut rescanned {
        record.identity.capacity = 4;
    }
    let mut restarted = PopupSession::with_backend_and_store(
        target(),
        Box::new(FakeBackend::new(rescanned, shared.clone()).live()),
        Some(dir.path().to_path_buf()),
    );
    // A temporarily unreadable tail must keep shutdown pending.
    let tail = shared
        .lock()
        .unwrap()
        .buffer
        .get_mut(&0x2000)
        .unwrap()
        .pop()
        .unwrap();
    assert!(restarted.restore().is_err());
    assert!(restarted.needs_restore());
    assert!(!restarted.close());
    shared
        .lock()
        .unwrap()
        .buffer
        .get_mut(&0x2000)
        .unwrap()
        .push(tail);
    assert_eq!(restarted.restore().unwrap().restored, 2);
    assert_eq!(
        shared.lock().unwrap().buffer(0x2000),
        buffers[0].original_capacity
    );
    assert_eq!(
        shared.lock().unwrap().buffer(0x2100),
        buffers[1].original_capacity
    );
}

#[test]
fn popup_does_not_write_if_the_recovery_baseline_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir
        .path()
        .join(aelocalizer_popup_session::BASELINE_RELATIVE);
    std::fs::create_dir_all(path).unwrap();
    let records = records();
    let buffers: Vec<BackendRecord> = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    let shared = Arc::new(Mutex::new(Shared::new(&buffers)));
    let mut session = PopupSession::with_backend_and_store(
        target(),
        Box::new(FakeBackend::new(records, shared.clone())),
        Some(dir.path().to_path_buf()),
    );
    assert!(
        session
            .apply_on(&translator("shorter", b"R|G", b"B|O"))
            .is_err()
    );
    assert!(shared.lock().unwrap().write_log.is_empty());
}

#[test]
fn persisted_baseline_never_covers_a_recycled_owner() {
    use aelocalizer_popup_session::{BaselineEntry, BaselineStore};

    let dir = tempfile::tempdir().unwrap();
    let mut store = BaselineStore::load(dir.path());
    let key = aelocalizer_popup_session::baseline::baseline_key("", "Effect", "Effect-2000");
    store.insert(
        key,
        BaselineEntry {
            raw: hex_fmt(b"Red|Green"),
            last: hex_fmt(b"RedX|GreenX"),
            capacity: 12,
            address: 0x2000,
            guid: "aabb".into(),
            parent: 0x100,
            pointer: 0x3008,
        },
    );
    store.save().unwrap();

    let records = records();
    let backend_records: Vec<BackendRecord> = records
        .iter()
        .map(|record| BackendRecord {
            identity: record.identity.clone(),
            original: record.original.clone(),
            original_capacity: record.original_capacity.clone(),
        })
        .collect();
    let shared = Arc::new(Mutex::new(Shared::new(&backend_records)));
    {
        let mut locked = shared.lock().unwrap();
        locked
            .buffer
            .get_mut(&0x2000)
            .unwrap()
            .splice(..11, b"RedX|GreenX".iter().copied());
    }
    let backend = FakeBackend::new(records, shared.clone()).live();
    let mut session = PopupSession::with_backend_and_store(
        target(),
        Box::new(backend),
        Some(dir.path().to_path_buf()),
    );
    session.restore().unwrap();
    assert_eq!(session.phase(), Phase::Off);
    assert_text(&shared, 0x2000, b"RedX|GreenX");
}
