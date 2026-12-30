//! The models Codex can switch to, and the settings a send changes.

use serde_json::{Value, json};

use super::{ADAPTER, Session, invalid};
use crate::agents::{AgentConfig, AgentModel, AgentSendOptions};
use crate::{BoxliteError, BoxliteResult};

/// Pages one model list may take; Codex chooses their size.
const MAX_PAGES: usize = 20;
/// Bytes of names one model list may hold, over all its pages.
pub(super) const MAX_LIST_BYTES: usize = 1024 * 1024;

struct Listed {
    model: AgentModel,
    default_reasoning: Option<String>,
}

/// The model and effort a thread reports. Starting and resuming a thread
/// report them beside it, reading one inside it.
pub(super) fn reported(response: &Value) -> (Option<String>, Option<String>) {
    let text = |field: &str| {
        [&response[field], &response["thread"][field]]
            .into_iter()
            .find_map(Value::as_str)
            .map(str::to_owned)
    };
    (text("model"), text("reasoningEffort"))
}

/// Whether `options` name a model or effort other than the current one.
pub(super) fn changes(config: &AgentConfig, options: &AgentSendOptions) -> bool {
    let differs = |asked: &Option<String>, now| asked.is_some() && asked != now;
    differs(&options.model, &config.model) || differs(&options.reasoning, &config.reasoning)
}

impl Session {
    pub(super) async fn read_models(&self) -> BoxliteResult<Vec<AgentModel>> {
        let listed = self.list_models().await?;
        Ok(listed.into_iter().map(|entry| entry.model).collect())
    }

    /// The model and effort to start a turn with. Codex keeps a thread's effort
    /// when only its model changes, so a new model gets its own default here.
    ///
    /// Codex lists the models it was released with. It runs others too, such as
    /// one of a provider it does not know, so those pass unchecked.
    pub(super) async fn selection(
        &self,
        config: &AgentConfig,
        options: &AgentSendOptions,
    ) -> BoxliteResult<(Option<String>, Option<String>)> {
        let given = [&options.model, &options.reasoning];
        if given.iter().any(|value| value.as_deref() == Some("")) {
            return Err(BoxliteError::InvalidArgument(format!(
                "{ADAPTER}: model and reasoning cannot be empty"
            )));
        }
        let asked = (options.model.clone(), options.reasoning.clone());
        if !changes(config, options) {
            return Ok(asked);
        }
        let model = options.model.as_ref().or(config.model.as_ref());
        let listed = self.list_models().await?;
        let Some(entry) = listed.iter().find(|entry| Some(&entry.model.id) == model) else {
            return Ok(asked);
        };
        match &options.reasoning {
            Some(level) if !entry.model.reasoning_levels.contains(level) => {
                Err(BoxliteError::InvalidArgument(format!(
                    "{ADAPTER}: {:?} has no reasoning level {level:?}",
                    entry.model.id
                )))
            }
            Some(_) => Ok(asked),
            None => Ok((asked.0, entry.default_reasoning.clone())),
        }
    }

    async fn list_models(&self) -> BoxliteResult<Vec<Listed>> {
        let mut listed = Vec::new();
        let mut bytes = 0;
        let mut cursor = Value::Null;
        for _ in 0..MAX_PAGES {
            let params = json!({ "cursor": cursor });
            let mut reply = self.client.read("model/list", params).await?;
            let entries = reply["data"].as_array();
            let entries = entries.ok_or_else(|| invalid("model list without data"))?;
            for entry in entries.iter().filter_map(offered) {
                bytes += size(&entry);
                if bytes > MAX_LIST_BYTES {
                    return Err(BoxliteError::ResourceExhausted(format!(
                        "{ADAPTER}: the model list is over {MAX_LIST_BYTES} bytes"
                    )));
                }
                listed.push(entry);
            }
            cursor = reply["nextCursor"].take();
            if cursor.is_null() {
                return Ok(listed);
            }
        }
        Err(invalid("model list does not end"))
    }
}

/// What a model takes in memory, names included.
fn size(entry: &Listed) -> usize {
    let model = &entry.model;
    let levels = model.reasoning_levels.iter();
    let levels = levels.map(|level| size_of::<String>() + level.len());
    let default = entry.default_reasoning.as_ref().map_or(0, String::len);
    size_of::<Listed>() + model.id.len() + model.name.len() + default + levels.sum::<usize>()
}

fn offered(entry: &Value) -> Option<Listed> {
    if entry["hidden"] == true {
        return None;
    }
    let id = entry["model"].as_str()?;
    let levels = entry["supportedReasoningEfforts"].as_array();
    Some(Listed {
        model: AgentModel {
            id: id.to_owned(),
            name: entry["displayName"].as_str().unwrap_or(id).to_owned(),
            reasoning_levels: levels
                .into_iter()
                .flatten()
                .filter_map(|level| level["reasoningEffort"].as_str())
                .map(str::to_owned)
                .collect(),
        },
        default_reasoning: entry["defaultReasoningEffort"].as_str().map(str::to_owned),
    })
}
