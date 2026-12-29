//! Check the single-L1-cluster layout produced by the BoxLite COW writer.

use super::unverified;
use crate::disk::constants::qcow2;
use boxlite_shared::errors::BoxliteResult;
use std::fs::File;
use std::os::unix::fs::FileExt;

const CLUSTER: u64 = 1 << qcow2::CLUSTER_BITS;
const COPIED: u64 = 1 << 63;
const METADATA: u64 = 4 * CLUSTER;

fn cluster(file: &File, offset: u64) -> BoxliteResult<Vec<u8>> {
    let mut bytes = vec![0; CLUSTER as usize];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn entries(table: &[u8]) -> impl Iterator<Item = u64> + '_ {
    table
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| u64::from_be_bytes(*word))
}

// Derive reference counts independently. The fixed metadata already owns
// four clusters. Every other allocation must be aligned and exclusively owned.
struct Allocations {
    end: u64,
    counts: Vec<u8>,
}

impl Allocations {
    fn claim(&mut self, entry: u64) -> BoxliteResult<u64> {
        // Clearing only COPIED leaves compression and reserved bits out of
        // range or unaligned. A missing COPIED bit also fails the range check.
        let offset = entry ^ COPIED;
        if !(METADATA..self.end).contains(&offset) || !offset.is_multiple_of(CLUSTER) {
            return Err(unverified());
        }
        let low = (offset / CLUSTER) as usize * 2 + 1;
        if self.counts[low] != 0 {
            return Err(unverified());
        }
        self.counts[low] = 1;
        Ok(offset)
    }
}

/// Return the physical offset of guest cluster zero only after checking
/// the entire allocation graph, including table padding and free space.
pub(super) fn verify_mapping(file: &File, template: &File, capacity: u64) -> BoxliteResult<u64> {
    let end = file.metadata()?.len();
    let clusters = end / CLUSTER;
    if template.metadata()?.len() != METADATA
        || end <= METADATA
        || !end.is_multiple_of(CLUSTER)
        || clusters > CLUSTER / 2
        || cluster(file, 0)? != cluster(template, 0)?
        || cluster(file, 2 * CLUSTER)? != cluster(template, 2 * CLUSTER)?
    {
        return Err(unverified());
    }

    let mut used = Allocations {
        end,
        counts: cluster(template, 3 * CLUSTER)?,
    };
    let mut first = None;
    let l1 = cluster(file, CLUSTER)?;
    for (i, pointer) in entries(&l1).enumerate() {
        if pointer == 0 {
            continue;
        }
        let start = i as u64 * (CLUSTER / 8) * CLUSTER;
        if start >= capacity {
            return Err(unverified());
        }
        let l2 = cluster(file, used.claim(pointer)?)?;
        for (j, entry) in entries(&l2).enumerate() {
            if entry == 0 {
                continue; // Inherit from the backing file.
            }
            let guest = start + j as u64 * CLUSTER;
            if guest >= capacity {
                return Err(unverified());
            }
            if entry == 1 {
                continue; // Explicit zero, no host allocation.
            }
            let data = used.claim(entry)?;
            if guest == 0 {
                first = Some(data);
            }
        }
    }
    // Discard can free internal clusters. An unused tail is unexplained.
    if used.counts[clusters as usize * 2 - 1] == 0 || used.counts != cluster(file, 3 * CLUSTER)? {
        return Err(unverified());
    }
    first.ok_or_else(unverified)
}
