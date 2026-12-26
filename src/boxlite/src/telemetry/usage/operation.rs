//! Map a single public operation to its counters and zero or more Box events.
use super::{Usage, counts, options};
use crate::{BoxID, LiteBox, runtime::CheckpointKind};

pub(crate) enum Operation<'a> {
    Create(&'a BoxID, &'a [&'a str]),
    Start(&'a BoxID),
    Stop(&'a BoxID),
    Remove {
        key: &'a str,
        force: bool,
    },
    Clone(&'a BoxID),
    CloneBatch(&'a [LiteBox]),
    Snapshot(&'a BoxID),
    Checkpoint {
        source: &'a str,
        kind: Option<CheckpointKind>,
    },
}

impl Operation<'_> {
    pub(super) fn keys(&self) -> &[&str] {
        match self {
            Self::Create(_, keys) => keys,
            Self::Start(_) => &["box.start"],
            Self::Stop(_) => &["box.stop"],
            Self::Remove { force: true, .. } => &["box.delete", "opt.delete.force"],
            Self::Remove { .. } => &["box.delete"],
            Self::Clone(_) => &["box.clone"],
            Self::CloneBatch(_) => &["box.clone_batch"],
            Self::Snapshot(_) => &["snapshot.create"],
            Self::Checkpoint { kind, .. } => options::checkpoint(*kind),
        }
    }

    pub(super) fn for_each_box(&self, mut record: impl FnMut(super::super::Kind, &BoxID)) {
        use super::super::Kind;
        match self {
            Self::Create(id, _) => record(Kind::Create, id),
            Self::Start(id) => record(Kind::Start, id),
            Self::Stop(id) => record(Kind::Stop, id),
            Self::Clone(id) => record(Kind::Clone, id),
            Self::CloneBatch(boxes) => {
                for bx in *boxes {
                    record(Kind::Clone, bx.id());
                }
            }
            Self::Snapshot(id) => record(Kind::Snapshot, id),
            Self::Remove { key, .. } => {
                if let Some(id) = BoxID::parse(key) {
                    record(Kind::Remove, &id);
                }
            }
            Self::Checkpoint { source, .. } => {
                if let Some(id) = BoxID::parse(source) {
                    record(Kind::Checkpoint, &id);
                }
            }
        }
    }
}

impl Usage {
    pub(crate) fn create_keys(
        &self,
        options: &crate::runtime::options::CreateBoxOptions,
        named: bool,
    ) -> Vec<&'static str> {
        let local = self
            .0
            .as_ref()
            .is_some_and(|p| p.context.backend == counts::Backend::Local);
        options::create(options, named, local)
    }
}
