//! Task: Container rootfs preparation.
//!
//! Pulls container image and prepares container rootfs:
//! - Disk-based: Creates ext4 disk image from merged layers (fast boot)
//! - Overlayfs: Extracts layers for guest-side overlayfs (flexible)
//!
//! For restart (reuse_rootfs=true), opens existing COW disk instead of creating new.

use super::{InitCtx, log_task_error, task_start};
#[cfg(test)]
use crate::disk::Disk;
#[cfg(test)]
use crate::images::{ContainerImageConfig, ResolvedImage};
use crate::litebox::init::rootfs_binder::{VmRootfsRequest, apply_user_overrides};
#[cfg(test)]
use crate::litebox::init::rootfs_binder::{
    create_cow_disk, image_for_new_disk, image_for_restart, names_one_build, pinned_ref,
    prepare_disk_rootfs, records_resolved_image,
};
#[cfg(test)]
use crate::litebox::init::types::ContainerRootfsPrepResult;
use crate::pipeline::PipelineTask;
#[cfg(test)]
use crate::runtime::layout::BoxFilesystemLayout;
#[cfg(test)]
use crate::runtime::options::RootfsSpec;
#[cfg(test)]
use crate::runtime::rt_impl::SharedRuntimeImpl;
use async_trait::async_trait;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

pub struct ContainerRootfsTask;

#[async_trait]
impl PipelineTask<InitCtx> for ContainerRootfsTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (box_options, runtime, layout, reuse_rootfs, built_from) = {
            let ctx = ctx.lock().await;
            let layout = ctx
                .layout
                .clone()
                .ok_or_else(|| BoxliteError::Internal("filesystem task must run first".into()))?;
            (
                ctx.config.options.clone(),
                ctx.runtime.clone(),
                layout,
                ctx.reuse_rootfs,
                ctx.built_from.clone(),
            )
        };

        let req = VmRootfsRequest {
            rootfs_spec: &box_options.rootfs,
            runtime: &runtime,
            layout: &layout,
            reuse_rootfs,
            disk_size_gb: box_options.disk_size_gb,
            built_from: built_from.as_ref(),
        };

        let mut prepared = runtime
            .rootfs_binder
            .prepare_vm_rootfs(&req)
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;

        let mut container_image_config = prepared.base_image_config.take().ok_or_else(|| {
            BoxliteError::Internal("prepared rootfs missing base image config".into())
        })?;
        let mut env = box_options.env.clone();
        // Inject secret placeholder env vars (e.g., BOXLITE_SECRET_OPENAI=<BOXLITE_SECRET:openai>).
        // The MITM proxy injects real values into request headers on the host.
        env.extend(box_options.secrets.iter().map(|s| s.env_pair()));
        if !env.is_empty() {
            container_image_config.merge_env(env);
        }
        apply_user_overrides(
            &mut container_image_config,
            box_options.entrypoint.as_deref(),
            box_options.cmd.as_deref(),
            box_options.user.as_deref(),
            box_options.working_dir.as_deref(),
        );

        let disk = prepared
            .disk
            .take()
            .ok_or_else(|| BoxliteError::Internal("prepared rootfs missing disk".into()))?;
        let resolved_image = prepared.resolved_image;

        let mut ctx = ctx.lock().await;
        ctx.container_image_config = Some(container_image_config);
        ctx.container_disk = Some(disk);
        ctx.guard.set_resolved_image(resolved_image.clone());
        ctx.resolved_image = resolved_image;

        Ok(())
    }

    fn name(&self) -> &str {
        "container_rootfs_prep"
    }
}

/// Pull image and prepare rootfs, then create or reuse COW disk (test helper).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_container_rootfs(
    rootfs_spec: &RootfsSpec,
    env: &[(String, String)],
    runtime: &SharedRuntimeImpl,
    layout: &BoxFilesystemLayout,
    reuse_rootfs: bool,
    disk_size_gb: Option<u64>,
    entrypoint_override: Option<&[String]>,
    cmd_override: Option<&[String]>,
    user_override: Option<&str>,
    working_dir_override: Option<&str>,
    built_from: Option<&ResolvedImage>,
) -> BoxliteResult<(ContainerImageConfig, Disk, Option<ResolvedImage>)> {
    let req = VmRootfsRequest {
        rootfs_spec,
        runtime,
        layout,
        reuse_rootfs,
        disk_size_gb,
        built_from,
    };
    let mut prepared = runtime.rootfs_binder.prepare_vm_rootfs(&req).await?;
    let mut container_image_config = prepared.base_image_config.take().ok_or_else(|| {
        BoxliteError::Internal("prepared rootfs missing base image config".into())
    })?;
    if !env.is_empty() {
        container_image_config.merge_env(env.to_vec());
    }
    apply_user_overrides(
        &mut container_image_config,
        entrypoint_override,
        cmd_override,
        user_override,
        working_dir_override,
    );
    let disk = prepared
        .disk
        .take()
        .ok_or_else(|| BoxliteError::Internal("prepared rootfs missing disk".into()))?;
    Ok((container_image_config, disk, prepared.resolved_image))
}

