use boxlite_shared::constants::{STANDARD_MOUNT_TARGETS, normalize_target, paths_overlap};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

#[derive(serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunnerMount {
    #[serde(skip)]
    tag: String,
    source: PathBuf,
    target: String,
    executable: String,
    sha256: String,
}

impl RunnerMount {
    pub(crate) fn attach<'a>(
        self,
        manager: &mut super::ContainerVolumeManager<'_>,
        container_id: &str,
        mut user_targets: impl Iterator<Item = &'a str>,
    ) -> BoxliteResult<crate::jailer::PathAccess> {
        if user_targets.any(|target| paths_overlap(&self.target, target)) {
            return Err(BoxliteError::InvalidArgument(format!(
                "volume overlaps reserved Runner mount {}",
                self.target
            )));
        }
        manager.add_volume(
            container_id,
            &self.tag,
            &self.tag,
            self.source.clone(),
            &self.target,
            true,
            0,
            0,
            super::ContainerMountPayload::WholeDirectory,
        );
        Ok(crate::jailer::PathAccess {
            path: self.source,
            writable: false,
        })
    }
}

#[derive(PartialEq, Eq)]
struct VerifiedFile {
    device: u64,
    inode: u64,
    changed: (i64, i64),
    digest: String,
}

type Cache = Mutex<HashMap<PathBuf, VerifiedFile>>;

pub(crate) const RUNNER_MOUNT_DIR: &str = "/opt/boxlite/readonly-mounts.d";

pub(crate) async fn runner_mounts() -> Vec<RunnerMount> {
    static CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);
    tokio::task::spawn_blocking(|| {
        let config = Path::new(RUNNER_MOUNT_DIR);
        load(config, 0, Path::new("/"), &CACHE)
    })
    .await
    .unwrap_or_default()
}

fn trusted(path: &Path, directory: bool, owner: u32) -> bool {
    path.symlink_metadata().is_ok_and(|meta| {
        meta.uid() == owner
            && meta.mode() & 0o022 == 0
            && if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            }
    })
}

fn load(config: &Path, owner: u32, root: &Path, cache: &Cache) -> Vec<RunnerMount> {
    if !config.starts_with(root)
        || !config
            .ancestors()
            .take_while(|dir| *dir != root)
            .all(|dir| trusted(dir, true, owner))
    {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(config) else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if let Some(mount) = read_mount(&path, owner, root, cache) {
            mounts.push(mount);
        } else {
            tracing::warn!(?path, "skipping invalid Runner read-only mount");
        }
    }
    mounts.sort_by(|left, right| left.tag.cmp(&right.tag));
    mounts
}

