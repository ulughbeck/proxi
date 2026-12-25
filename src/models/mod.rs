//! What the upstreams say about each model, learned from the accounts' model lists, and the file that keeps those
//! lists between runs. Proxi ships no model list of its own.
//!
//! An entry has `id`, and may have `display_name`, `context_length`, `max_completion_tokens`, `thinking`,
//! `input_modalities`, and `client`. Without `thinking`, reasoning support is unknown; `false` means it does not
//! reason; `true` means its controls are unknown; an object describes its controls (see
//! [`crate::thinking::Support`]). `input_modalities` lists the inputs the upstream says the model reads. `client` is
//! the upstream's own entry, served unchanged to that upstream's client.
//!
//! A model is the same on every account, so the file keeps one entry per model and only IDs for each account.

pub(crate) mod client;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{OnceLock, RwLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn known() -> &'static RwLock<HashMap<String, Value>> {
    static KNOWN: OnceLock<RwLock<HashMap<String, Value>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

/// Merges entries from a model list. A field another list already filled is replaced only by a value, so a sparse
/// list does not erase what a richer one reported.
pub fn learn(models: &[Value]) {
    let mut known = known().write().unwrap_or_else(std::sync::PoisonError::into_inner);
    for model in models {
        let (Some(id), Some(fields)) = (model["id"].as_str(), model.as_object()) else { continue };
        let entry = known.entry(id.to_string()).or_insert_with(|| json!({ "id": id }));
        for (field, value) in fields {
            if !value.is_null() {
                entry[field] = value.clone();
            }
        }
    }
}

/// Records that a model rejected reasoning settings, so later requests leave them out.
pub fn learn_no_reasoning(model: &str) {
    learn(&[json!({ "id": model, "thinking": false })]);
}

/// Runs `f` on the borrowed entry for a model ID, or for the newest dated snapshot of an undated alias such as
/// `claude-sonnet-4-5`, without cloning the entry's `client` blob.
pub fn with<R>(model: &str, f: impl FnOnce(&Value) -> R) -> Option<R> {
    let known = known().read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = known.get(model) {
        return Some(f(entry));
    }
    known
        .iter()
        .filter_map(|(id, entry)| {
            let date = id.strip_prefix(model)?.strip_prefix('-')?;
            (date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit())).then_some((date, entry))
        })
        .max_by_key(|(date, _)| *date)
        .map(|(_, entry)| f(entry))
}

/// The entry for a model ID, or for the newest dated snapshot of an undated alias such as `claude-sonnet-4-5`.
pub fn get(model: &str) -> Option<Value> {
    with(model, Value::clone)
}

/// One account's model list, as last read from its upstream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Listed {
    pub provider: String,
    pub read: DateTime<Utc>,
    /// The client version the provider presented as when it read the list.
    #[serde(default)]
    pub client_version: Option<String>,
    pub ids: Vec<String>,
    /// A family may resolve to different upstream models on each plan.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<String, Vec<String>>,
}

impl Listed {
    pub fn contains(&self, model: &str) -> bool {
        self.ids.iter().any(|id| id == model)
    }
}

/// Saving borrows the lists, so they are not copied to be written.
#[derive(Default, Serialize, Deserialize)]
struct File<'a> {
    #[serde(default)]
    models: BTreeMap<String, Value>,
    #[serde(default)]
    accounts: Cow<'a, BTreeMap<String, Listed>>,
}

/// Reads the cache file, learns its models, and returns the lists by account name. A missing or unreadable file is
/// an empty cache, and the lists are read again from the upstreams.
pub fn load(path: &Path) -> BTreeMap<String, Listed> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            tracing::warn!("could not read the model cache {}: {error}", path.display());
            return BTreeMap::new();
        }
    };
    match serde_json::from_str::<File>(&text) {
        Ok(file) => {
            learn(&file.models.into_values().collect::<Vec<_>>());
            file.accounts.into_owned()
        }
        Err(error) => {
            tracing::warn!("ignoring the model cache {}: {error}", path.display());
            BTreeMap::new()
        }
    }
}

/// Replaces the cache file with these lists and the entries they name. Models no account lists are left out.
pub fn save(path: &Path, accounts: &BTreeMap<String, Listed>) -> crate::Result<()> {
    let models = {
        let known = known().read().unwrap_or_else(std::sync::PoisonError::into_inner);
        accounts
            .values()
            .flat_map(|listed| &listed.ids)
            .filter_map(|id| Some((id.clone(), known.get(id)?.clone())))
            .collect()
    };
    let file = File { models, accounts: Cow::Borrowed(accounts) };
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut temp, &file)?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
