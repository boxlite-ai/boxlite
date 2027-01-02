//! Bind an unmarked Failed disk to its cached image. A pristine overlay is
//! reproducible offline. A written one needs evidence from the guest itself.

mod written;

use super::{BoxImpl, DiskRestart, RootfsSpec};
use crate::disk::{BackingFormat, Qcow2Helper, constants::ext4};
use crate::litebox::checkpoint::LaunchDisks;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;

fn unverified() -> BoxliteError {
    BoxliteError::InvalidState("cannot verify initial image disk".into())
}

impl BoxImpl {
    pub(super) async fn verify_legacy_disk(
        &self,
        disks: &LaunchDisks,
    ) -> BoxliteResult<DiskRestart> {
        let RootfsSpec::Image(reference) = &self.config.options.rootfs else {
            return Err(unverified());
        };
        let image = self
            .runtime
            .image_manager
            .cached_restart_image(reference)
            .await?
            .ok_or_else(unverified)?;
        let restart = DiskRestart {
            image: image.reference().to_owned(),
            config: image.restart_config().await?,
        };
        let (overlay, path, base) = disks.image_overlay(&self.layout)?;
        let size_gb = self
            .state
            .read()
            .disk_size_gb
            .or(self.config.options.disk_size_gb);
        let runtime = self.runtime.clone();
        tokio::task::spawn_blocking(move || {
            if !runtime.image_disk_mgr.matches_image_disk(&image, &path)? {
                return Err(unverified());
            }
            let size = size_gb
                .unwrap_or_default()
                .checked_mul(1 << 30)
                .ok_or_else(unverified)?;
            let temp = tempfile::tempdir_in(runtime.layout.temp_dir())?;
            let base_size = base.metadata()?.len();
            let original = Superblock::read(&base, 0, base_size)?;
            let capacity = size.max(base_size);
            let expected = Qcow2Helper::create_cow_child_disk_unsynced(
                &path,
                BackingFormat::Raw,
                &temp.path().join("expected.qcow2"),
                capacity,
            )?;
            let template = File::open(expected.path())?;
            if overlay.metadata()?.len() <= template.metadata()?.len() {
                return compare_overlay(&overlay, template);
            }
            if capacity <= base_size {
                return Err(unverified());
            }
            let first = written::verify_mapping(&overlay, &template, capacity)?;
            let guest = Superblock::read(&overlay, first, capacity)?;
            guest.verify_mount(&original)
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("verify image disk: {e}")))??;
        Ok(restart)
    }
}

struct Superblock([u8; 1024]);

impl Superblock {
    fn read(file: &File, first: u64, size: u64) -> BoxliteResult<Self> {
        let mut sb = Self([0; 1024]);
        file.read_exact_at(&mut sb.0, first + 1024)?;
        let blocks = u64::from(sb.field(0x04)) | (u64::from(sb.field(0x150)) << 32);
        if sb.0[0x38..0x3a] != 0xef53u16.to_le_bytes()
            || sb.field(0x18) != 2
            || size < ext4::MIN_DISK_SIZE_BYTES
            || blocks.checked_mul(ext4::BLOCK_SIZE) != Some(size)
        {
            return Err(unverified());
        }
        Ok(sb)
    }

    fn field(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.0[offset..offset + 4].try_into().unwrap())
    }

    fn verify_mount(&self, base: &Self) -> BoxliteResult<()> {
        let mounted = |sb: &Self| u64::from(sb.field(0x2c)) | (u64::from(sb.0[0x275]) << 32);
        let count = |sb: &Self| u16::from_le_bytes([sb.0[0x34], sb.0[0x35]]);
        if !base.valid_checksum()
            || !self.valid_checksum()
            || self.0[104..120] == [0; 16]
            || self.0[104..120] != base.0[104..120]
            || mounted(self) <= mounted(base)
            || count(self) <= count(base)
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn valid_checksum(&self) -> bool {
        // ext4 metadata_csum uses CRC32C without a final complement.
        if self.field(0x64) & 0x400 == 0 || self.0[0x175] != 1 {
            return false;
        }
        let mut crc = u32::MAX;
        for &byte in &self.0[..1020] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0x82f6_3b78 };
            }
        }
        crc == self.field(1020)
    }
}