fn read_mount(path: &Path, owner: u32, root: &Path, cache: &Cache) -> Option<RunnerMount> {
    let name = path.file_stem()?.to_str()?;
    if name.is_empty()
        || name.len() > 20
        || name.starts_with("BoxLite")
        || name.starts_with("uservol")
        || name == "boxlite"
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !trusted(path, false, owner)
        || path.metadata().ok()?.len() > 4096
    {
        return None;
    }
    let mut mount: RunnerMount = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    mount.tag = name.to_owned();
    if mount.source == root
        || normalize_target(&mount.target)? != mount.target
        || STANDARD_MOUNT_TARGETS
            .iter()
            .any(|target| paths_overlap(target, &mount.target))
        || normalize_target(mount.source.to_str()?)? != mount.source.to_str()?
        || !mount.source.starts_with(root)
        || !mount
            .source
            .ancestors()
            .take_while(|dir| *dir != root)
            .all(|dir| trusted(dir, true, owner))
        || Path::new(&mount.executable).file_name()?.to_str()? != mount.executable
    {
        return None;
    }
    let file = mount.source.join(&mount.executable);
    if !trusted(&file, false, owner) {
        return None;
    }
    let meta = file.metadata().ok()?;
    if meta.mode() & 0o111 == 0 {
        return None;
    }
    let identity = VerifiedFile {
        device: meta.dev(),
        inode: meta.ino(),
        changed: (meta.ctime(), meta.ctime_nsec()),
        digest: mount.sha256.clone(),
    };
    let mut verified = cache.lock().ok()?;
    if verified.get(&file) != Some(&identity) {
        let digest = crate::litebox::archive::sha256_file(&file).ok()?;
        if digest.strip_prefix("sha256:")? != mount.sha256 {
            return None;
        }
        verified.insert(file, identity);
    }
    Some(mount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn runner_mount_is_read_only_at_every_layer_and_rejects_conflicts() {
        use crate::volumes::{ContainerVolumeManager, GuestVolumeManager};
        let temp = tempfile::tempdir().unwrap();
        let mount = || RunnerMount {
            tag: "tool".into(),
            source: temp.path().into(),
            target: "/opt/tool".into(),
            executable: "tool".into(),
            sha256: String::new(),
        };
        let mut volumes = GuestVolumeManager::new();
        let mut manager = ContainerVolumeManager::new(&mut volumes);
        for target in ["/opt", "/opt/tool", "/opt/tool/bin"] {
            assert!(matches!(
                mount().attach(&mut manager, "box", [target].into_iter()),
                Err(BoxliteError::InvalidArgument(_))
            ));
        }
        let access = mount()
            .attach(&mut manager, "box", ["/opt/tools"].into_iter())
            .unwrap();
        assert_eq!(access.path, temp.path());
        assert!(!access.writable);
        let binds = manager.build_container_mounts();
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].destination, "/opt/tool");
        assert!(binds[0].read_only);
        assert!(matches!(&volumes.build_guest_mounts()[0],
            crate::portal::interfaces::VolumeConfig::Virtiofs {
                tag, read_only: true, container_id: Some(id), ..
            } if tag == "tool" && id == "box"));
        let shares = volumes.build_vmm_config().fs_shares;
        assert_eq!(shares.shares().len(), 1);
        let share = &shares.shares()[0];
        assert_eq!(share.tag, "tool");
        assert_eq!(share.host_path, temp.path());
        assert!(share.read_only);
    }

    #[test]
    fn runner_mounts_pick_up_late_installation_changes_and_removal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = root.join("mounts");
        let source = root.join("release");
        let file = source.join("tool");
        let owner = root.metadata().unwrap().uid();
        let cache = Cache::default();
        let mounts = || load(&config, owner, root, &cache);
        assert!(mounts().is_empty());
        fs::create_dir(&config).unwrap();
        fs::create_dir(&source).unwrap();
        let descriptor = config.join("tool.json");
        let spec = serde_json::json!({
            "source": source,
            "target": "/opt/tool",
            "executable": "tool",
            "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        });
        fs::write(&descriptor, spec.to_string()).unwrap();
        assert!(mounts().is_empty());
        fs::write(&file, b"abc").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(config.join("broken.json"), b"invalid").unwrap();
        let valid = mounts();
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].tag, "tool");
        assert_eq!(valid[0].target, "/opt/tool");
        assert_eq!(valid[0].source, source);
        assert_eq!(mounts().len(), 1);
        for (key, value) in [
            ("target", "/opt/../tool"),
            ("target", "/proc/tool"),
            ("executable", "../tool"),
            ("sha256", "wrong"),
        ] {
            let mut invalid = spec.clone();
            invalid[key] = value.into();
            fs::write(&descriptor, invalid.to_string()).unwrap();
            assert!(mounts().is_empty(), "{key} = {value}");
        }
        fs::write(&descriptor, spec.to_string()).unwrap();
        for mode in [0o644, 0o777] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert!(mounts().is_empty());
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(mounts().is_empty());
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mounts().len(), 1);
        fs::rename(&file, root.join("backup")).unwrap();
        fs::write(&file, b"modified").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(mounts().is_empty());
        fs::remove_file(&file).unwrap();
        symlink(root.join("backup"), &file).unwrap();
        assert!(mounts().is_empty());
        fs::remove_file(&file).unwrap();
        fs::rename(root.join("backup"), &file).unwrap();
        assert_eq!(mounts().len(), 1);
        fs::remove_file(descriptor).unwrap();
        assert!(mounts().is_empty());
    }
}
