use std::{fs, io, path::Path};

use serde_json::{Value, json};

use crate::{Error, Workbench};

impl Workbench {
    pub(crate) fn stop_and_clear_dictionary(&mut self) -> Result<Value, Error> {
        self.require_idle_dictionary()?;
        if self.dictionary.clear_count()? == 0 {
            return Err(Error::Input("词典已为空"));
        }
        self.auto_translation.enable(&self.root, false)?;
        self.engine_stop()?;
        let mut result = self.dictionary.clear()?;
        self.translation.reset_draft_after_dictionary_clear();

        let engine_dir = self.root.join("engine_dict");
        let clean = remove_files(
            &engine_dir,
            &[
                "scoped_popup.json",
                "extra_overrides.json",
                "extra_overrides.dat",
                "enum_fill_20261011.dat",
                "term_fix.json",
                "term_fix.dat",
            ],
        );
        let undo_clean = remove_files(&self.root, &["dictionary-clear-undo.json"]);
        if !clean || !undo_clean {
            result["cleanupWarning"] = json!("词典已清空，部分旧缓存文件未能清理。");
        }
        Ok(result)
    }

    pub(crate) fn restore_cleared_dictionary(&mut self) -> Result<Value, Error> {
        self.require_idle_dictionary()?;
        self.auto_translation.reset();
        let mut result = self.dictionary.undo_clear()?;
        self.clear_legacy_undo(&mut result);
        Ok(result)
    }

    fn require_idle_dictionary(&self) -> Result<(), Error> {
        if self.translation.busy()
            || self.panel.busy()
            || self.engine_job.is_some()
            || self.plugin_scan.is_some()
            || self.settings_ui.installing_update()
        {
            return Err(Error::Input("请等待当前操作完成"));
        }
        Ok(())
    }

    fn clear_legacy_undo(&self, result: &mut Value) {
        if !remove_files(&self.root, &["dictionary-clear-undo.json"]) {
            result["cleanupWarning"] = json!("旧版撤销文件仍被占用，当前词典已保存。");
        }
    }
}

fn remove_files(directory: &Path, files: &[&str]) -> bool {
    let mut removed = true;
    for file in files {
        if let Err(error) = fs::remove_file(directory.join(file))
            && error.kind() != io::ErrorKind::NotFound
        {
            removed = false;
        }
    }
    removed
}
