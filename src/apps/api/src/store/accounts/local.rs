use super::{Identity, Principal};
use std::collections::{BTreeSet, HashMap};

const CAPACITY: usize = 16_384;

/// One cache per API replica. Evict the earliest deadline first; hits never
/// extend a credential's lifetime. Only key digests enter the indexes.
#[derive(Default)]
pub(crate) struct LocalCredentials {
    entries: HashMap<String, (u64, Identity)>,
    deadlines: BTreeSet<(u64, String)>,
    generation: u64,
}

impl LocalCredentials {
    pub(super) fn lookup(&self, digest: &str, now: u64) -> Result<Identity, u64> {
        match self.entries.get(digest) {
            Some((end, who)) if now < *end => Ok(who.clone()),
            _ => Err(self.generation),
        }
    }

    pub(super) fn remember(&mut self, digest: String, generation: u64, p: &Principal) {
        // Invalidation may have raced the Valkey read or a shared primary
        // query. An unrelated revocation costs at most a missed insertion.
        if generation != self.generation || !p.cacheable() {
            return;
        }
        if let Some((previous, _)) = self.entries.get(&digest) {
            if *previous >= p.expires {
                return;
            }
            self.deadlines.remove(&(*previous, digest.clone()));
        } else if self.entries.len() == CAPACITY {
            let (_, oldest) = self.deadlines.pop_first().unwrap();
            self.entries.remove(&oldest);
        }
        self.deadlines.insert((p.expires, digest.clone()));
        self.entries.insert(digest, (p.expires, p.who.clone()));
    }

    pub(super) fn invalidate(&mut self, digest: &str) {
        self.generation += 1;
        if let Some((end, _)) = self.entries.remove(digest) {
            self.deadlines.remove(&(end, digest.to_owned()));
        }
    }
}