#[cfg(test)]
mod tests {
    use super::{
        apply_user_overrides, image_for_new_disk, image_for_restart, names_one_build, pinned_ref,
        records_resolved_image, run_container_rootfs,
    };
    use crate::db::Database;
    use crate::images::test_support::{registry_answering, registry_serving, seed_cached_build};
    use crate::images::{ContainerImageConfig, ImageManager, ResolvedImage};
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::runtime::options::{BoxliteOptions, ImageRegistry, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use sha2::{Digest, Sha256};

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const FIRST: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0";
    const NEWER: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1";

    #[test]
    fn entrypoint_and_cmd_overrides_resolve_image_defaults() {
        let strings = |args: &[&str]| {
            args.iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>()
        };
        let cases = [
            (None, None, vec!["image-init", "sleep", "infinity"]),
            (None, Some(vec!["--help"]), vec!["image-init", "--help"]),
            (
                Some(vec!["python3", "-m", "http.server"]),
                None,
                vec!["python3", "-m", "http.server"],
            ),
            (
                Some(vec!["python3"]),
                Some(vec!["--version"]),
                vec!["python3", "--version"],
            ),
            (Some(vec!["python3"]), Some(vec![]), vec!["python3"]),
            (None, Some(vec![]), vec!["image-init", "sleep", "infinity"]),
            (Some(vec![]), None, vec!["sleep", "infinity"]),
            (
                Some(vec![]),
                Some(vec!["echo", "hello"]),
                vec!["echo", "hello"],
            ),
            (Some(vec![]), Some(vec![]), vec!["sleep", "infinity"]),
        ];

        for image_has_entrypoint in [false, true] {
            for (entrypoint, cmd, expected) in &cases {
                let mut config = ContainerImageConfig {
                    entrypoint: if image_has_entrypoint {
                        strings(&["image-init"])
                    } else {
                        vec![]
                    },
                    cmd: strings(&["sleep", "infinity"]),
                    ..Default::default()
                };
                let entrypoint = entrypoint.as_deref().map(strings);
                let cmd = cmd.as_deref().map(strings);
                let expected = if !image_has_entrypoint && entrypoint.is_none() {
                    &expected[1..]
                } else {
                    expected.as_slice()
                };

                apply_user_overrides(
                    &mut config,
                    entrypoint.as_deref(),
                    cmd.as_deref(),
                    None,
                    None,
                );

                assert_eq!(
                    config.final_cmd(),
                    expected,
                    "image_has_entrypoint={image_has_entrypoint}, entrypoint={entrypoint:?}, cmd={cmd:?}"
                );
            }
        }
    }

    /// An image manager whose one registry answers 404 to everything, so any
    /// pull that asks it fails and only the cache can answer.
    async fn images_behind_a_404() -> (tempfile::TempDir, ImageManager, String) {
        let host = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        (dir, images, host)
    }

    fn recorded(digest: &str) -> ResolvedImage {
        ResolvedImage {
            manifest_digest: digest.to_string(),
            total_layer_size: 0,
        }
    }

    /// The cache may hold the tag, but a new disk still asks the registry.
    #[tokio::test]
    async fn a_new_disk_from_a_tag_asks_the_registry() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let answer = image_for_new_disk(&images, &tag).await;

        assert!(answer.is_err(), "the registry's 404 must reach the caller");
    }

