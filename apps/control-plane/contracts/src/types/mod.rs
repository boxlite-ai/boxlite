#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, prost::Message)]
pub struct Resources {
    #[prost(uint64, tag = "1")]
    pub cpu_milli: u64,
    #[prost(uint64, tag = "2")]
    pub memory_mib: u64,
    #[prost(uint64, tag = "3")]
    pub disk_bytes: u64,
}
pub const MAX_LUA: u64 = (1 << 53) - 1;
impl Resources {
    pub fn checked_add(self, b: Self) -> Option<Self> {
        Some(Self {
            cpu_milli: self.cpu_milli.checked_add(b.cpu_milli)?,
            memory_mib: self.memory_mib.checked_add(b.memory_mib)?,
            disk_bytes: self.disk_bytes.checked_add(b.disk_bytes)?,
        })
    }
    pub fn checked_sub(self, b: Self) -> Option<Self> {
        Some(Self {
            cpu_milli: self.cpu_milli.checked_sub(b.cpu_milli)?,
            memory_mib: self.memory_mib.checked_sub(b.memory_mib)?,
            disk_bytes: self.disk_bytes.checked_sub(b.disk_bytes)?,
        })
    }
    pub fn pg_columns(self) -> Option<[i64; 3]> {
        Some([
            self.cpu_milli.try_into().ok()?,
            self.memory_mib.try_into().ok()?,
            self.disk_bytes.try_into().ok()?,
        ])
    }
}
