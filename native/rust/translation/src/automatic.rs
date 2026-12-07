use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::gates::is_cjk;
use crate::{InterruptKind, TermContext, TermContexts, TranslateRequest, Translator, World};

static RASTER_FORMAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:HDV 1080/)?DVCPRO HD (?:720|1080) \([0-9]+(?:\.[0-9]+)?\)\z").unwrap()
});
static NUMBERED_CONTROL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(Color|Point|Layer|Angle) (\d+)\z").unwrap());

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AutoTerm {
    pub kind: String,
    pub effect: String,
    pub parameter: String,
    pub en: String,
    pub display_verified: bool,
}

impl AutoTerm {
    pub fn scope_key(&self) -> String {
        format!("{}\u{1f}{}\u{1f}{}", self.effect, self.parameter, self.en)
    }

    fn identity(&self) -> (&str, &str, &str, &str) {
        (&self.kind, &self.effect, &self.parameter, &self.en)
    }

    fn keep_original(&self) -> bool {
        self.kind == "enum" && RASTER_FORMAT.is_match(&self.en)
    }

    fn context(&self) -> TermContext {
        TermContext {
            kind: self.kind.clone(),
            effect: self.effect.clone(),
            parameter: self.parameter.clone(),
            ..TermContext::default()
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MenuDefinition {
    pub effect: String,
    pub parameter: String,
    pub options: Vec<String>,
    pub encoding: String,
    pub capacity: usize,
    pub display_only: bool,
}

impl MenuDefinition {
    fn owns(&self, term: &AutoTerm) -> bool {
        term.kind == "enum" && self.effect == term.effect && self.parameter == term.parameter
    }

    pub fn fits(&self, words: &BTreeMap<String, String>) -> bool {
        let rendered = self
            .options
            .iter()
            .map(|option| {
                let name = option.trim();
                if name.is_empty() {
                    return option.as_str();
                }
                let scope = format!("{}\u{1f}{}\u{1f}{name}", self.effect, self.parameter);
                words
                    .get(&scope)
                    .filter(|word| !word.is_empty())
                    .or_else(|| words.get(name).filter(|word| !word.is_empty()))
                    .map_or(option.as_str(), String::as_str)
            })
            .collect::<Vec<_>>()
            .join("|");
        let world = match self.encoding.as_str() {
            "utf8" | "utf-8" => World::Utf8,
            "gbk" | "mbcs" => World::Ansi,
            _ => return false,
        };
        world
            .byte_len(&rendered)
            .is_some_and(|bytes| bytes < self.capacity)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AutoTranslationResult {
    pub accepted: Vec<(AutoTerm, String)>,
    pub pending: Vec<(AutoTerm, String)>,
    pub message: String,
    pub blocking_status: u16,
    pub service_confirmed: bool,
}

/// Applies a single request budget across separately scoped instances of the
/// same English name. Terms must already have been verified by the AE capture.
pub fn translate_automatic_terms(
    translator: &mut Translator,
    terms: &[AutoTerm],
    menus: &[MenuDefinition],
    mut on_progress: impl FnMut(usize, usize),
) -> AutoTranslationResult {
    let terms = terms
        .iter()
        .filter(|term| !term.keep_original())
        .collect::<Vec<_>>();
    let total = terms.len();
    let token = translator.cancellation_token();
    let budget = translator.config().budget_usd;
    let actual_key = translator.config().api_key.clone();
    let safe_detail = |message: &str| {
        let text = message.lines().next().unwrap_or("翻译中断");
        let text = if actual_key.is_empty() {
            text.to_owned()
        } else {
            text.replace(&actual_key, "***")
        };
        text.chars().take(140).collect::<String>()
    };
    let mut result = AutoTranslationResult::default();
    let mut groups: Vec<Vec<&AutoTerm>> = Vec::new();
    let mut occurrences = BTreeMap::new();
    for term in terms.iter().copied().take_while(|_| !token.is_cancelled()) {
        if let Some(zh) = contextual_label(term, menus).or_else(|| local_label(term)) {
            result.accepted.push((term.clone(), zh));
        } else {
            let index = occurrences.entry(term.en.as_str()).or_insert(0);
            if *index == groups.len() {
                groups.push(Vec::new());
            }
            groups[*index].push(term);
            *index += 1;
        }
    }
    let mut done = result.accepted.len();
    if done > 0 {
        on_progress(done, total);
    }
    let mut cost = 0.0;
    let mut issues = BTreeMap::new();
    for group in groups {
        if token.is_cancelled() {
            break;
        }
        if cost >= budget {
            result.message = "达到翻译预算上限".into();
            break;
        }
        translator.set_budget_usd(budget - cost);
        let by_name = group
            .iter()
            .map(|term| (term.en.as_str(), *term))
            .collect::<BTreeMap<_, _>>();
        let request = TranslateRequest {
            names: group.iter().map(|term| term.en.clone()).collect(),
            contexts: group
                .iter()
                .map(|term| (term.en.clone(), term.context()))
                .collect::<TermContexts>(),
            ..TranslateRequest::default()
        };
        let (outcome, stopped) =
            match translator.translate(request, |p| on_progress(done + p.done, total)) {
                Ok(outcome) => (outcome, false),
                Err(error) => {
                    result.message = match error.kind {
                        InterruptKind::BudgetExceeded => "达到翻译预算上限",
                        InterruptKind::Cancelled => "补译已取消",
                    }
                    .into();
                    (*error.result, true)
                }
            };
        done += outcome.progress.done;
        cost += outcome.progress.cost_usd;
        result.service_confirmed |= outcome.service_confirmed();
        let issue = outcome
            .errors
            .first()
            .map(|error| safe_detail(error))
            .unwrap_or_default();
        if outcome.blocking_status != 0 {
            result.blocking_status = outcome.blocking_status;
            result.message = if !outcome.progress.message.is_empty() {
                safe_detail(&outcome.progress.message)
            } else if !issue.is_empty() {
                issue
            } else {
                "翻译服务暂时无法接收请求".into()
            };
        } else if result.message.is_empty() {
            result.message = issue;
        }
        for (en, reason) in &outcome.pending {
            if let Some(term) = by_name.get(en.as_str()) {
                issues.insert(term.identity(), safe_detail(reason));
            }
        }
        for entry in outcome.reports.iter().flat_map(|report| &report.entries) {
            let Some(term) = by_name.get(entry.en.as_str()).copied() else {
                continue;
            };
            let zh = if entry.used_zh.is_empty() {
                &entry.zh
            } else {
                &entry.used_zh
            }
            .trim();
            if entry.accepted()
                && zh.chars().any(is_cjk)
                && zh.chars().count() <= 120
                && !zh.contains(['|', '\u{1f}', '\0', '\n', '\r'])
            {
                result.accepted.push((term.clone(), zh.into()));
            } else if !entry.reason.is_empty() {
                issues
                    .entry(term.identity())
                    .or_insert_with(|| safe_detail(&entry.reason));
            }
        }
        if stopped || result.blocking_status != 0 {
            break;
        }
    }
    translator.set_budget_usd(budget);
    let mut seen: BTreeSet<_> = result
        .accepted
        .iter()
        .map(|(term, _)| term.identity())
        .collect();
    for term in terms {
        if seen.insert(term.identity()) {
            let reason = issues.remove(&term.identity()).unwrap_or_else(|| {
                if result.message.is_empty() {
                    "未取得可保存的译文".into()
                } else {
                    result.message.clone()
                }
            });
            result.pending.push((term.clone(), reason));
        }
    }
    result.service_confirmed &= result.message.is_empty() && !token.is_cancelled();
    result
}

/// Returns accepted dropdown terms that would overflow a legacy shared slot.
pub fn unfit_automatic_menu_terms<'a>(
    menus: &[MenuDefinition],
    translated: &'a [(AutoTerm, String)],
    words: &BTreeMap<String, String>,
) -> Vec<&'a AutoTerm> {
    let mut candidate_words = words.clone();
    for (term, zh) in translated {
        if term.kind == "enum" {
            candidate_words.insert(term.scope_key(), zh.clone());
        }
    }
    translated
        .iter()
        .filter_map(|(term, _)| {
            menus
                .iter()
                .any(|menu| {
                    menu.owns(term)
                        && !menu.display_only
                        && menu.options.iter().any(|option| option.trim() == term.en)
                        && !menu.fits(&candidate_words)
                })
                .then_some(term)
        })
        .collect()
}

fn contextual_label(term: &AutoTerm, menus: &[MenuDefinition]) -> Option<String> {
    let mut known = None;
    let en = term.en.to_lowercase();
    for menu in menus.iter().filter(|menu| menu.owns(term)) {
        let family: BTreeSet<_> = menu
            .options
            .iter()
            .map(|option| option.trim().to_lowercase())
            .filter(|option| !option.is_empty())
            .collect();
        let label = if ["in", "out", "in & out", "out & in"]
            .iter()
            .all(|name| family.contains(*name))
        {
            match en.as_str() {
                "in" => "入",
                "out" => "出",
                "in & out" => "先入后出",
                "out & in" => "先出后入",
                _ => return None,
            }
        } else if family.len() == 2 && family.contains("auto") && family.contains("pct. done") {
            match en.as_str() {
                "auto" => "自动",
                "pct. done" => "完成率",
                _ => return None,
            }
        } else {
            return None;
        };
        if known.is_some_and(|known| known != label) {
            return None;
        }
        known = Some(label);
    }
    known.map(str::to_owned)
}

fn local_label(term: &AutoTerm) -> Option<String> {
    if !matches!(term.kind.as_str(), "param" | "checkbox") {
        return None;
    }
    let local = match (
        term.effect.as_str(),
        term.parameter.as_str(),
        term.en.as_str(),
    ) {
        ("BCC3Film Damage", "BCC3Film Damage-5310480", "Color On") => "启用颜色",
        ("BCC3Film Damage", "BCC3Film Damage-5310481", "Flicker On") => "启用闪烁",
        ("BCC3Film Damage", "BCC3Film Damage-5310488", "Shake On") => "启用抖动",
        ("BCC3Film Damage", "BCC3Film Damage-5310474", "Grain On") => "启用颗粒",
        ("BCC3Film Damage", "BCC3Film Damage-5310478", "Dirt On") => "启用污渍",
        ("BCC3Film Damage", "BCC3Film Damage-5310477", "Hair On") => "启用毛发",
        ("BCC3Film Damage", "BCC3Film Damage-5310479", "Scratches On") => "启用划痕",
        ("BCC3Sphere", "BCC3Sphere-0005", "Faces") => "显示面",
        ("BCC Pan and Zoom", "BCC Pan and Zoom-0862" | "BCC Pan and Zoom-0863", "Source") => "来源",
        ("BCC Pan and Zoom", "BCC Pan and Zoom-0867", "Quality") => "品质",
        ("BCC3Sphere", "BCC3Sphere-0036" | "BCC3Sphere-0055" | "BCC3Sphere-0074", "Source") => {
            "光源"
        }
        ("BCC_DUALGRADIENT", "BCC_DUALGRADIENT-1000", "Color 1") => "颜色 1",
        ("BCC_DUALGRADIENT", "BCC_DUALGRADIENT-1005", "Color 2") => "颜色 2",
        ("BCC4Color Choker", "BCC4Color Choker-7929862", "Red Input Black") => "红色输入黑场",
        ("BCC4Color Choker", "BCC4Color Choker-7929868", "Red Input White") => "红色输入白场",
        ("BCC4Color Choker", "BCC4Color Choker-7929864", "Red Choke 1") => "红色收缩 1",
        ("BCC4Color Choker", "BCC4Color Choker-7929870", "Red Choke Mode") => "红色收缩模式",
        ("BCC4Color Choker", "BCC4Color Choker-7929871", "Red Post Blur") => "红色后置模糊",
        ("BCC Particle Illusion", "BCC Particle Illusion-11993108", "Transform / Tracking") => {
            "变换／跟踪"
        }
        ("BCC Particle Illusion", "BCC Particle Illusion-11993146", "Offset Mask / Text") => {
            "偏移蒙版／文本"
        }
        ("BCC Particle Illusion", "BCC Particle Illusion-11993150", "Mask/Text Layer") => {
            "蒙版／文本图层"
        }
        ("BCC Particle Illusion", "BCC Particle Illusion-11993154", "Emission Mask / Text") => {
            "发射蒙版／文本"
        }
        _ => "",
    };
    if !local.is_empty() {
        return Some(local.into());
    }
    let valid_identity = |value: &str| {
        !value.is_empty()
            && value.chars().count() <= 256
            && !value.contains(['\0', '\u{1f}', '\r', '\n'])
    };
    if term.display_verified && valid_identity(&term.effect) && valid_identity(&term.parameter) {
        let captures = NUMBERED_CONTROL.captures(&term.en)?;
        let kind = match &captures[1] {
            "Color" => "颜色",
            "Point" => "点",
            "Layer" => "图层",
            "Angle" => "角度",
            _ => return None,
        };
        return Some(format!("{kind} {}", &captures[2]));
    }
    None
}
