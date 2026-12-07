//! Offline localization for CEP panels and plaintext ScriptUI scripts.

mod cep;
mod files;
mod jsx;
mod signed;
mod text;

pub use signed::verified_signer;

use crate::files::{
    Changes, MAX_FILE, Recovery, Status, Transaction, absolute, atomic_write, digest,
    identity_path, inside, lock, read_optional,
};
use crate::text::Text;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const OVERLAY: &str = ".ae-localizer-ui.js";
pub const COPY_PREFIX: &str = "io.aelocalizer.localized.";
const MAX_TOTAL: usize = 32 * 1024 * 1024;
const MAX_TERMS: usize = 2_000;
const MAX_TEXT: usize = 12_000;

pub type Translations = BTreeMap<String, String>;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("文件操作失败：{0}")]
    Io(#[from] io::Error),
    #[error("记录格式无效：{0}")]
    Json(#[from] serde_json::Error),
    #[error("无法原子写入文件：{0}")]
    Persist(#[from] tempfile::PersistError),
}

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Invalid(message.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Cep,
    Jsx,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub kind: TargetKind,
    pub root: PathBuf,
    pub entry: String,
    pub identifier: String,
    pub name: String,
    pub version: String,
    pub reason: String,
    pub signed: bool,
    pub key: String,
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        let value = path.to_string_lossy();
        if let Some(unc) = value.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(value) = value.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(value));
        }
    }
    Ok(path)
}

pub fn inspect(path: &Path) -> Result<Target> {
    let path = canonical(&absolute(path)?)?;
    let metadata = fs::metadata(&path)?;
    let basename = name(&path);
    let mut target = Target {
        kind: TargetKind::Unsupported,
        root: path.clone(),
        entry: String::new(),
        identifier: String::new(),
        name: basename.clone(),
        version: String::new(),
        reason: String::new(),
        signed: false,
        key: String::new(),
    };
    let kind_name = if metadata.is_dir() {
        let manifest_path = inside(&path, cep::MANIFEST)?;
        if !manifest_path.exists() {
            target.reason = "未找到 CEP manifest；UXP 与原生插件不支持".into();
            "unsupported"
        } else {
            let manifest = cep::manifest(&path)?;
            let identifier = manifest.id.to_ascii_lowercase();
            if matches!(
                identifier.as_str(),
                "com.verse.aelocalizer" | "com.verse.aelocalizer.bridge"
            ) {
                return fail("不修改工具自身的后台连接扩展");
            }
            target.kind = TargetKind::Cep;
            target.entry = cep::MANIFEST.into();
            target.name = manifest.name.unwrap_or(basename);
            target.identifier = manifest.id;
            target.version = manifest.version;
            target.signed = inside(&path, cep::SIGNATURE)?.try_exists()?;
            if identifier.starts_with("com.adobe.") {
                target.reason = "Adobe 内置扩展仅支持查看".into();
            } else if identifier.starts_with(COPY_PREFIX) {
                target.reason = "请在原扩展上更新汉化副本".into();
            }
            "cep"
        }
    } else {
        target.root = path
            .parent()
            .ok_or_else(|| Error::Invalid("缺少脚本目录".into()))?
            .to_owned();
        target.entry = basename.clone();
        target.identifier = basename;
        target.name = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if metadata.is_file() && cep::extension(&target.entry) == "jsx" {
            target.kind = TargetKind::Jsx;
            "jsx"
        } else {
            target.reason = "JSXBIN、混淆脚本、UXP 和原生插件界面不支持".into();
            "unsupported"
        }
    };
    target.key = digest(
        format!(
            "{kind_name}\0{}\0{}\0{}",
            identity_path(&target.root),
            target.identifier,
            target.entry
        )
        .as_bytes(),
    );
    Ok(target)
}

