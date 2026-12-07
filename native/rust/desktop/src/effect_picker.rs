use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

use aelocalizer_core::{
    effect_search::{Origin, Query, SearchIndex},
    inventory::Inventory,
};
use aelocalizer_dictionary::Resolution;
use aelocalizer_platform::{
    bridge,
    hosts::{AeHost, EditorTarget},
};
use aelocalizer_translation::CancellationToken;
use serde_json::{Value, json};

use crate::{
    Error,
    auto_translation::{AddedEffect, AdditionEpoch},
};

mod catalog;

static BUILTIN: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../data/effect_names.json")).unwrap_or_default()
});

#[derive(Default)]
pub(crate) struct Picker {
    job: Option<Job>,
    session: Option<Session>,
    message: String,
    error: bool,
    applied: Option<String>,
}

struct Session {
    target: EditorTarget,
    result: Value,
    rows: Vec<Row>,
    index: SearchIndex,
}

struct Row {
    id: String,
    en: String,
    zh: String,
    detail: String,
    version: &'static str,
}

struct Job {
    cancel: CancellationToken,
    output: Receiver<Result<Value, std::io::Error>>,
    operation: Operation,
}

enum Operation {
    Open(EditorTarget),
    Add {
        id: String,
        epoch: Option<AdditionEpoch>,
    },
    Remove,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Picker {
    pub fn open(&mut self, root: &Path) -> Result<(), Error> {
        let target =
            EditorTarget::foreground().ok_or(Error::Input("请在 AE 编辑窗口中使用快速找效果"))?;
        self.dismiss();
        self.start(
            root,
            target.clone(),
            "effectSearch",
            json!({}),
            Operation::Open(target),
        )
    }

    pub fn dismiss(&mut self) {
        *self = Self::default();
    }

    pub fn edit_host(&self) -> Option<&AeHost> {
        self.edit_session()
            .ok()
            .map(|session| session.target.host())
    }

    pub fn add(
        &mut self,
        root: &Path,
        id: &str,
        epoch: Option<AdditionEpoch>,
    ) -> Result<(), Error> {
        let session = self.edit_session()?;
        if !session.rows.iter().any(|row| row.id == id) {
            return Err(Error::Input("找不到这个效果"));
        }
        let mut fields = edit_fields(session, json!([id]));
        if epoch.is_some() {
            fields["collectAddedParameters"] = json!(true);
        }
        self.start(
            root,
            session.target.clone(),
            "applyEffect",
            fields,
            Operation::Add {
                id: id.into(),
                epoch,
            },
        )
    }

    pub fn remove(&mut self, root: &Path, index: usize) -> Result<(), Error> {
        let session = self.edit_session()?;
        let rows = session.result["instances"]
            .as_array()
            .ok_or(Error::Input("找不到效果列表"))?;
        let selected = rows.get(index).ok_or(Error::Input("找不到这个效果"))?;
        let stack = rows
            .iter()
            .filter(|row| row["layerIndex"] == selected["layerIndex"])
            .map(|row| json!({"matchName":row["matchName"],"name":row["name"]}))
            .collect::<Vec<_>>();
        let fields = edit_fields(
            session,
            json!([{
                "layerIndex":selected["layerIndex"],"effectIndex":selected["effectIndex"],"stack":stack,
            }]),
        );
        self.start(
            root,
            session.target.clone(),
            "removeEffect",
            fields,
            Operation::Remove,
        )
    }

    fn edit_session(&self) -> Result<&Session, Error> {
        self.session
            .as_ref()
            .filter(|session| self.job.is_none() && selected_count(&session.result) > 0)
            .ok_or(Error::Input("请在 AE 中选中图层并重新打开快速找效果"))
    }

    fn start(
        &mut self,
        root: &Path,
        target: EditorTarget,
        action: &'static str,
        fields: Value,
        operation: Operation,
    ) -> Result<(), Error> {
        let cancel = CancellationToken::default();
        let work_cancel = cancel.clone();
        let (send, output) = mpsc::channel();
        let root: PathBuf = root.into();
        thread::Builder::new()
            .name("aelocalizer-effect-picker".into())
            .spawn(move || {
                let _ = send.send(bridge::request_editor(
                    &root,
                    &target,
                    action,
                    fields,
                    || work_cancel.is_cancelled(),
                ));
            })?;
        self.job = Some(Job {
            cancel,
            output,
            operation,
        });
        self.error = false;
        self.message = match action {
            "applyEffect" => "正在添加效果…",
            "removeEffect" => "正在删除效果…",
            _ => "正在读取 AE 效果…",
        }
        .into();
        Ok(())
    }

    pub fn poll(
        &mut self,
        inventory: Option<&Inventory>,
        words: &BTreeMap<String, Resolution>,
    ) -> Option<AddedEffect> {
        let job = self.job.as_ref()?;
        let result = match job.output.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(std::io::Error::other("AE 脚本操作已中断")),
        };
        let job = self.job.take().unwrap();
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                self.session = None;
                self.error = true;
                self.message = error.to_string();
                return None;
            }
        };
        match &job.operation {
            Operation::Open(target) => {
                let layers = selected_count(&result);
                self.message = if layers == 0 {
                    "请先在 AE 中选中图层，再重新打开快速找效果。".into()
                } else {
                    format!("已选中 {layers} 个图层")
                };
                self.session = Some(build_session(target.clone(), result, inventory, words));
            }
            Operation::Add { id, epoch }
                if self.session.as_ref().is_some_and(|session| {
                    result["changed"] == selected_count(&session.result)
                }) =>
            {
                self.applied = Some(id.clone());
                let session = self.session.take().expect("checked selected layers");
                if let Some(epoch) = epoch
                    && result["parameters"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty())
                {
                    return Some(AddedEffect {
                        host: session.target.host().clone(),
                        id: id.clone(),
                        epoch: *epoch,
                        capture: result,
                    });
                }
            }
            Operation::Remove if result["changed"] == 1 && result["instances"].is_array() => {
                if let Some(session) = &mut self.session {
                    session.result["instances"] = result["instances"].clone();
                }
                self.message = "已删除，可在 AE 中撤销".into();
            }
            _ => {
                self.session = None;
                self.error = true;
                self.message = "AE 未确认操作，请查看效果控件。".into();
            }
        }
        None
    }

    pub fn view(
        &mut self,
        query: &str,
        selected: bool,
        favorites_only: bool,
        layer: bool,
        favorites: &[String],
        recent: &[String],
    ) -> Value {
        let results = self
            .session
            .as_ref()
            .map(|session| {
                if layer {
                    layer_results(session, query)
                } else {
                    results(session, query, selected, favorites_only, favorites, recent)
                }
            })
            .unwrap_or_default();
        json!({
            "results":results,"busy":self.job.is_some(),"error":self.error,"status":self.message,
            "canApply":self.session.as_ref().is_some_and(|s| selected_count(&s.result) > 0) && self.job.is_none(),
            "applied":self.applied.take(),
        })
    }
}

