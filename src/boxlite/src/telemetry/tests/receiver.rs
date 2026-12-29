//! Read the events test runtimes flushed to the spool, without sending HTTP.
use super::{Sdk, usage::Usage};
use std::{path::Path, sync::Mutex};

#[derive(Default)]
pub(crate) struct Receiver {
    usage: Mutex<Usage>,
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
        let usage = Usage::test(home, sdk);
        *self.usage.lock().unwrap() = usage.clone();
        usage
    }

    fn records(&self) -> Vec<serde_json::Value> {
        self.usage.lock().unwrap().flushed_events()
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
