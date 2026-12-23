//! Migration v11 → v12: add the `disk_backing` table and backfill it.
//!
//! `base_disk_ref` only captures *explicitly registered* dependencies (clone
//! bases). A relation that exists only in a qcow2 header — a box restored from
//! a snapshot, or a disk whose header was pointed at another box's snapshot —
//! is invisible to the database, so deletion could break a live backing chain.
//!
//! `disk_backing` records the raw header relation: for each COW child, its
//! owner (`box`/`snapshot`/`base` + id), its own disk path, and the canonical
//! backing path it points at. Deletion/gc queries by `backing_path` to find
//! dependents without scanning headers.
//!
//! This migration creates the table and backfills it from the on-disk qcow2
//! headers that already exist, using the same directory layout the runtime
//! writes: `boxes/{box_id}/disks/{disk,qcow2|guest-rootfs.qcow2}`,
//! `boxes/{box_id}/snapshots/{name}/disk.qcow2`, and `bases/{base_id}.qcow2`.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{Migration, db_err};
use crate::db::schema;

pub(crate) struct AddDiskBackingTable;

impl Migration for AddDiskBackingTable {
    fn source_version(&self) -> i32 {
        11
    }

    fn target_version(&self) -> i32 {
        12
    }

    fn description(&self) -> &str {
        "Add disk_backing table (raw qcow2 header dependency index)"
    }

    fn run(&self, conn: &Connection, home_dir: Option<&Path>) -> BoxliteResult<()> {
        db_err!(conn.execute_batch(schema::DISK_BACKING_TABLE))?;

        if let Some(home) = home_dir {
            let boxes = home.join("boxes");
            if boxes.try_exists().map_err(|error| {
                boxlite_shared::errors::BoxliteError::Storage(format!(
                    "Cannot inspect boxes directory {}: {error}",
                    boxes.display()
                ))
            })? {
                backfill_box_and_snapshot_backings(conn, &boxes)?;
            }
            let bases = home.join("bases");
            if bases.try_exists().map_err(|error| {
                boxlite_shared::errors::BoxliteError::Storage(format!(
                    "Cannot inspect bases directory {}: {error}",
                    bases.display()
                ))
            })? {
                backfill_base_backings(conn, &bases)?;
            }
        }
        Ok(())
    }
}

/// Insert one backing row, hardening against a path that no longer exists.
fn record(
    conn: &Connection,
    backing_path: &Path,
    owner_kind: &str,
    owner_id: &str,
    owner_disk_path: &Path,
) -> BoxliteResult<()> {
    let backing = super::super::canonical_path_string(backing_path);
    let owner_disk = super::super::canonical_path_string(owner_disk_path);
    db_err!(conn.execute(
        "INSERT OR IGNORE INTO disk_backing (backing_path, owner_kind, owner_id, owner_disk_path) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![backing, owner_kind, owner_id, owner_disk],
    ))?;
    Ok(())
}

enum BackingInspection {
    None,
    Backing(PathBuf),
    Unreadable,
}

/// Inspect the direct backing path of `disk`. Header read errors persist an
/// uncertainty marker instead of completing a verified-as-absent index.
fn direct_backing(disk: &Path) -> BoxliteResult<BackingInspection> {
    match crate::disk::read_backing_file_path(disk) {
        Ok(Some(backing)) => Ok(BackingInspection::Backing(PathBuf::from(backing))),
        Ok(None) => Ok(BackingInspection::None),
        Err(error) => {
            tracing::warn!(
                path = %disk.display(),
                %error,
                "Migration could not inspect disk header; keeping pending uncertainty"
            );
            Ok(BackingInspection::Unreadable)
        }
    }
}

fn record_uncertainty(
    conn: &Connection,
    owner_kind: &str,
    owner_id: &str,
    owner_disk_path: &Path,
) -> BoxliteResult<()> {
    let owner_disk = super::super::canonical_path_string(owner_disk_path);
    db_err!(conn.execute(
        "INSERT OR IGNORE INTO disk_backing \
         (backing_path, owner_kind, owner_id, owner_disk_path, state, op_id) \
         VALUES (?1, ?2, ?3, ?1, 'pending', 'migration-unreadable')",
        rusqlite::params![owner_disk, owner_kind, owner_id],
    ))?;
    Ok(())
}