fn selected_count(result: &Value) -> usize {
    result["selectionSnapshot"]["layers"]
        .as_array()
        .map_or(0, Vec::len)
}

fn edit_fields(session: &Session, operations: Value) -> Value {
    json!({
        "projectToken":session.result["projectToken"],"selectionSnapshot":session.result["selectionSnapshot"],
        "operations":operations,
    })
}

fn build_session(
    target: EditorTarget,
    result: Value,
    inventory: Option<&Inventory>,
    words: &BTreeMap<String, Resolution>,
) -> Session {
    let inventory = inventory.filter(|inv| target.host().image.starts_with(&inv.ae_root));
    let (rows, index) = catalog::index(&result["effects"], inventory, words, &BUILTIN);
    Session {
        target,
        result,
        rows,
        index,
    }
}

fn layer_results(session: &Session, query: &str) -> Vec<Value> {
    let query = catalog::fold(query.trim());
    session.result["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, effect)| {
            let name = effect["name"].as_str()?.trim();
            let other = session.rows.iter().find(|row| effect["matchName"] == row.id);
            let en = other.map_or("", |row| row.en.as_str());
            let zh = other.map_or("", |row| row.zh.as_str());
            if ![name, en, zh].iter().any(|value| catalog::fold(value).contains(&query)) {
                return None;
            }
            let secondary = [en, zh].into_iter().find(|label| !label.is_empty() && *label != name).unwrap_or("");
            let version = other.map_or("", |row| row.version);
            Some(json!({
                "instance":index,
                "zh":name,
                "en":secondary,
                "group":format!("图层 {} · {}",effect["layerIndex"],effect["layerName"].as_str().unwrap_or("")),
                "detail":format!("第 {} 个效果",effect["effectIndex"]),
                "versionLabel":if name.contains(version) { "" } else { version },
            }))
        })
        .collect()
}

fn results(
    session: &Session,
    query: &str,
    selected: bool,
    favorites_only: bool,
    favorites: &[String],
    recent: &[String],
) -> Vec<Value> {
    let full_name = catalog::full_key(query);
    let tokens = catalog::tokens(&full_name);
    let ids = |keys: &[String]| {
        keys.iter()
            .map(|id| id.as_bytes().to_vec())
            .collect::<Vec<_>>()
    };
    session.index.find(Query {
        full_name: full_name.as_bytes(), tokens: &tokens, selected_only: selected, favorites_only,
        favorites: &ids(favorites), recent: &ids(recent), limit: Some(100),
    }).into_iter().map(|(index, origin)| {
        let row = &session.rows[index];
        json!({"match":row.id,"en":row.en,"zh":row.zh,"detail":row.detail,"versionLabel":row.version,
            "favorite":favorites.contains(&row.id),"group":match origin {
                Origin::Favorite => "收藏", Origin::Recent => "最近使用", Origin::Search => "",
            }})
    }).collect()
}