    #[tokio::test]
    async fn a_new_disk_from_a_digest_is_answered_from_the_cache() {
        let (_dir, images, host) = images_behind_a_404().await;
        let pinned = format!("{host}/acme/app@{FIRST}");
        seed_cached_build(&images, &pinned, FIRST).await;

        let image = image_for_new_disk(&images, &pinned).await.unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// The tag's entry names another build; the restart reads its own.
    #[tokio::test]
    async fn a_restart_reads_the_build_its_disk_was_made_from() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;
        seed_cached_build(&images, &format!("{host}/acme/app@{NEWER}"), NEWER).await;

        let image = image_for_restart(&images, &tag, Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), NEWER);
    }

    #[tokio::test]
    async fn an_old_box_with_a_cold_cache_repulls_its_digest_at_the_saved_endpoint() {
        const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
        let config = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["saved-build"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let config_digest = digest_of(config);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len(),
            },
            "layers": [],
        })
        .to_string()
        .into_bytes();
        let digest = digest_of(&manifest);

        // The fixture serves only the recorded digest under the saved path.
        for repository in [
            "team/app",
            "0aaa0000-0000-4000-8000-000000000001/ghcr.io/team/app",
        ] {
            let host = registry_serving(vec![
                (
                    format!("/v2/{repository}/manifests/{digest}"),
                    200,
                    MANIFEST_TYPE,
                    manifest.clone(),
                ),
                (
                    format!("/v2/{repository}/blobs/{config_digest}"),
                    200,
                    "application/json",
                    config.to_vec(),
                ),
            ])
            .await;
            let home = tempfile::tempdir().unwrap();
            let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
                home_dir: home.path().join("runtime"),
                image_registries: vec![ImageRegistry::http(&host)],
                ..Default::default()
            })
            .unwrap();
            let layout = BoxFilesystemLayout::new(
                home.path().join("box"),
                FsLayoutConfig::without_bind_mount(),
                false,
            );
            let disk_path = layout.disk_path();
            std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();
            std::fs::write(&disk_path, b"existing disk").unwrap();

            let (image_config, _disk, build) = run_container_rootfs(
                &RootfsSpec::Image(format!("{host}/{repository}:v1")),
                &[],
                &runtime,
                &layout,
                true,
                None,
                None,
                None,
                None,
                None,
                Some(&recorded(&digest)),
            )
            .await
            .unwrap_or_else(|err| panic!("{repository} did not recover: {err}"));

            assert_eq!(image_config.final_cmd(), ["saved-build"]);
            assert_eq!(std::fs::read(&disk_path).unwrap(), b"existing disk");
            assert!(build.is_none());
        }
    }

    /// A recorded build this host can no longer read — gone from the cache,
    /// and the registry will not give it back — leaves the ref to answer.
    #[tokio::test]
    async fn a_restart_whose_build_cannot_be_read_reads_by_ref() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let image = image_for_restart(&images, &tag, Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// An image named without a registry is found through the search
    /// registries, and its restart must read its own build there — not the
    /// build the repository's `latest` names in the same cache.
    #[tokio::test]
    async fn a_restart_through_a_search_registry_reads_its_own_build() {
        let host = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host).with_search(true)],
            None,
        )
        .unwrap();
        let latest = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee2";
        seed_cached_build(&images, &format!("{host}/library/app:v1"), FIRST).await;
        seed_cached_build(&images, &format!("{host}/library/app@{NEWER}"), NEWER).await;
        seed_cached_build(&images, &format!("{host}/library/app:latest"), latest).await;

        let image = image_for_restart(&images, "app:v1", Some(&recorded(NEWER)))
            .await
            .unwrap();

        assert_eq!(image.manifest_digest(), NEWER);
    }

    #[tokio::test]
    async fn a_restart_with_nothing_recorded_reads_by_ref() {
        let (_dir, images, host) = images_behind_a_404().await;
        let tag = format!("{host}/acme/app:v1");
        seed_cached_build(&images, &tag, FIRST).await;

        let image = image_for_restart(&images, &tag, None).await.unwrap();

        assert_eq!(image.manifest_digest(), FIRST);
    }

    /// A digest, with or without the tag it was read from, needs no registry.
    #[test]
    fn a_digest_names_one_build() {
        assert!(names_one_build(&format!("quay.io/acme/app@{DIGEST}")));
        assert!(names_one_build(&format!("quay.io/acme/app:v1@{DIGEST}")));
    }

    /// A tag, written or implied, may have moved since this host cached it.
    #[test]
    fn a_tag_does_not() {
        assert!(!names_one_build("quay.io/acme/app:v1"));
        assert!(!names_one_build("alpine"));
    }

    /// What a restart asks for: the same repository, at the recorded build.
    /// A registry port is not a tag, and an unqualified ref stays unqualified.
    #[test]
    fn a_restart_asks_for_the_recorded_build() {
        let already_pinned = format!("quay.io/acme/app:v1@sha256:{}", "f".repeat(64));
        for (image_ref, pinned) in [
            ("quay.io/acme/app:v1", format!("quay.io/acme/app@{DIGEST}")),
            ("quay.io/acme/app", format!("quay.io/acme/app@{DIGEST}")),
            (
                "127.0.0.1:25000/acme/app:v1",
                format!("127.0.0.1:25000/acme/app@{DIGEST}"),
            ),
            (
                "127.0.0.1:25000/acme/app",
                format!("127.0.0.1:25000/acme/app@{DIGEST}"),
            ),
            ("alpine:3.21", format!("alpine@{DIGEST}")),
            (
                already_pinned.as_str(),
                format!("quay.io/acme/app@{DIGEST}"),
            ),
        ] {
            assert_eq!(
                pinned_ref(image_ref, DIGEST),
                pinned,
                "image_ref={image_ref}"
            );
        }
    }

    #[test]
    fn the_start_that_builds_the_disk_records_what_it_pulled() {
        assert!(records_resolved_image(
            &RootfsSpec::Image("alpine:3.21".into()),
            false
        ));
    }

    /// A restart builds no disk, so what it reads says nothing about the build
    /// its disk was made from; that record stays the one the first start made.
    #[test]
    fn a_restart_records_nothing_because_it_built_nothing() {
        assert!(!records_resolved_image(
            &RootfsSpec::Image("alpine:3.21".into()),
            true
        ));
    }

    #[test]
    fn a_local_rootfs_names_nothing_a_registry_could_resolve() {
        assert!(!records_resolved_image(
            &RootfsSpec::RootfsPath("/tmp/bundle".into()),
            false
        ));
    }
}

#[cfg(test)]
#[path = "tests/container_rootfs_cow.rs"]
mod cow_tests;