fn record_inspection(
    conn: &Connection,
    inspection: BackingInspection,
    owner_kind: &str,
    owner_id: &str,
    owner_disk_path: &Path,
) -> BoxliteResult<()> {
    match inspection {
        BackingInspection::None => Ok(()),
        BackingInspection::Backing(backing) => {
            record(conn, &backing, owner_kind, owner_id, owner_disk_path)
        }
        BackingInspection::Unreadable => {
            record_uncertainty(conn, owner_kind, owner_id, owner_disk_path)
        }
    }
}

fn read_dir_checked(path: &Path) -> BoxliteResult<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(path) {
        Ok(entries) => entries
            .map(|entry| {
                entry.map_err(|error| {
                    boxlite_shared::errors::BoxliteError::Storage(format!(
                        "Cannot read entry in {}: {error}",
                        path.display()
                    ))
                })
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(boxlite_shared::errors::BoxliteError::Storage(format!(
            "Cannot read directory {}: {error}",
            path.display()
        ))),
    }
}

fn backfill_box_and_snapshot_backings(conn: &Connection, boxes_dir: &Path) -> BoxliteResult<()> {
    let entries = read_dir_checked(boxes_dir)?;
    for entry in entries {
        let box_dir = entry.path();
        if !box_dir.is_dir() {
            continue;
        }
        let Some(box_id) = box_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Never mutate disks during migration: an interrupted snapshot move is
        // recorded as pending uncertainty so runtime recovery (with live-shim
        // and checkpoint checks) resolves it before dependency decisions.
        let pending_snapshot_move = box_dir
            .join(".snapshot_pending")
            .try_exists()
            .map_err(|error| {
                boxlite_shared::errors::BoxliteError::Storage(format!(
                    "Cannot inspect snapshot marker in {}: {error}",
                    box_dir.display()
                ))
            })?;
        if pending_snapshot_move {
            let container =
                box_dir.join("disks").join(crate::disk::constants::filenames::CONTAINER_DISK);
            record_uncertainty(conn, "box", box_id, &container)?;
        }

        // Box's own disks: disk.qcow2 and guest-rootfs.qcow2 (owner = box).
        for disk in read_dir_checked(&box_dir.join("disks"))? {
            let path = disk.path();
            if path.extension().is_some_and(|e| e == "qcow2") {
                if pending_snapshot_move {
                    record_uncertainty(conn, "box", box_id, &path)?;
                } else {
                    let inspection = direct_backing(&path)?;
                    record_inspection(conn, inspection, "box", box_id, &path)?;
                }
            }
        }

        // Per-box snapshots: snapshots/{name}/disk.qcow2 (owner = snapshot id).
        for snap in read_dir_checked(&box_dir.join("snapshots"))? {
            let snap_dir = snap.path();
            if !snap_dir.is_dir() {
                continue;
            }
            let snap_disk = snap_dir.join(crate::disk::constants::filenames::CONTAINER_DISK);
            let snap_exists = snap_disk.try_exists().map_err(|error| {
                boxlite_shared::errors::BoxliteError::Storage(format!(
                    "Cannot inspect snapshot disk {}: {error}",
                    snap_disk.display()
                ))
            })?;
            if !snap_exists {
                continue;
            }
            // Snapshot identity is (box_id, name); the snapshot table keys by
            // its nanoid id, but the backfill only needs a stable owner_id.
            // Use the snapshot's DB id when present, else its directory name.
            let name = snap_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let snap_id = snapshot_id_lookup(conn, box_id, name)?
                .unwrap_or_else(|| format!("{box_id}/{name}"));
            if pending_snapshot_move {
                record_uncertainty(conn, "snapshot", &snap_id, &snap_disk)?;
            } else {
                let inspection = direct_backing(&snap_disk)?;
                record_inspection(conn, inspection, "snapshot", &snap_id, &snap_disk)?;
            }
        }
    }
    Ok(())
}

fn snapshot_id_lookup(
    conn: &Connection,
    box_id: &str,
    name: &str,
) -> BoxliteResult<Option<String>> {
    use rusqlite::OptionalExtension;
    let id: Option<String> = db_err!(
        conn.query_row(
            "SELECT id FROM snapshot WHERE box_id = ?1 AND name = ?2",
            rusqlite::params![box_id, name],
            |row| row.get(0),
        )
        .optional()
    )?;
    Ok(id)
}

fn backfill_base_backings(conn: &Connection, bases_dir: &Path) -> BoxliteResult<()> {
    for entry in read_dir_checked(bases_dir)? {
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            boxlite_shared::errors::BoxliteError::Storage(format!(
                "Cannot inspect base file {}: {error}",
                path.display()
            ))
        })?;
        if !file_type.is_file() || path.extension().is_none_or(|e| e != "qcow2") {
            continue;
        }
        let Some(base_id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let inspection = direct_backing(&path)?;
        record_inspection(conn, inspection, "base", base_id, &path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::BackingFormat;
    use crate::disk::Qcow2Helper;
    use tempfile::TempDir;

    fn open_in_memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(schema::SCHEMA_VERSION_TABLE).unwrap();
        conn.execute_batch(schema::SNAPSHOT_TABLE).unwrap();
        conn.execute_batch(
            "INSERT INTO schema_version (id, version, updated_at) VALUES (1, 11, '')",
        )
        .unwrap();
        conn
    }

    #[test]
    fn migration_creates_table_and_backfills_box_backing() {
        let home = TempDir::new().unwrap();
        let box_home = home.path().join("boxes/b1/disks");
        std::fs::create_dir_all(&box_home).unwrap();

        // A base file plus a box disk whose header points at it.
        let base = home.path().join("bases/baseabc.qcow2");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&base, true).unwrap();
        let box_disk = box_home.join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &box_disk, 8 * 1024 * 1024)
            .unwrap()
            .leak();

        let conn = open_in_memory();
        AddDiskBackingTable.run(&conn, Some(home.path())).unwrap();

        let backing: String = conn
            .query_row(
                "SELECT backing_path FROM disk_backing WHERE owner_kind='box' AND owner_id='b1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(backing, base.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn migration_records_pending_uncertainty_for_unreadable_header() {
        let home = TempDir::new().unwrap();
        let boxes_disks = home.path().join("boxes/b1/disks");
        std::fs::create_dir_all(&boxes_disks).unwrap();
        std::fs::write(boxes_disks.join("disk.qcow2"), b"not a qcow2 header").unwrap();

        let conn = open_in_memory();
        AddDiskBackingTable
            .run(&conn, Some(home.path()))
            .expect("unreadable header must keep uncertainty, not fail startup");
        let state: String = conn
            .query_row(
                "SELECT state FROM disk_backing WHERE owner_kind='box' AND owner_id='b1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "pending");
    }

    #[test]
    fn migration_marks_interrupted_snapshot_move_pending_without_mutating_disk() {
        let home = TempDir::new().unwrap();
        let box_dir = home.path().join("boxes/b1");
        std::fs::create_dir_all(box_dir.join("disks")).unwrap();
        let base = home.path().join("bases/parent01.qcow2");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        Qcow2Helper::create_disk(&base, true).unwrap();
        let snap_dir = box_dir.join("snapshots/S2");
        std::fs::create_dir_all(&snap_dir).unwrap();
        let snap_disk = snap_dir.join("disk.qcow2");
        Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Qcow2, &snap_disk, 1024 * 1024)
            .unwrap()
            .leak();
        let container = box_dir.join("disks/disk.qcow2");
        std::fs::write(
            box_dir.join(".snapshot_pending"),
            serde_json::json!({
                "snapshot_dir": snap_dir.to_string_lossy(),
                "container_disk": container.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let conn = open_in_memory();
        AddDiskBackingTable.run(&conn, Some(home.path())).unwrap();

        assert!(!container.exists(), "migration must not mutate the filesystem");
        assert!(snap_disk.exists(), "migration must not move snapshot files");
        let state: String = conn
            .query_row(
                "SELECT state FROM disk_backing WHERE owner_kind='box' AND owner_id='b1' \
                 AND owner_disk_path = ?1",
                rusqlite::params![crate::db::canonical_path_string(&container)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "pending");
        let snap_state: String = conn
            .query_row(
                "SELECT state FROM disk_backing WHERE owner_kind='snapshot' AND owner_id='b1/S2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(snap_state, "pending");
    }
}
