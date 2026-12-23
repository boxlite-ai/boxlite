//! Prototype wire assignments. Keep removed numbers reserved, including RegisterReply 3.
pub use crate::types::Resources;
use prost::{Enumeration, Message};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum Method {
    Unspecified = 0,
    Submit = 1,
    Events = 2,
    GetResults = 3,
    ReportCapacity = 4,
    Control = 5,
    Exec = 6,
    Stop = 7,
    Register = 8,
    ListInventory = 9,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum CapacityKind {
    Unspecified = 0,
    Accept = 1,
    Release = 2,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct RegisterRunner {
    #[prost(bytes, tag = "1")]
    pub identity_proof: Vec<u8>,
    #[prost(string, tag = "2")]
    pub process_id: String,
    #[prost(string, tag = "3")]
    pub rpc_addr: String,
    #[prost(message, optional, tag = "4")]
    pub physical: Option<Resources>,
    #[prost(string, tag = "5")]
    pub runtime_version: String,
    #[prost(string, tag = "6")]
    pub rpc_version: String,
    #[prost(string, repeated, tag = "7")]
    pub supported_wire_formats: Vec<String>,
    #[prost(string, repeated, tag = "8")]
    pub capabilities: Vec<String>,
    #[prost(string, tag = "9")]
    pub image_digest: String,
    #[prost(uint64, tag = "10")]
    pub stream_epoch: u64,
    #[prost(uint64, tag = "11")]
    pub event_seq: u64,
    #[prost(uint64, tag = "12")]
    pub acked_seq: u64,
    #[prost(string, tag = "13")]
    pub binary_digest: String,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct RegisterReply {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(string, tag = "2")]
    pub region_id: String,
    // Tag 3 reserved.
    #[prost(uint64, tag = "4")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "5")]
    pub ledger_epoch: u64,
    #[prost(uint64, tag = "6")]
    pub control_rev: u64,
    #[prost(bool, tag = "7")]
    pub draining: bool,
    #[prost(message, optional, tag = "8")]
    pub capacity_ack: Option<CapacityAck>,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct ReservationRef {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(string, tag = "3")]
    pub box_id: String,
    #[prost(uint32, tag = "4")]
    pub attempt_no: u32,
    #[prost(string, tag = "5")]
    pub hold_id: String,
    #[prost(string, tag = "6")]
    pub region_id: String,
    #[prost(string, tag = "7")]
    pub runner_id: String,
    #[prost(uint64, tag = "8")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "9")]
    pub ledger_epoch: u64,
    #[prost(uint64, tag = "10")]
    pub policy_version: u64,
    #[prost(message, optional, tag = "11")]
    pub requested: Option<Resources>,
    #[prost(message, optional, tag = "12")]
    pub startup_estimate: Option<Resources>,
    #[prost(uint64, tag = "13")]
    pub stream_epoch: u64,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct RouteRef {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub box_id: String,
    #[prost(string, tag = "3")]
    pub runner_id: String,
    #[prost(uint64, tag = "4")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "5")]
    pub owner_version: u64,
    #[prost(uint64, tag = "6")]
    pub box_version: u64,
    #[prost(string, optional, tag = "7")]
    pub instance_id: Option<String>,
    #[prost(uint64, tag = "8")]
    pub run_epoch: u64,
    #[prost(string, optional, tag = "9")]
    pub execution_id: Option<String>,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct RunnerResult {
    #[prost(string, tag = "1")]
    pub result_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(string, tag = "4")]
    pub hold_id: String,
    #[prost(string, tag = "5")]
    pub org_id: String,
    #[prost(string, tag = "6")]
    pub box_id: String,
    #[prost(string, tag = "7")]
    pub runner_id: String,
    #[prost(uint64, tag = "8")]
    pub host_epoch: u64,
    #[prost(string, tag = "9")]
    pub kind: String,
    #[prost(string, optional, tag = "10")]
    pub instance_id: Option<String>,
    #[prost(uint64, optional, tag = "11")]
    pub run_epoch: Option<u64>,
    #[prost(string, optional, tag = "12")]
    pub error_code: Option<String>,
    #[prost(uint64, tag = "13")]
    pub occurred_at_ms: u64,
    #[prost(uint32, tag = "14")]
    pub wire_version: u32,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct CapacityEvent {
    #[prost(uint64, tag = "1")]
    pub event_seq: u64,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(string, tag = "4")]
    pub hold_id: String,
    #[prost(string, tag = "5")]
    pub box_id: String,
    #[prost(enumeration = "CapacityKind", tag = "6")]
    pub kind: i32,
    #[prost(message, optional, tag = "7")]
    pub resources: Option<Resources>,
    #[prost(string, tag = "8")]
    pub org_id: String,
    #[prost(uint64, tag = "9")]
    pub origin_host_epoch: u64,
    #[prost(uint64, tag = "10")]
    pub origin_ledger_epoch: u64,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct CapacityBatch {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(uint64, tag = "2")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "3")]
    pub ledger_epoch: u64,
    #[prost(uint64, tag = "4")]
    pub stream_epoch: u64,
    #[prost(message, repeated, tag = "5")]
    pub events: Vec<CapacityEvent>,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct CapacityAck {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(uint64, tag = "2")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "3")]
    pub ledger_epoch: u64,
    #[prost(uint64, tag = "4")]
    pub stream_epoch: u64,
    #[prost(uint64, tag = "5")]
    pub applied_through: u64,
}
#[derive(Clone, PartialEq, Eq, Message)]

pub struct Control {
    #[prost(string, tag = "1")]
    pub runner_id: String,
    #[prost(uint64, tag = "2")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "3")]
    pub control_rev: u64,
    #[prost(bool, tag = "4")]
    pub draining: bool,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct Item {
    #[prost(message, optional, tag = "1")]
    pub reservation: Option<ReservationRef>,
    #[prost(string, tag = "2")]
    pub request_hash: String,
    #[prost(uint64, tag = "3")]
    pub control_rev: u64,
    #[prost(string, repeated, tag = "4")]
    pub required_caps: Vec<String>,
    #[prost(string, tag = "5")]
    pub traceparent: String,
    #[prost(bytes, tag = "6")]
    pub payload: Vec<u8>,
    #[prost(message, optional, tag = "7")]
    pub route: Option<RouteRef>,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct Event {
    #[prost(string, tag = "1")]
    pub org_id: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(uint32, tag = "3")]
    pub attempt_no: u32,
    #[prost(string, tag = "4")]
    pub status: String,
    #[prost(bytes, tag = "5")]
    pub result_bytes: Vec<u8>,
    #[prost(uint64, tag = "6")]
    pub event_seq: u64,
    #[prost(message, optional, tag = "7")]
    pub capacity_batch: Option<CapacityBatch>,
    #[prost(bytes, tag = "8")]
    pub payload: Vec<u8>,
    #[prost(string, tag = "9")]
    pub traceparent: String,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct Call {
    #[prost(enumeration = "Method", tag = "1")]
    pub method: i32,
    #[prost(message, repeated, tag = "2")]
    pub items: Vec<Item>,
    #[prost(message, optional, tag = "3")]
    pub capacity_ack: Option<CapacityAck>,
    #[prost(message, optional, tag = "4")]
    pub capacity_batch: Option<CapacityBatch>,
    #[prost(message, optional, tag = "5")]
    pub control: Option<Control>,
    #[prost(message, optional, tag = "6")]
    pub register: Option<RegisterRunner>,
    #[prost(uint64, tag = "7")]
    pub request_id: u64,
    #[prost(uint64, tag = "8")]
    pub timeout_ms: u64,
    #[prost(message, optional, tag = "9")]
    pub trace: Option<Trace>,
    #[prost(bool, tag = "10")]
    pub cancel: bool,
    #[prost(message, optional, tag = "11")]
    pub inventory: Option<InventoryRequest>,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct Reply {
    #[prost(message, repeated, tag = "1")]
    pub events: Vec<Event>,
    #[prost(message, optional, tag = "2")]
    pub capacity_ack: Option<CapacityAck>,
    #[prost(string, tag = "3")]
    pub error: String,
    #[prost(message, optional, tag = "4")]
    pub register: Option<RegisterReply>,
    #[prost(uint64, tag = "5")]
    pub request_id: u64,
    #[prost(uint32, tag = "6")]
    pub server_error: u32,
    #[prost(message, optional, tag = "7")]
    pub inventory: Option<InventoryPage>,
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
macro_rules! opaque_debug {
 ($($t:ty),*) => {$(
 impl std::fmt::Debug for $t {
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{ f.debug_struct(stringify!($t)).finish_non_exhaustive() }
 }
 )*};
}
opaque_debug!(Call, Item, Event, RegisterRunner, Reply);

/// Prototype inventory extension. A cursor is scoped to one Runner scan.
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct InventoryRequest {
    #[prost(string, optional, tag = "1")]
    pub cursor: Option<String>,
    #[prost(uint32, tag = "2")]
    pub limit: u32,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct InventoryPage {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<InventoryEntry>,
    #[prost(string, optional, tag = "2")]
    pub next_cursor: Option<String>,
    #[prost(string, tag = "3")]
    pub runner_id: String,
    #[prost(uint64, tag = "4")]
    pub host_epoch: u64,
    #[prost(uint64, tag = "5")]
    pub stream_epoch: u64,
}
#[derive(Clone, PartialEq, Eq, Message)]
#[prost(skip_debug)]
pub struct InventoryEntry {
    #[prost(message, optional, tag = "1")]
    pub reservation: Option<ReservationRef>,
    #[prost(uint64, tag = "2")]
    pub accepted_seq: u64,
    #[prost(string, tag = "3")]
    pub state: String,
    #[prost(string, optional, tag = "4")]
    pub instance_id: Option<String>,
    #[prost(uint64, optional, tag = "5")]
    pub run_epoch: Option<u64>,
}
opaque_debug!(InventoryRequest, InventoryPage, InventoryEntry);
