#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoxLifecycle {
    pub box_id: String,
    pub org_id: String,
    pub operation_id: String,
    pub request_hash: String,
    pub attempt_no: u32,
    pub creation_result_id: String,
    pub creation_result_hash: String,
    pub region_id: String,
    pub runner_id: String,
    pub owner_version: u64,
    pub box_version: u64,
    pub run_epoch: u64,
    pub instance_id: Option<String>,
    pub state: String,
    pub delete_requested: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoxRoute {
    pub org_id: String,
    pub box_id: String,
    pub region_id: String,
    pub runner_id: String,
    pub owner_version: u64,
    pub box_version: u64,
    pub instance_id: Option<String>,
    pub run_epoch: u64,
    pub state: String,
    /// Present only for a committed allocation with a non-null start time.
    pub usage_epoch: u64,
    pub expires_ms: u64,
    pub generation: String,
}
pub use crate::rpc::RunnerResult;
