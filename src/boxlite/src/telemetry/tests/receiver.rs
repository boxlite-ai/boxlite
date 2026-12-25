//! Read the actual journal written by test runtimes without sending HTTP.
use super::{Sdk, usage::Usage};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Default)]
pub(crate) struct Receiver {
    home: Mutex<PathBuf>,
    offset: Mutex<usize>,
}

pub(crate) struct Request {
    pub body: serde_json::Value,
}

impl Receiver {
    pub async fn bind() -> Self {
        Self::default()
    }
    pub fn start(&self, home: &Path, sdk: Sdk) -> Usage {
        *self.home.lock().unwrap() = home.into();
        Usage::test(home, sdk)
    }

    fn records(&self) -> Vec<serde_json::Value> {
        let root = self.home.lock().unwrap().join("test-state/pending");
        let mut records = Vec::new();
        if !root.exists() {
            return records;
        }
        for dest in std::fs::read_dir(root).unwrap() {
            for day in std::fs::read_dir(dest.unwrap().path()).unwrap() {
                let path = day.unwrap().path().join("active.jsonl");
                if path.exists() {
                    let data = std::fs::read_to_string(path).unwrap();
                    records.extend(
                        data.lines()
                            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap()),
                    );
                }
            }
        }
        records
    }

    pub async fn next(&self) -> Request {
        let mut offset = self.offset.lock().unwrap();
        let records = self.records();
        let new = &records[*offset..];
        assert!(!new.is_empty());
        *offset = records.len();
        Request {
            body: serde_json::json!({"events":new}),
        }
    }

    pub async fn idle(&self) {
        assert_eq!(self.records().len(), *self.offset.lock().unwrap());
    }
}