pub fn discover(executables: &[PathBuf], extra: &[PathBuf]) -> (Vec<Target>, Vec<String>) {
    let mut candidates = extra.to_vec();
    let mut folders = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        folders.push(PathBuf::from(appdata).join("Adobe/CEP/extensions"));
    }
    let mut warnings = Vec::new();
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(path) = std::env::var_os(name) {
            folders.push(PathBuf::from(path).join("Common Files/Adobe/CEP/extensions"));
        }
    }
    for folder in folders {
        directory_entries(
            &folder,
            &mut warnings,
            |entry| entry.is_dir(),
            &mut candidates,
        );
    }
    for executable in executables {
        let Some(directory) = executable.parent() else {
            continue;
        };
        let scripts = directory.join("Scripts");
        for folder in [scripts.clone(), scripts.join("ScriptUI Panels")] {
            directory_entries(
                &folder,
                &mut warnings,
                |path| {
                    path.extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            extension.eq_ignore_ascii_case("jsx")
                                || extension.eq_ignore_ascii_case("jsxbin")
                        })
                },
                &mut candidates,
            );
        }
    }
    let mut result = BTreeMap::new();
    for path in candidates {
        match inspect(&path) {
            Ok(target)
                if target
                    .identifier
                    .to_ascii_lowercase()
                    .starts_with(COPY_PREFIX) => {}
            Ok(target) => {
                result.insert(target.key.clone(), target);
            }
            Err(error) => warnings.push(format!("{}：{error}", path.display())),
        }
    }
    let mut result: Vec<_> = result.into_values().collect();
    result.sort_by_cached_key(|target| {
        (target.kind, target.name.to_lowercase(), target.root.clone())
    });
    warnings.sort();
    warnings.dedup();
    (result, warnings)
}

fn directory_entries(
    folder: &Path,
    warnings: &mut Vec<String>,
    filter: impl Fn(&Path) -> bool,
    paths: &mut Vec<PathBuf>,
) {
    match absolute(folder).and_then(|path| fs::read_dir(path).map_err(Error::from)) {
        Ok(entries) => {
            for path in entries.filter_map(|entry| entry.ok().map(|entry| entry.path())) {
                if filter(&path) {
                    paths.push(path);
                }
            }
        }
        Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => warnings.push(format!("{}：{error}", folder.display())),
    }
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{[^{}\r\n]+\}|\{[A-Za-z_][\w.:-]*\}|%(?:\d+\$)?[sdif]|%\d+|\\[nrt]").unwrap()
});
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r\n|\r|\n|\t").unwrap());
static NOT_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?://|[\w.-]+\.(?:js|png|json|css)$)").unwrap());

fn placeholders(text: &str) -> Vec<&str> {
    let mut items: Vec<_> = PLACEHOLDER
        .find_iter(text)
        .map(|token| token.as_str())
        .collect();
    items.sort_unstable();
    items
}

