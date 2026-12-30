use prost::Message;

pub const EXEC_REPLY_BYTES: usize = 24 << 20;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ExecRequest {
    #[prost(string, tag = "1")]
    pub request_id: String,
    #[prost(string, tag = "2")]
    pub runner_id: String,
    #[prost(string, tag = "3")]
    pub runner_process_id: String,
    #[prost(string, tag = "4")]
    pub org_id: String,
    #[prost(string, tag = "5")]
    pub box_id: String,
    #[prost(string, tag = "6")]
    pub instance_id: String,
    #[prost(uint64, tag = "7")]
    pub owner_version: u64,
    #[prost(uint64, tag = "8")]
    pub box_op_seq: u64,
    #[prost(uint64, tag = "9")]
    pub run_epoch: u64,
    #[prost(uint64, tag = "10")]
    pub accept_until_ms: u64,
    #[prost(message, optional, tag = "11")]
    pub command: Option<Command>,
    #[prost(string, tag = "12")]
    pub traceparent: String,
    #[prost(message, optional, tag = "13")]
    pub session: Option<SessionRequest>,
}

/// An empty execution ID selects the main command for attach.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct SessionRequest {
    #[prost(string, tag = "1")]
    pub execution_id: String,
    #[prost(oneof = "SessionAction", tags = "2,3,4,5,6,7")]
    pub action: Option<SessionAction>,
}

#[derive(Clone, Copy, PartialEq, Eq, prost::Oneof)]
pub enum SessionAction {
    /// Whether this client may write stdin or send controls.
    #[prost(bool, tag = "2")]
    Attach(bool),
    #[prost(message, tag = "3")]
    List(()),
    #[prost(message, tag = "4")]
    Status(()),
    #[prost(message, tag = "5")]
    Kill(()),
    #[prost(int32, tag = "6")]
    Signal(i32),
    #[prost(message, tag = "7")]
    Resize(TerminalSize),
}

#[derive(Clone, Copy, PartialEq, Eq, Message, serde::Deserialize)]
pub struct TerminalSize {
    #[prost(uint32, tag = "1")]
    pub rows: u32,
    #[prost(uint32, tag = "2")]
    pub cols: u32,
}

#[derive(Clone, PartialEq, Eq, Message, serde::Serialize)]
pub struct SessionInfo {
    #[prost(string, tag = "1")]
    pub execution_id: String,
    #[prost(string, repeated, tag = "2")]
    pub argv: Vec<String>,
    #[prost(uint64, tag = "3")]
    pub started_at: u64,
    #[prost(bool, tag = "4")]
    pub tty: bool,
    #[prost(bool, tag = "5")]
    pub is_main_session: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct Command {
    #[prost(string, tag = "1")]
    pub program: String,
    #[prost(string, repeated, tag = "2")]
    pub args: Vec<String>,
    #[prost(btree_map = "string, string", tag = "3")]
    pub env: std::collections::BTreeMap<String, String>,
    #[prost(string, optional, tag = "4")]
    pub working_dir: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub user: Option<String>,
    #[prost(uint64, tag = "6")]
    pub timeout_us: u64,
    #[prost(uint32, tag = "7")]
    pub max_output_bytes: u32,
    #[prost(bool, tag = "8")]
    pub streaming: bool,
    #[prost(bool, tag = "9")]
    pub tty: bool,
}

impl Command {
    pub fn valid(&self) -> bool {
        !self.program.is_empty()
            && !self.program.contains('\0')
            && if self.streaming {
                self.max_output_bytes == 0
            } else {
                !self.tty
                    && (100_000..=300_000_000).contains(&self.timeout_us)
                    && (1024..=10 << 20).contains(&self.max_output_bytes)
            }
            && self.encoded_len() <= 200 * 1024
            && self
                .args
                .iter()
                .chain(&self.user)
                .chain(&self.working_dir)
                .all(|s| !s.contains('\0'))
            && self
                .env
                .iter()
                .all(|(k, v)| !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0'))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum ExecStage {
    Unknown = 0,
    Rejected = 1,
    Exited = 2,
    TimedOut = 3,
    Attached = 4,
    Started = 5,
    Session = 6,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ExecResponse {
    #[prost(string, tag = "1")]
    pub request_id: String,
    #[prost(string, tag = "2")]
    pub runner_process_id: String,
    #[prost(uint64, tag = "3")]
    pub run_epoch: u64,
    #[prost(string, tag = "4")]
    pub execution_id: String,
    #[prost(enumeration = "ExecStage", tag = "5")]
    pub stage: i32,
    #[prost(string, tag = "6")]
    pub error: String,
    #[prost(message, optional, tag = "7")]
    pub output: Option<CommandOutput>,
    #[prost(message, repeated, tag = "8")]
    pub sessions: Vec<SessionInfo>,
    #[prost(int32, optional, tag = "9")]
    pub exit_code: Option<i32>,
}

#[derive(Clone, PartialEq, Eq, Message, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandOutput {
    #[prost(int32, tag = "1")]
    pub exit_code: i32,
    #[prost(string, tag = "2")]
    pub stdout: String,
    #[prost(string, tag = "3")]
    pub stderr: String,
    #[prost(bool, tag = "4")]
    pub stdout_truncated: bool,
    #[prost(bool, tag = "5")]
    pub stderr_truncated: bool,
    #[prost(string, optional, tag = "6")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl CommandOutput {
    /// Keep the decoded result and its protobuf copy within the execution
    /// connection's reservation. A split UTF-8 character can add two bytes.
    pub fn fits(&self, limit: usize) -> bool {
        self.stdout.len() <= limit + 2
            && self.stderr.len() <= limit + 2
            && self.encoded_len() * 2 <= 6 * limit + (256 << 10)
    }
}
