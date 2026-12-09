//! Page options and records shared by local and hosted Agent discovery.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::AgentTurnStatus;
use crate::{BoxliteError, BoxliteResult};

#[derive(Debug, Clone, Default)]
pub struct AgentListOptions {
    pub page_size: Option<u32>,
    pub page_token: Option<String>,
}

impl AgentListOptions {
    pub(crate) fn limit(&self) -> BoxliteResult<usize> {
        let size = self.page_size.unwrap_or(100);
        if !(1..=1000).contains(&size) {
            return Err(BoxliteError::InvalidArgument(
                "pageSize must be between 1 and 1000".into(),
            ));
        }
        if self.page_token.as_deref() == Some("") {
            return Err(BoxliteError::InvalidArgument(
                "pageToken must not be empty".into(),
            ));
        }
        Ok(size as usize)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentSummary {
    pub id: String,
    pub title: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AgentListPage {
    pub agents: Vec<AgentSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
}

#[cfg_attr(feature = "rest", derive(Deserialize))]
#[derive(Debug, Serialize)]
pub struct AgentTurnSummary {
    pub id: String,
    pub input_preview: String,
    pub created_at: DateTime<Utc>,
    pub status: AgentTurnStatus,
}

#[cfg_attr(feature = "rest", derive(Deserialize))]
#[derive(Debug, Serialize)]
pub struct AgentTurnListPage {
    pub turns: Vec<AgentTurnSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
}
