//! The models an OpenCode session can switch to, and the switch itself.

use super::*;
use crate::agents::AgentModel;

/// What OpenCode calls a model's own effort. A session reports it, and a
/// switch accepts it, but the catalog leaves it out of a model's variants.
const DEFAULT_VARIANT: &str = "default";

/// One send at a time per session, so that a send sees the turn admitted
/// before it and every turn runs on the model its caller chose. The service in
/// a Box chooses its session IDs, so the Box is part of the key.
static SENDS: LazyLock<SharedLocks<(BoxID, String)>> = LazyLock::new(Default::default);

/// A session's model as OpenCode addresses it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Selection {
    provider: String,
    model: String,
    variant: String,
}

impl Selection {
    /// `None` for a session created without a model: its first turn chooses one.
    pub(super) fn of(info: &Value) -> Option<Self> {
        let text = |field: &str| info["model"][field].as_str().map(str::to_owned);
        Some(Self {
            provider: text("providerID")?,
            model: text("id")?,
            variant: text("variant").unwrap_or_else(|| DEFAULT_VARIANT.into()),
        })
    }

    pub(super) fn model(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    pub(super) fn reasoning(&self) -> String {
        self.variant.clone()
    }
}

impl Session {
    pub(super) fn send_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        shared_lock(&SENDS, &(self.server.box_id.clone(), self.id.clone()))
    }

    /// Models of the session's provider only: the Box holds a key to one
    /// provider, while OpenCode's catalog adds free models of its own. A
    /// session without a model may still choose from the whole catalog.
    pub(super) async fn read_models(&self) -> BoxliteResult<Vec<AgentModel>> {
        let current = self.selection().await?;
        self.catalog(current.as_ref()).await
    }

    /// Give the session the model and effort that `options` name. The caller
    /// holds the session's send lock.
    pub(super) async fn select_model(&self, options: &AgentSendOptions) -> BoxliteResult<()> {
        if options.model.is_none() && options.reasoning.is_none() {
            return Ok(());
        }
        let current = self.selection().await?;
        let current_model = current.as_ref().map(Selection::model);
        let model = options.model.clone().or_else(|| current_model.clone());
        let model = model.ok_or_else(|| {
            BoxliteError::InvalidArgument(format!(
                "agent {} has no model yet; name one together with reasoning",
                self.id
            ))
        })?;
        let same_model = current
            .as_ref()
            .filter(|_| current_model.as_ref() == Some(&model));
        // A different model starts at its own default: its levels may differ.
        let kept = same_model.map_or(DEFAULT_VARIANT, |current| &current.variant);
        let reasoning = options.reasoning.clone().unwrap_or_else(|| kept.to_owned());
        if same_model.is_some() && reasoning == kept {
            return Ok(());
        }
        // OpenCode accepts any name here and fails the turn later.
        let offered = self.catalog(current.as_ref()).await?;
        let found = offered.iter().find(|entry| entry.id == model);
        let found = found.ok_or_else(|| {
            BoxliteError::InvalidArgument(format!("agent {} does not offer {model:?}", self.id))
        })?;
        if reasoning != DEFAULT_VARIANT && !found.reasoning_levels.contains(&reasoning) {
            return Err(BoxliteError::InvalidArgument(format!(
                "{model:?} has no reasoning level {reasoning:?}"
            )));
        }
        let (queued, busy_period) = self.queue_and_busy_period().await?;
        if !queued.is_empty() || !running_inputs(&busy_period).is_empty() {
            return Err(BoxliteError::InvalidState(format!(
                "agent {} is busy; its model and reasoning change only while it is idle",
                self.id
            )));
        }
        let mut reference = model_ref(&model)?;
        reference["variant"] = json!(reasoning);
        self.server
            .client
            .post(
                &format!("/api/session/{}/model", self.id),
                &json!({ "model": reference }),
            )
            .await
            .map(|_| ())
    }

    /// The session's model now; a handle keeps the one it was obtained with.
    async fn selection(&self) -> BoxliteResult<Option<Selection>> {
        let path = format!("/api/session/{}", self.id);
        let info = self.server.client.get(&path).await?;
        Ok(Selection::of(&info["data"]))
    }

    async fn catalog(&self, current: Option<&Selection>) -> BoxliteResult<Vec<AgentModel>> {
        let reply = self.get_located("/api/model").await?;
        let entries = reply["data"].as_array().ok_or_else(|| {
            BoxliteError::Internal("OpenCode returned a model list without data".into())
        })?;
        Ok(entries
            .iter()
            .filter(|entry| entry["enabled"] != false)
            .filter(|entry| current.is_none_or(|now| entry["providerID"] == now.provider))
            .filter_map(offered_model)
            .collect())
    }
}

fn offered_model(entry: &Value) -> Option<AgentModel> {
    let id = entry["id"].as_str()?;
    let variants = entry["variants"].as_array().into_iter().flatten();
    let mut reasoning_levels: Vec<String> = variants
        .filter_map(|variant| variant["id"].as_str())
        .map(str::to_owned)
        .collect();
    if !reasoning_levels.is_empty() {
        reasoning_levels.insert(0, DEFAULT_VARIANT.into());
    }
    Some(AgentModel {
        id: format!("{}/{id}", entry["providerID"].as_str()?),
        name: entry["name"].as_str().unwrap_or(id).to_owned(),
        reasoning_levels,
    })
}
