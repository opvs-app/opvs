use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::Value;
use tracing::warn;

const STORAGE_FILE_NAME: &str = "storage.json";
const MAX_KEYS: usize = 256;
const MAX_KEY_LEN: usize = 128;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_TOTAL_BYTES: usize = 512 * 1024;

/// Изолированное key-value хранилище конкретного плагина (`plugins/<id>/storage.json`).
pub struct PluginStorage {
    path: PathBuf,
    data: BTreeMap<String, Value>,
}

impl PluginStorage {
    /// Открывает хранилище в каталоге плагина. Отсутствующий или битый JSON не роняет плагин.
    pub fn open(plugin_dir: &Path) -> Self {
        let path = plugin_dir.join(STORAGE_FILE_NAME);
        let data = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_TOTAL_BYTES as u64 => {
                match fs::read_to_string(&path) {
                    Ok(raw) => match serde_json::from_str::<BTreeMap<String, Value>>(&raw) {
                        Ok(map) => map,
                        Err(err) => {
                            warn!(
                                path = %path.display(),
                                "Повреждённый storage.json плагина, старт с пустым хранилищем: {err}"
                            );
                            BTreeMap::new()
                        }
                    },
                    Err(err) => {
                        warn!(path = %path.display(), "Не удалось прочитать storage.json: {err}");
                        BTreeMap::new()
                    }
                }
            }
            Ok(meta) if meta.len() > MAX_TOTAL_BYTES as u64 => {
                warn!(
                    path = %path.display(),
                    bytes = meta.len(),
                    "storage.json превышает лимит {MAX_TOTAL_BYTES} байт, проигнорирован"
                );
                BTreeMap::new()
            }
            _ => BTreeMap::new(),
        };

        Self { path, data }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    pub fn keys(&self) -> Vec<String> {
        self.data.keys().cloned().collect()
    }

    pub fn set(&mut self, key: &str, value: Value) -> Result<()> {
        validate_key(key)?;
        if value.is_null() {
            let _ = self.remove(key)?;
            return Ok(());
        }

        let val_bytes = serde_json::to_vec(&value)
            .context("ошибка сериализации значения для storage")?
            .len();
        if val_bytes > MAX_VALUE_BYTES {
            bail!("значение превышает лимит {MAX_VALUE_BYTES} байт");
        }

        if !self.data.contains_key(key) && self.data.len() >= MAX_KEYS {
            bail!("превышен лимит числа ключей в storage ({MAX_KEYS})");
        }

        let prev = self.data.insert(key.to_string(), value);
        if let Err(err) = self.persist() {
            match prev {
                Some(old) => {
                    self.data.insert(key.to_string(), old);
                }
                None => {
                    self.data.remove(key);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn remove(&mut self, key: &str) -> Result<bool> {
        let Some(prev) = self.data.remove(key) else {
            return Ok(false);
        };
        if let Err(err) = self.persist() {
            self.data.insert(key.to_string(), prev);
            return Err(err);
        }
        Ok(true)
    }

    pub fn clear(&mut self) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let backup = std::mem::take(&mut self.data);
        if let Err(err) = self.persist() {
            self.data = backup;
            return Err(err);
        }
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let serialized =
            serde_json::to_vec_pretty(&self.data).context("ошибка сериализации storage.json")?;
        if serialized.len() > MAX_TOTAL_BYTES {
            bail!("общий размер storage.json превышает лимит {MAX_TOTAL_BYTES} байт");
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("не удалось создать каталог {}", parent.display()))?;
        }

        let tmp_path = self.path.with_extension("json.tmp");
        fs::write(&tmp_path, &serialized)
            .with_context(|| format!("не удалось записать {}", tmp_path.display()))?;
        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err)
                .with_context(|| format!("не удалось атомарно обновить {}", self.path.display()));
        }
        Ok(())
    }
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_LEN {
        bail!("ключ storage должен быть длиной от 1 до {MAX_KEY_LEN} байт");
    }
    if key.chars().any(|c| c.is_control()) {
        bail!("ключ storage не может содержать управляющие символы");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opvs_storage_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn persists_gets_removes_and_clears_values() {
        let dir = temp_dir("crud");
        {
            let mut st = PluginStorage::open(&dir);
            st.set("token", json!("abc-123")).unwrap();
            st.set("prefs", json!({"quality": 1080, "sub": true}))
                .unwrap();
            assert_eq!(st.keys(), vec!["prefs".to_string(), "token".to_string()]);
        }

        // Повторное открытие читает сохранённые данные с диска
        let mut reopened = PluginStorage::open(&dir);
        assert_eq!(reopened.get("token"), Some(&json!("abc-123")));
        assert_eq!(reopened.get("prefs").unwrap()["quality"], json!(1080));

        assert!(reopened.remove("token").unwrap());
        assert!(!reopened.remove("token").unwrap());
        assert!(reopened.get("token").is_none());

        // Запись null удаляет ключ
        reopened.set("prefs", Value::Null).unwrap();
        assert!(reopened.keys().is_empty());

        reopened.set("a", json!(1)).unwrap();
        reopened.clear().unwrap();
        assert!(reopened.keys().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_key_and_size_limits_with_rollback() {
        let dir = temp_dir("limits");
        let mut st = PluginStorage::open(&dir);

        assert!(st.set("", json!(1)).is_err());
        assert!(st.set("bad\nkey", json!(1)).is_err());

        let huge = "x".repeat(MAX_VALUE_BYTES + 10);
        assert!(st.set("big", json!(huge)).is_err());
        assert!(st.get("big").is_none());

        // Заполняем до лимита общей квоты — откат должен сохранить прежние ключи
        let chunk = "a".repeat(60_000);
        let mut inserted = 0usize;
        for i in 0..20 {
            if st.set(&format!("k{i}"), json!(chunk)).is_ok() {
                inserted += 1;
            } else {
                break;
            }
        }
        assert!((5..12).contains(&inserted));
        assert_eq!(st.keys().len(), inserted);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovers_gracefully_from_corrupted_json() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(STORAGE_FILE_NAME), "{not valid json!!!").unwrap();

        let mut st = PluginStorage::open(&dir);
        assert!(st.keys().is_empty());
        st.set("ok", json!(true)).unwrap();
        assert_eq!(st.get("ok"), Some(&json!(true)));

        let _ = fs::remove_dir_all(&dir);
    }
}
