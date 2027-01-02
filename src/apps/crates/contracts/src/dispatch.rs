//! Typed Runner dispatch and reporting protocol. Separate from the prototype wire format.
use prost::Message;
mod exec;
mod frame;
pub use exec::*;
pub use frame::Dispatch;

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Resources {
    #[prost(uint64, tag = "1")]
    pub cpu_milli: u64,
    #[prost(uint64, tag = "2")]
    pub mem_mib: u64,
    #[prost(uint64, tag = "3")]
    pub disk_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum OperationKind {
    Unspecified = 0,
    Create = 1,
    Start = 2,
    Stop = 3,
    Destroy = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum CapacityEventKind {
    Unspecified = 0,
    Occupy = 1,
    Release = 2,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct CapacityEvent {
    #[prost(uint64, tag = "1")]
    pub event_seq: u64,
    #[prost(string, tag = "2")]
    pub runner_id: String,
    #[prost(uint64, tag = "3")]
    pub stream_epoch: u64,
    #[prost(string, tag = "4")]
    pub runner_process_id: String,
    #[prost(string, tag = "5")]
    pub org_id: String,
    #[prost(string, tag = "6")]
    pub operation_id: String,
    #[prost(uint32, tag = "7")]
    pub attempt_no: u32,
    #[prost(string, tag = "8")]
    pub hold_id: String,
    #[prost(string, tag = "9")]
    pub box_id: String,
    #[prost(enumeration = "CapacityEventKind", tag = "10")]
    pub kind: i32,
    #[prost(message, optional, tag = "11")]
    pub resources: Option<Resources>,
    #[prost(uint64, tag = "12")]
    pub ledger_epoch: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct CreateInput {
    #[prost(bytes, tag = "1")]
    pub runtime_spec: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct InstanceTarget {
    #[prost(string, tag = "1")]
    pub instance_id: String,
    #[prost(uint64, tag = "2")]
    pub run_epoch: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct Residual {
    #[prost(bool, tag = "1")]
    pub instance_retained: bool,
    #[prost(uint64, tag = "3")]
    pub retained_disk_bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ControlState {
    #[prost(uint64, tag = "1")]
    pub control_version: u64,
    #[prost(bool, tag = "2")]
    pub draining: bool,
    #[prost(bool, tag = "3")]
    pub retiring: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct CapacityPosition {
    #[prost(uint64, tag = "1")]
    pub stream_epoch: u64,
    #[prost(uint64, tag = "2")]
    pub acked_seq: u64,
    #[prost(uint64, tag = "3")]
    pub ledger_epoch: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct OperationSubmission {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(enumeration = "OperationKind", tag = "4")]
    pub kind: i32,
    #[prost(string, tag = "5")]
    pub box_id: String,
    #[prost(uint64, tag = "6")]
    pub box_op_seq: u64,
    #[prost(uint64, tag = "7")]
    pub owner_version: u64,
    #[prost(string, tag = "8")]
    pub dispatch_token: String,
    #[prost(string, tag = "9")]
    pub hold_id: String,
    #[prost(message, optional, tag = "10")]
    pub reserved: Option<Resources>,
    #[prost(string, tag = "11")]
    pub input_fingerprint: String,
    #[prost(string, repeated, tag = "12")]
    pub required_caps: Vec<String>,
    #[prost(string, tag = "13")]
    pub traceparent: String,
    #[prost(uint64, tag = "16")]
    pub deadline_ms: u64,
    #[prost(bool, tag = "17")]
    pub auto_stop: bool,
    #[prost(oneof = "operation_submission::Payload", tags = "14, 15")]
    pub payload: Option<operation_submission::Payload>,
}

pub mod operation_submission {
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Payload {
        #[prost(message, tag = "14")]
        Create(super::CreateInput),
        #[prost(message, tag = "15")]
        Target(super::InstanceTarget),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum SubmitOutcome {
    Unspecified = 0,
    Queued = 1,
    WrongProcess = 2,
    Malformed = 3,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AdmissionReceipt {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(enumeration = "AdmissionOutcome", tag = "4")]
    pub outcome: i32,
    #[prost(enumeration = "AdmissionRejectReason", tag = "5")]
    pub reason: i32,
    #[prost(uint64, tag = "6")]
    pub event_seq: u64,
    #[prost(message, optional, boxed, tag = "7")]
    pub original: Option<Box<OperationProgress>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum AdmissionOutcome {
    Unspecified = 0,
    Accepted = 1,
    Rejected = 2,
    Duplicate = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum AdmissionRejectReason {
    Unspecified = 0,
    AdmissionFull = 1,
    NotAdmitting = 2,
    VersionMismatch = 3,
    InputConflict = 4,
    Closed = 5,
    TokenInvalid = 6,
    PhysicalExceeded = 7,
    CapabilityMissing = 8,
    Expired = 10,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct OperationProgress {
    #[prost(message, optional, tag = "1")]
    pub receipt: Option<AdmissionReceipt>,
    /// The nested ExecutionResult at tag 2 is length-delimited. Keep its
    /// journal encoding through both query and Duplicate responses.
    #[prost(bytes, optional, tag = "2")]
    pub result: Option<Vec<u8>>,
}

impl OperationProgress {
    pub fn decode_result(&self) -> Result<Option<ExecutionResult>, prost::DecodeError> {
        self.result
            .as_deref()
            .map(ExecutionResult::decode)
            .transpose()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum ExecutionOutcome {
    Unspecified = 0,
    Succeeded = 1,
    Failed = 2,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ExecutionResult {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(string, tag = "4")]
    pub box_id: String,
    #[prost(uint64, tag = "5")]
    pub box_op_seq: u64,
    #[prost(string, tag = "6")]
    pub result_id: String,
    #[prost(uint64, tag = "7")]
    pub result_version: u64,
    #[prost(enumeration = "ExecutionOutcome", tag = "8")]
    pub outcome: i32,
    #[prost(string, tag = "9")]
    pub error_code: String,
    #[prost(uint64, tag = "10")]
    pub occurred_at_ms: u64,
    #[prost(string, tag = "11")]
    pub instance_id: String,
    #[prost(uint64, tag = "12")]
    pub run_epoch: u64,
    #[prost(message, optional, tag = "13")]
    pub released: Option<Resources>,
    #[prost(message, optional, tag = "14")]
    pub residual: Option<Residual>,
    #[prost(string, tag = "15")]
    pub runner_id: String,
    #[prost(string, tag = "16")]
    pub runner_process_id: String,
    #[prost(uint32, tag = "17")]
    pub wire_version: u32,
    #[prost(string, tag = "18")]
    pub image_digest: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ConfirmResultRequest {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(uint64, tag = "4")]
    pub result_version: u64,
    #[prost(string, tag = "5")]
    pub runner_process_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum ConfirmOutcome {
    Unspecified = 0,
    Confirmed = 1,
    NotFound = 2,
    VersionMismatch = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ConfirmResultResponse {
    #[prost(enumeration = "ConfirmOutcome", tag = "1")]
    pub outcome: i32,
}

pub const MAX_CONFIRM_ITEMS: usize = 128;
pub const MAX_CONFIRM_BYTES: usize = 32 * 1024;

/// Every item must target the same live Runner process. These receipts
/// authorize result cleanup only, never advancement of the capacity ledger.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct ConfirmResultsRequest {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<ConfirmResultRequest>,
}

/// Exactly one outcome per input, in request order, including duplicates.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct ConfirmResultsResponse {
    #[prost(string, tag = "1")]
    pub runner_process_id: String,
    #[prost(enumeration = "ConfirmOutcome", repeated, tag = "2")]
    pub outcomes: Vec<i32>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct QueryOperationProgressRequest {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(string, tag = "4")]
    pub runner_process_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum OperationProgressState {
    Unspecified = 0,
    NotFound = 1,
    Accepted = 2,
    Closed = 3,
    Finished = 4,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct QueryOperationProgressResponse {
    #[prost(enumeration = "OperationProgressState", tag = "1")]
    pub state: i32,
    #[prost(message, optional, tag = "2")]
    pub progress: Option<OperationProgress>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct CloseAttemptRequest {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(uint64, tag = "4")]
    pub box_op_seq: u64,
    #[prost(string, tag = "5")]
    pub runner_process_id: String,
    #[prost(message, optional, tag = "6")]
    pub control: Option<ControlState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum CloseOutcome {
    Unspecified = 0,
    Closed = 1,
    AlreadyClosed = 2,
    Accepted = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct CloseAttemptResponse {
    #[prost(enumeration = "CloseOutcome", tag = "1")]
    pub outcome: i32,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ListInstancesRequest {
    #[prost(string, tag = "1")]
    pub cursor: String,
    #[prost(uint32, tag = "2")]
    pub limit: u32,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum InstanceState {
    Unspecified = 0,
    PendingVerify = 1,
    Starting = 2,
    Started = 3,
    Stopping = 4,
    Stopped = 5,
    Cleaning = 6,
    Exited = 7,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct InstanceEntry {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub box_id: String,
    #[prost(string, tag = "3")]
    pub instance_id: String,
    #[prost(uint64, tag = "4")]
    pub run_epoch: u64,
    #[prost(enumeration = "InstanceState", tag = "5")]
    pub state: i32,
    #[prost(message, optional, tag = "6")]
    pub allocated: Option<Resources>,
    #[prost(string, tag = "7")]
    pub last_operation_id: String,
    #[prost(uint32, tag = "8")]
    pub last_attempt_no: u32,
    #[prost(uint64, tag = "9")]
    pub accepted_seq: u64,
    #[prost(bool, tag = "10")]
    pub cleanup_pending: bool,
    #[prost(uint64, optional, tag = "11")]
    pub spec_cpu_milli: Option<u64>,
    #[prost(uint64, optional, tag = "12")]
    pub spec_mem_mib: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ListInstancesResponse {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<InstanceEntry>,
    #[prost(string, tag = "2")]
    pub next_cursor: String,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
    #[prost(uint64, tag = "4")]
    pub stream_epoch: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ListUnconfirmedResultsRequest {
    #[prost(string, tag = "1")]
    pub cursor: String,
    #[prost(uint32, tag = "2")]
    pub limit: u32,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ListUnconfirmedResultsResponse {
    #[prost(message, repeated, tag = "1")]
    pub results: Vec<ExecutionResult>,
    #[prost(string, tag = "2")]
    pub next_cursor: String,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
}

/// Field 1 uses the same length-delimited encoding as repeated ExecutionResult.
/// Pass journal bytes through unchanged even if the current reader doesn't
/// recognize every field written by the previous process.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct EncodedResultPage {
    #[prost(bytes, repeated, tag = "1")]
    pub results: Vec<Vec<u8>>,
    #[prost(string, tag = "2")]
    pub next_cursor: String,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
}

impl EncodedResultPage {
    pub fn into_typed(self) -> Result<ListUnconfirmedResultsResponse, prost::DecodeError> {
        Ok(ListUnconfirmedResultsResponse {
            results: self
                .results
                .into_iter()
                .map(|bytes| ExecutionResult::decode(bytes.as_slice()))
                .collect::<Result<_, _>>()?,
            next_cursor: self.next_cursor,
            runner_process_id: self.runner_process_id,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RegisterRunnerRequest {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(string, tag = "2")]
    pub runner_process_id: String,
    #[prost(bytes, tag = "3")]
    pub identity_proof: Vec<u8>,
    #[prost(string, tag = "4")]
    pub disk_identity: String,
    #[prost(string, tag = "5")]
    pub rpc_addr: String,
    #[prost(string, repeated, tag = "6")]
    pub capabilities: Vec<String>,
    #[prost(string, tag = "7")]
    pub runtime_version: String,
    #[prost(string, tag = "8")]
    pub protocol_version: String,
    #[prost(message, optional, tag = "9")]
    pub physical: Option<Resources>,
    #[prost(uint64, tag = "10")]
    pub stream_epoch: u64,
    #[prost(uint64, tag = "11")]
    pub event_seq: u64,
    #[prost(uint64, tag = "12")]
    pub acked_seq: u64,
    #[prost(bool, tag = "13")]
    pub recovered: bool,
    #[prost(string, tag = "14")]
    pub image_digest: String,
    #[prost(string, tag = "15")]
    pub binary_digest: String,
    #[prost(uint64, tag = "16")]
    pub boot_seq: u64,
    #[prost(string, repeated, tag = "17")]
    pub supported_wire_formats: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RegisterRunnerResponse {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(string, tag = "2")]
    pub region_id: String,
    #[prost(uint64, tag = "4")]
    pub ledger_epoch: u64,
    #[prost(message, optional, tag = "5")]
    pub control: Option<ControlState>,
    #[prost(message, optional, tag = "7")]
    pub position: Option<CapacityPosition>,
    #[prost(string, tag = "8")]
    pub runner_process_id: String,
    /// Public OCI references for one best-effort startup pass. Empty skips prewarming.
    #[prost(string, repeated, tag = "9")]
    pub curated_image_refs: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ReportCapacityEventsRequest {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(string, tag = "2")]
    pub runner_process_id: String,
    #[prost(uint64, tag = "3")]
    pub stream_epoch: u64,
    #[prost(uint64, tag = "4")]
    pub from_seq: u64,
    #[prost(message, repeated, tag = "5")]
    pub events: Vec<CapacityEvent>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ReportCapacityEventsResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
    #[prost(string, tag = "3")]
    pub runner_id: String,
    #[prost(string, tag = "4")]
    pub runner_process_id: String,
    #[prost(uint64, tag = "5")]
    pub ledger_epoch: u64,
    #[prost(message, optional, tag = "6")]
    pub position: Option<CapacityPosition>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ReportImageDigestRequest {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(string, tag = "2")]
    pub runner_process_id: String,
    #[prost(string, tag = "3")]
    pub org_id: String,
    #[prost(string, tag = "4")]
    pub operation_id: String,
    #[prost(uint32, tag = "5")]
    pub attempt_no: u32,
    #[prost(string, tag = "6")]
    pub instance_id: String,
    #[prost(uint64, tag = "7")]
    pub run_epoch: u64,
    #[prost(string, tag = "8")]
    pub image_digest: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ReportImageDigestResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
    #[prost(string, tag = "3")]
    pub runner_id: String,
    #[prost(string, tag = "4")]
    pub runner_process_id: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct SubmitRequest {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<OperationSubmission>,
    #[prost(string, tag = "2")]
    pub target_runner_process_id: String,
    #[prost(message, optional, tag = "3")]
    pub position: Option<CapacityPosition>,
    #[prost(message, optional, tag = "4")]
    pub control: Option<ControlState>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct SubmitResponse {
    #[prost(enumeration = "SubmitOutcome", repeated, tag = "1")]
    pub outcomes: Vec<i32>,
    #[prost(string, tag = "2")]
    pub runner_process_id: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PollRunnerRequest {
    #[prost(string, tag = "1")]
    pub runner_process_id: String,
    #[prost(uint32, tag = "2")]
    pub wait_ms: u32,
    #[prost(message, optional, tag = "3")]
    pub position: Option<CapacityPosition>,
    #[prost(uint64, tag = "4")]
    pub ledger_epoch: u64,
    #[prost(message, optional, tag = "5")]
    pub control: Option<ControlState>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PollRunnerResponse {
    #[prost(message, repeated, tag = "1")]
    pub receipts: Vec<AdmissionReceipt>,
    #[prost(message, repeated, tag = "2")]
    pub results: Vec<ExecutionResult>,
    #[prost(message, repeated, tag = "3")]
    pub capacity_events: Vec<CapacityEvent>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RunnerRequest {
    #[prost(oneof = "runner_request::Msg", tags = "1, 2, 3, 4, 5, 6, 7, 8, 9")]
    pub msg: Option<runner_request::Msg>,
}

pub mod runner_request {
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Msg {
        #[prost(message, tag = "1")]
        Submit(super::SubmitRequest),
        #[prost(message, tag = "2")]
        PollRunner(super::PollRunnerRequest),
        #[prost(message, tag = "3")]
        ConfirmResult(super::ConfirmResultRequest),
        #[prost(message, tag = "4")]
        QueryOperationProgress(super::QueryOperationProgressRequest),
        #[prost(message, tag = "5")]
        CloseAttempt(super::CloseAttemptRequest),
        #[prost(message, tag = "6")]
        ListInstances(super::ListInstancesRequest),
        #[prost(message, tag = "7")]
        ListUnconfirmedResults(super::ListUnconfirmedResultsRequest),
        #[prost(message, tag = "8")]
        Exec(Box<super::ExecRequest>),
        #[prost(message, tag = "9")]
        ConfirmResults(super::ConfirmResultsRequest),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RunnerResponse {
    #[prost(oneof = "runner_response::Msg", tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 15")]
    pub msg: Option<runner_response::Msg>,
}

pub mod runner_response {
    // Keep the progress response inline to avoid a per-query allocation.
    #[allow(clippy::large_enum_variant)]
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Msg {
        #[prost(message, tag = "1")]
        Submit(super::SubmitResponse),
        #[prost(message, tag = "2")]
        PollRunner(super::PollRunnerResponse),
        #[prost(message, tag = "3")]
        ConfirmResult(super::ConfirmResultResponse),
        #[prost(message, tag = "4")]
        QueryOperationProgress(super::QueryOperationProgressResponse),
        #[prost(message, tag = "5")]
        CloseAttempt(super::CloseAttemptResponse),
        #[prost(message, tag = "6")]
        ListInstances(super::ListInstancesResponse),
        #[prost(message, tag = "7")]
        ListUnconfirmedResults(super::EncodedResultPage),
        #[prost(message, tag = "8")]
        Exec(Box<super::ExecResponse>),
        #[prost(message, tag = "9")]
        ConfirmResults(super::ConfirmResultsResponse),
        #[prost(string, tag = "15")]
        Error(String),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ControlPlaneRequest {
    #[prost(oneof = "control_plane_request::Msg", tags = "1, 2, 3")]
    pub msg: Option<control_plane_request::Msg>,
}

pub mod control_plane_request {
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Msg {
        #[prost(message, tag = "1")]
        RegisterRunner(super::RegisterRunnerRequest),
        #[prost(message, tag = "2")]
        ReportCapacityEvents(super::ReportCapacityEventsRequest),
        #[prost(message, tag = "3")]
        ReportImageDigest(super::ReportImageDigestRequest),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ControlPlaneResponse {
    #[prost(oneof = "control_plane_response::Msg", tags = "1, 2, 3, 15")]
    pub msg: Option<control_plane_response::Msg>,
}

pub mod control_plane_response {
    #[derive(Clone, PartialEq, Eq, prost::Oneof)]
    pub enum Msg {
        #[prost(message, tag = "1")]
        RegisterRunner(super::RegisterRunnerResponse),
        #[prost(message, tag = "2")]
        ReportCapacityEvents(super::ReportCapacityEventsResponse),
        #[prost(message, tag = "3")]
        ReportImageDigest(super::ReportImageDigestResponse),
        #[prost(string, tag = "15")]
        Error(String),
    }
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct Trace {
    #[prost(bytes, tag = "1")]
    pub trace_id: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub span_id: u64,
    #[prost(bool, tag = "3")]
    pub sampled: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct WireRequest {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(uint64, tag = "2")]
    pub timeout_ms: u64,
    #[prost(message, optional, tag = "3")]
    pub trace: Option<Trace>,
    #[prost(bool, tag = "4")]
    pub cancel: bool,
    #[prost(message, optional, tag = "5")]
    pub runner: Option<RunnerRequest>,
    #[prost(message, optional, tag = "6")]
    pub control_plane: Option<ControlPlaneRequest>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct WireResponse {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(uint32, tag = "2")]
    pub server_error: u32,
    #[prost(string, tag = "3")]
    pub error: String,
    #[prost(message, optional, tag = "4")]
    pub runner: Option<RunnerResponse>,
    #[prost(message, optional, tag = "5")]
    pub control_plane: Option<ControlPlaneResponse>,
}