// Older writers could leave a valid header followed by incomplete refcounts.
// Compare every byte of the initial COW, including its sparse regions.
fn compare_overlay(overlay: &File, mut expected: File) -> BoxliteResult<()> {
    if overlay.metadata()?.len() != expected.metadata()?.len() {
        return Err(unverified());
    }
    let mut offset = 0;
    let mut wanted = [0; 8192];
    let mut actual = [0; 8192];
    loop {
        let n = expected.read(&mut wanted)?;
        if n == 0 {
            return Ok(());
        }
        overlay.read_exact_at(&mut actual[..n], offset)?;
        if wanted[..n] != actual[..n] {
            return Err(unverified());
        }
        offset += n as u64;
    }
}

#[cfg(all(test, feature = "runner-internal"))]
mod tests {
    use super::*;
    use crate::images::test_support::seed_cached_restart;
    use crate::runtime::options::{BoxOptions, BoxliteOptions, ImageRegistry};
    use crate::runtime::rt_impl::RuntimeImpl;

    #[tokio::test]
    async fn legacy_migration_verifies_the_cached_base_and_initial_overlay() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let registry = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        registry.set_nonblocking(true).unwrap();
        let host = registry.local_addr().unwrap().to_string();
        let tag = format!("{host}/acme/app:v1");
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().into(),
            image_registries: vec![ImageRegistry::http(&host)],
            ..Default::default()
        })
        .unwrap();
        let bx = runtime
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Image(tag.clone()),
                    auto_delete: Some(0),
                    disk_size_gb: Some(1),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let local = bx.migration_box().unwrap();
        let path = local.layout.disk_path();
        let cache = runtime.layout.image_layout().disk_images_dir();
        let open =
            || LaunchDisks::open_for_migration(&local.layout, &runtime.layout.bases_dir()).unwrap();
        {
            let _disk = Qcow2Helper::create_disk(&path, false).unwrap();
            let error = local.verify_legacy_disk(&open()).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("cannot verify initial image disk")
            );
        }
        let digest = format!("sha256:{}", "a".repeat(64));
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["/app"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        seed_cached_restart(&runtime.image_manager, &tag, &digest, config).await;
        {
            let _disk = Qcow2Helper::create_disk(&path, false).unwrap();
            let error = local.verify_legacy_disk(&open()).await.unwrap_err();
            assert!(
                error.to_string().contains("direct image backing"),
                "{error}"
            );
        }
        let image = runtime
            .image_manager
            .cached_restart_image(&tag)
            .await
            .unwrap()
            .unwrap();
        let key = image.compute_image_digest().replace(':', "-");
        let source = home.path().join("image");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("app"), "ok").unwrap();
        let base =
            crate::disk::create_ext4_from_dir(&source, &home.path().join("base.ext4"), 0).unwrap();

        for case in [
            "original",
            "reserved",
            "different image",
            "foreign",
            "size",
            "partial",
            "corrupt refcounts",
            "trailing garbage",
            "bad base",
        ] {
            let backing = match case {
                "reserved" => cache.join(format!("{key}-r536870912.ext4")),
                "different image" => cache.join(format!("{}.ext4", digest.replace(':', "-"))),
                "foreign" => runtime.layout.bases_dir().join(format!("{key}.ext4")),
                _ => cache.join(format!("{key}.ext4")),
            };
            if case == "bad base" {
                File::create(&backing)
                    .unwrap()
                    .set_len(base.path().metadata().unwrap().len())
                    .unwrap();
            } else {
                std::fs::hard_link(base.path(), &backing).unwrap();
            }
            let bytes = if case == "size" { 2 << 30 } else { 1 << 30 };
            let _disk =
                Qcow2Helper::create_cow_child_disk(&backing, BackingFormat::Raw, &path, bytes)
                    .unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            if case == "partial" {
                file.set_len(file.metadata().unwrap().len() - 1).unwrap();
            } else if case == "corrupt refcounts" {
                file.write_all_at(&[0, 0], 3 << 16).unwrap();
            } else if case == "trailing garbage" {
                file.write_all_at(b"data", file.metadata().unwrap().len())
                    .unwrap();
            }
            let original = std::fs::read(&path).unwrap();
            let result = local.verify_legacy_disk(&open()).await;
            if matches!(case, "original" | "reserved") {
                let restart = result.unwrap();
                assert_eq!(restart.image, format!("{host}/acme/app@{digest}"));
                assert_eq!(restart.config.cmd, ["/app"]);
            } else {
                assert!(result.is_err(), "{case}");
            }
            assert_eq!(std::fs::read(&path).unwrap(), original);
            std::fs::remove_file(backing).unwrap();
        }
        assert_eq!(
            registry.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