pub fn validate_text(source: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > MAX_TEXT || value.contains('\0') {
        return fail("界面译文为空、过长或含非法字符");
    }
    if placeholders(source) != placeholders(value) {
        return fail("译文占位符或转义不一致");
    }
    if WHITESPACE
        .find_iter(source)
        .map(|matched| matched.as_str())
        .ne(WHITESPACE.find_iter(value).map(|matched| matched.as_str()))
    {
        return fail("译文换行或制表符不一致");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Term {
    pub text: String,
    pub kind: String,
    pub sources: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostics {
    pub scanned_files: usize,
    pub scanned_bytes: usize,
    pub skipped_files: Vec<SkippedFile>,
    pub truncated: bool,
    pub coverage: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkippedFile {
    pub file: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub target: String,
    pub terms: Vec<Term>,
    pub warnings: Vec<String>,
    pub diagnostics: Diagnostics,
    #[serde(skip)]
    hashes: BTreeMap<String, Option<String>>,
    #[serde(skip)]
    pages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub files: Vec<String>,
    pub term_count: usize,
}

pub struct Localizer {
    target: Target,
    home: PathBuf,
    binding_entry: String,
}

impl Localizer {
    pub fn new(target: Target, profile: impl Into<PathBuf>) -> Result<Self> {
        let selected = target_path(&target)?;
        let target = inspect(&selected)?;
        let (home, binding_entry) = files::compatible_home(&absolute(&profile.into())?, &target)?;
        Ok(Self {
            target,
            home,
            binding_entry,
        })
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    fn check_identity(&self) -> Result<Target> {
        let latest = inspect(&target_path(&self.target)?)?;
        if self.target.key != latest.key {
            return fail("目标身份已变化，请重新选择");
        }
        Ok(latest)
    }

    fn recovery(&self) -> Recovery<'_> {
        Recovery {
            target: &self.target,
            directory: self.home.join("recovery"),
            binding_entry: &self.binding_entry,
        }
    }

    pub fn dictionary(&self) -> Result<Translations> {
        let path = inside(&self.home, "dictionary.json")?;
        read_optional(&path, MAX_TOTAL)?.map_or(Ok(Translations::new()), |raw| {
            Ok(serde_json::from_slice(&raw)?)
        })
    }

    pub fn save_dictionary(&self, translations: &Translations) -> Result<()> {
        let _lock = lock(&self.home)?;
        self.dictionary()?;
        for (source, translation) in translations {
            validate_text(source, translation)?;
        }
        let raw = serde_json::to_vec_pretty(translations)?;
        if raw.len() > MAX_TOTAL {
            return fail("面板词典超过文件大小上限");
        }
        atomic_write(&inside(&self.home, "dictionary.json")?, &raw, true)
    }

    pub fn scan(&self) -> Result<Report> {
        let target = self.check_identity()?;
        if target.kind == TargetKind::Unsupported {
            return fail(target.reason);
        }
        let recovery = self.recovery();
        let state = recovery.state()?;
        let mut scan = Scan {
            recovery,
            state,
            terms: Vec::new(),
            term_index: BTreeMap::new(),
            hashes: BTreeMap::new(),
            pages: Vec::new(),
            warnings: BTreeSet::new(),
            diagnostics: Diagnostics {
                coverage: "统计静态可确认词条",
                ..Default::default()
            },
        };
        match target.kind {
            TargetKind::Jsx => {
                let text = scan.read(&target.entry, false)?.unwrap();
                let (sites, warnings) = jsx::analyse(&text.value)
                    .map_err(|error| Error::Invalid(format!("{}：{error}", target.entry)))?;
                let lines = jsx::Lines::new(&text.value);
                for site in sites {
                    let line = lines.number(site.start());
                    scan.term(site.text, site.kind, &target.entry, Some(line));
                }
                scan.warnings.extend(warnings);
            }
            TargetKind::Cep => scan.cep()?,
            TargetKind::Unsupported => unreachable!(),
        }
        if scan.diagnostics.truncated {
            scan.warnings
                .insert("达到 2000 词条上限，本次只返回已列出的词条".into());
        }
        scan.diagnostics.scanned_files = scan.hashes.len();
        if target.kind == TargetKind::Cep {
            scan.hashes
                .insert(OVERLAY.into(), scan.recovery.current(OVERLAY)?);
            scan.hashes.insert(
                cep::SIGNATURE.into(),
                scan.recovery.current(cep::SIGNATURE)?,
            );
        }
        Ok(Report {
            target: target.key,
            terms: scan.terms,
            warnings: scan.warnings.into_iter().collect(),
            diagnostics: scan.diagnostics,
            hashes: scan.hashes,
            pages: scan.pages,
        })
    }

    pub fn preview(&self, report: &Report, translations: &Translations) -> Result<Preview> {
        let (preview, _) = self.prepare(report, translations)?;
        Ok(preview)
    }

    fn check_report(&self, report: &Report) -> Result<Target> {
        let target = self.check_identity()?;
        if report.target != target.key {
            return fail("读取结果属于其他安装副本");
        }
        if !target.reason.is_empty() {
            return fail(target.reason);
        }
        let recovery = self.recovery();
        for (relative, expected) in &report.hashes {
            if recovery.current(relative)? != *expected {
                return fail(format!("读取后文件已变化，请重新读取界面文字：{relative}"));
            }
        }
        Ok(target)
    }

    fn prepare(&self, report: &Report, translations: &Translations) -> Result<(Preview, Changes)> {
        let target = self.check_report(report)?;
        let recovery = self.recovery();
        let state = recovery.state()?;
        let mut words = Translations::new();
        for term in &report.terms {
            if let Some(value) = translations
                .get(&term.text)
                .filter(|value| !value.trim().is_empty() && *value != &term.text)
            {
                validate_text(&term.text, value)?;
                words.insert(term.text.clone(), value.clone());
            }
        }
        if words.is_empty() {
            return fail("没有可应用的译文");
        }
        let mut changes = Changes::new();
        let mut preview_files = Vec::new();
        if target.kind == TargetKind::Jsx {
            let source = baseline(&recovery, &target.entry, state.as_ref())?;
            let (sites, _) = jsx::analyse(&source.value)?;
            let changed = jsx::apply(&source.value, &sites, &words)?;
            preview_files.push(target.entry.clone());
            changes.insert(target.entry, source.encode(&changed)?);
        } else if target.kind == TargetKind::Cep {
            if report.pages.is_empty() {
                return fail("未找到可修改的本地 HTML 页面");
            }
            if recovery.current(OVERLAY)?.is_some()
                && !state.as_ref().is_some_and(|state| state.tracks(OVERLAY))
            {
                return fail("覆盖层文件名已被占用，未覆盖");
            }
            for relative in &report.pages {
                let source = baseline(&recovery, relative, state.as_ref())?;
                preview_files.push(relative.clone());
                changes.insert(relative.clone(), cep::patch_page(&source, relative)?);
            }
            preview_files.push(OVERLAY.into());
            changes.insert(OVERLAY.into(), cep::overlay(&words)?);
        } else {
            return fail("该目标不支持面板汉化");
        }
        if changes.values().any(|bytes| bytes.len() > MAX_FILE * 2)
            || changes.values().map(Vec::len).sum::<usize>() > MAX_TOTAL + MAX_FILE
        {
            return fail("汉化结果超过文件大小上限");
        }
        self.check_report(report)?;
        Ok((
            Preview {
                files: preview_files,
                term_count: words.len(),
            },
            changes,
        ))
    }

    pub fn apply(&self, report: &Report, translations: &Translations) -> Result<usize> {
        let _lock = lock(&self.home)?;
        if self.target.signed || self.check_identity()?.signed {
            return fail("带签名扩展需要 Adobe 官方 ZXPSignCmd 安装独立汉化副本");
        }
        let (_, changes) = self.prepare(report, translations)?;
        self.recovery().apply(&changes, &report.hashes)
    }

    pub fn export_jsx(
        &self,
        report: &Report,
        translations: &Translations,
        destination: &Path,
    ) -> Result<Target> {
        if self.target.kind != TargetKind::Jsx
            || destination
                .extension()
                .and_then(|value| value.to_str())
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("jsx"))
        {
            return fail("仅明文 JSX 支持导出，副本须使用 .jsx 扩展名");
        }
        let destination = absolute(destination)?;
        let (_, changes) = self.prepare(report, translations)?;
        if destination.try_exists()? {
            return fail("明文副本已存在，不覆盖现有文件");
        }
        atomic_write(&destination, &changes[&self.target.entry], false)?;
        inspect(&destination)
    }

    pub fn can_restore(&self) -> Result<bool> {
        let target = self.check_identity()?;
        if target.kind == TargetKind::Unsupported || !target.reason.is_empty() || target.signed {
            return Ok(false);
        }
        Ok(self
            .recovery()
            .state()?
            .is_some_and(|state| state.status != Status::Restored))
    }

    pub fn restore(&self) -> Result<usize> {
        let _lock = lock(&self.home)?;
        let target = self.check_identity()?;
        if target.kind == TargetKind::Unsupported || !target.reason.is_empty() || target.signed {
            return fail("该原文件不支持直接恢复");
        }
        self.recovery().restore()
    }
}

fn target_path(target: &Target) -> Result<PathBuf> {
    if target.kind == TargetKind::Cep || target.entry.is_empty() {
        absolute(&target.root)
    } else {
        inside(&absolute(&target.root)?, &target.entry)
    }
}

fn baseline(recovery: &Recovery<'_>, relative: &str, state: Option<&Transaction>) -> Result<Text> {
    let raw = recovery
        .baseline(relative, state)?
        .ok_or_else(|| Error::Invalid(format!("目标文件不存在：{relative}")))?;
    if raw.len() > MAX_FILE {
        return fail(format!("文件超过 8 MB 扫描上限：{relative}"));
    }
    Text::decode(&raw).map_err(|error| Error::Invalid(format!("{relative}：{error}")))
}

struct Scan<'a> {
    recovery: Recovery<'a>,
    state: Option<Transaction>,
    terms: Vec<Term>,
    term_index: BTreeMap<String, usize>,
    hashes: BTreeMap<String, Option<String>>,
    pages: Vec<String>,
    warnings: BTreeSet<String>,
    diagnostics: Diagnostics,
}

impl Scan<'_> {
    fn read(&mut self, relative: &str, optional: bool) -> Result<Option<Text>> {
        let path = inside(&self.recovery.target.root, relative)?;
        let size = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if optional && error.kind() == io::ErrorKind::NotFound => {
                self.skip(relative, "找不到引用文件");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if optional
            && (size > MAX_FILE as u64
                || self.diagnostics.scanned_bytes as u64 + size > MAX_TOTAL as u64)
        {
            self.skip(relative, "超过扫描大小上限");
            return Ok(None);
        }
        let previous = self.recovery.current(relative)?;
        let raw = self
            .recovery
            .baseline(relative, self.state.as_ref())?
            .ok_or_else(|| Error::Invalid(format!("目标文件不存在：{relative}")))?;
        if raw.len() > MAX_FILE || self.diagnostics.scanned_bytes + raw.len() > MAX_TOTAL {
            if optional {
                self.skip(relative, "超过扫描大小上限");
                return Ok(None);
            }
            return fail(format!("扫描超过 8 MB 单文件或 32 MB 总量上限：{relative}"));
        }
        if self.recovery.current(relative)? != previous
            || (!self
                .state
                .as_ref()
                .is_some_and(|state| state.tracks(relative))
                && previous.as_deref() != Some(digest(&raw).as_str()))
        {
            return fail(format!("扫描时文件已变化，请重新读取：{relative}"));
        }
        self.diagnostics.scanned_bytes += raw.len();
        self.hashes.insert(relative.into(), previous);
        match Text::decode(&raw) {
            Ok(text) => Ok(Some(text)),
            Err(_) if optional => {
                self.skip(relative, "无法识别文件编码");
                Ok(None)
            }
            Err(error) => fail(format!("{relative}：{error}")),
        }
    }

    fn skip(&mut self, relative: &str, reason: &str) {
        self.warnings.insert(format!("{relative}：{reason}"));
        self.diagnostics.skipped_files.push(SkippedFile {
            file: relative.into(),
            reason: reason.into(),
        });
    }

    fn term(&mut self, text: String, kind: &str, relative: &str, line: Option<usize>) {
        if text.chars().count() > MAX_TEXT
            || !text.bytes().any(|byte| byte.is_ascii_alphabetic())
            || text.contains('\0')
            || NOT_LABEL.is_match(&text)
        {
            return;
        }
        let origin = line.map_or_else(|| relative.into(), |line| format!("{relative}:{line}"));
        if let Some(index) = self.term_index.get(&text) {
            let origins = &mut self.terms[*index].sources;
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        } else if self.terms.len() == MAX_TERMS {
            self.diagnostics.truncated = true;
        } else {
            self.term_index.insert(text.clone(), self.terms.len());
            self.terms.push(Term {
                text,
                kind: kind.into(),
                sources: vec![origin],
            });
        }
    }

    fn cep(&mut self) -> Result<()> {
        let text = self.read(cep::MANIFEST, false)?.unwrap();
        if cep::manifest_has_policy(&text.value) {
            return fail("扩展声明了 CSP，未自动修改");
        }
        let manifest = cep::Manifest::parse(&text.value)?;
        let root = &self.recovery.target.root;
        let mut queue: VecDeque<_> = cep::roots(&manifest, root)?.into_iter().collect();
        let mut visited = BTreeSet::new();
        let mut scripts = BTreeSet::new();
        while let Some(relative) = queue.pop_front() {
            let path = inside(root, &relative)?;
            if !visited.insert(identity_path(&path)) {
                continue;
            }
            if visited.len() > 200 {
                return fail("页面引用过多，已停止");
            }
            if !cep::is_page(&relative) {
                self.skip(&relative, "未覆盖页面类型");
                continue;
            }
            let page = self.read(&relative, false)?.unwrap();
            let page = cep::Page::parse(&page.value)
                .map_err(|error| Error::Invalid(format!("{relative}：{error}")))?;
            self.pages.push(relative.clone());
            for (text, kind) in page.terms {
                self.term(text, kind, &relative, None);
            }
            for (tag, link) in page.links {
                let link = match cep::local_link(root, &relative, &link) {
                    Ok(Some(path)) => path,
                    Ok(None) => continue,
                    Err(error) => {
                        self.warnings.insert(error.to_string());
                        continue;
                    }
                };
                if cep::is_page(&link) {
                    queue.push_back(link);
                } else if tag == "script"
                    && cep::allowed_script(&link)
                    && scripts.insert(identity_path(&inside(root, &link)?))
                    && let Some(script) = self.read(&link, true)?
                {
                    for (text, kind, line) in cep::script_labels(&script.value) {
                        self.term(text, kind, &link, Some(line));
                    }
                }
            }
        }
        self.warnings
            .insert("Canvas、自绘、跨域页面及无法静态确认的动态文案可能未覆盖".into());
        Ok(())
    }
}
