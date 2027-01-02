//! End-to-end application-level snapshot lazy `OnceCell` prewarm on first
//! `create()`, `MAP_PRIVATE` fast restore, container override
//! rejection, warmup failure/timeout fail-open cleanup, multi-instance
//! isolation, smaps/THP verification, exact `BootLimits` and `@sha256:` digest
//! pin matching, and corrupt-template fallback.
//!
//! Run fail-open check (requires available virtualization host, e.g. /dev/kvm on Linux):
//! ```sh
//! cargo test -p boxlite --test app_snapshot_e2e app_snapshot_invalid_env_json_fails_open -- --ignored --test-threads=1
//! ```
//!
//! Run on Linux x86_64 with `/dev/kvm`, optional `VMM_KERNEL`, and a
//! `boxlite-shim` built with `--features native`:
//! ```sh
//! # Ordinary KVM host (does not require nested KVM):
//! cargo test -p boxlite --features native --test app_snapshot_e2e app_snapshot_fast_create_e2e -- --ignored --test-threads=1 --nocapture
//!
//! # BootLimits exact-match test (requires runner-internal for LiteBox::start_with_limits):
//! cargo test -p boxlite --features native,runner-internal --test app_snapshot_e2e app_snapshot_boot_limits_exact_match_e2e -- --ignored --test-threads=1 --nocapture
//!
//! # Digest-pin hit against tag-prewarmed template:
//! cargo test -p boxlite --features native --test app_snapshot_e2e app_snapshot_digest_pin_hits_tag_template_e2e -- --ignored --test-threads=1 --nocapture
//!
//! # Nested KVM host (also requires kvm_intel/kvm_amd nested=Y/1, cgroup v2, and user namespaces):
//! cargo test -p boxlite --features native --test app_snapshot_e2e app_snapshot_nested_virtualization_e2e -- --ignored --test-threads=1 --nocapture
//! ```

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
mod common;

use boxlite::BoxliteRuntime;
use boxlite::runtime::options::BoxliteOptions;
use boxlite_test_utils::home::PerTestBoxHome;
use std::path::{Path, PathBuf};

const APP_SNAPSHOTS_ENV: &str = "BOXLITE_APP_SNAPSHOTS";
const CHILD_STAGE_ENV: &str = "BOXLITE_E2E_CHILD_STAGE";
const CHILD_HOME_ENV: &str = "BOXLITE_E2E_CHILD_HOME";
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
const CHILD_STATE_ENV: &str = "BOXLITE_E2E_CHILD_STATE";

fn run_child_stage(
    test_filter: &str,
    stage: &str,
    home: &Path,
    app_snapshots_json: Option<&str>,
    extra_env: &[(&str, &str)],
) {
    let exe = std::env::current_exe().expect("resolve current test executable");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--exact", test_filter, "--ignored", "--nocapture"])
        .env(CHILD_STAGE_ENV, stage)
        .env(CHILD_HOME_ENV, home)
        .env_remove("BOXLITE_NATIVE_KERNEL_PATH");
    match app_snapshots_json {
        Some(raw) => {
            cmd.env(APP_SNAPSHOTS_ENV, raw);
        }
        None => {
            cmd.env_remove(APP_SNAPSHOTS_ENV);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("spawn child stage {stage} for {test_filter} failed: {e}"));
    assert!(
        status.success(),
        "child stage {stage} for {test_filter} failed with status {status}"
    );
}

fn child_stage() -> Option<String> {
    std::env::var(CHILD_STAGE_ENV).ok()
}

fn child_home_path() -> PathBuf {
    PathBuf::from(std::env::var_os(CHILD_HOME_ENV).expect("missing BOXLITE_E2E_CHILD_HOME"))
}

fn current_thread_tokio_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread tokio runtime")
}

#[test]
#[ignore = "requires available virtualization host (/dev/kvm on Linux or Hypervisor.framework on macOS); pure env fail-open parsing is covered by boxlite --lib unit tests"]
fn app_snapshot_invalid_env_json_fails_open() {
    if child_stage().as_deref() != Some("invalid-env") {
        let home = PerTestBoxHome::isolated();
        run_child_stage(
            "app_snapshot_invalid_env_json_fails_open",
            "invalid-env",
            &home.path,
            Some("{not valid json"),
            &[],
        );
        return;
    }

    let home_path = child_home_path();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home_path.clone(),
        ..Default::default()
    })
    .expect("invalid BOXLITE_APP_SNAPSHOTS JSON must fail open and not block runtime creation");
    current_thread_tokio_rt().block_on(async {
        let infos = runtime
            .list_info()
            .await
            .expect("list_info succeeds after fail-open");
        assert!(infos.is_empty());
        assert!(
            !home_path.join("app-snapshots").exists(),
            "invalid env config must not create app-snapshots directory"
        );
        runtime.shutdown(None).await.expect("shutdown runtime");
    });
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
mod kvm_e2e {
    use super::{
        CHILD_STATE_ENV, child_home_path, child_stage, common, current_thread_tokio_rt,
        run_child_stage,
    };
    use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
    use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder};
    use boxlite::runtime::options::{BoxOptions, BoxliteOptions, NetworkSpec, VolumeSpec};
    use boxlite::{BoxCommand, BoxStatus, BoxliteRuntime, ExportOptions, LiteBox, VmmKind};
    use boxlite_test_utils::home::PerTestBoxHome as OwnedTestHome;
    use futures::StreamExt;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone, Serialize)]
    struct EnvAppSnapshotConfig {
        enabled: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        dir: Option<PathBuf>,
        #[serde(skip_serializing_if = "Option::is_none")]
        kernel: Option<PathBuf>,
        security_enabled: bool,
        profiles: Vec<EnvAppSnapshotProfile>,
    }

    #[derive(Debug, Clone, Serialize)]
    struct EnvAppSnapshotProfile {
        image: String,
        cpus: u8,
        memory_mib: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_size_gb: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_cpus: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        boot_memory_limit_mib: Option<u32>,
        network_enabled: bool,
        nested_virtualization: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        warmup_cmd: Option<Vec<String>>,
        warmup_timeout_secs: u64,
    }

    #[derive(Debug, Clone, Deserialize)]
    struct PublishedTemplateMeta {
        key: String,
        generation_dir: String,
    }

    #[derive(Debug, Clone)]
    struct PublishedTemplate {
        key: String,
        generation_dir: String,
        template_dir: PathBuf,
    }

    fn serialize_env_config(cfg: &EnvAppSnapshotConfig) -> String {
        serde_json::to_string(cfg).expect("serialize BOXLITE_APP_SNAPSHOTS config")
    }

    fn scan_published_templates(app_snapshots_dir: &Path) -> (Vec<PublishedTemplate>, Vec<String>) {
        let mut templates = Vec::new();
        let mut notes = Vec::new();
        let roots_dir = app_snapshots_dir.join("roots");
        let entries = match std::fs::read_dir(app_snapshots_dir) {
            Ok(entries) => entries,
            Err(err) => {
                notes.push(format!(
                    "read_dir {} failed: {err}",
                    app_snapshots_dir.display()
                ));
                return (templates, notes);
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !path.is_dir() || name == "roots" || name.contains(".tmp.") {
                continue;
            }
            let meta_path = path.join("meta.json");
            if !meta_path.is_file() {
                notes.push(format!("missing meta.json in {}", path.display()));
                continue;
            }
            let raw = match std::fs::read_to_string(&meta_path) {
                Ok(raw) => raw,
                Err(err) => {
                    notes.push(format!("read {} failed: {err}", meta_path.display()));
                    continue;
                }
            };
            let meta: PublishedTemplateMeta = match serde_json::from_str(&raw) {
                Ok(meta) => meta,
                Err(err) => {
                    notes.push(format!("parse {} failed: {err}", meta_path.display()));
                    continue;
                }
            };
            if meta.key.is_empty() || meta.generation_dir.is_empty() {
                notes.push(format!(
                    "invalid empty key/generation_dir in {}",
                    meta_path.display()
                ));
                continue;
            }
            if meta.key != name {
                notes.push(format!(
                    "key mismatch in {}: meta.key={} dir={name}",
                    meta_path.display(),
                    meta.key
                ));
                continue;
            }
            let gen_path = roots_dir.join(&meta.generation_dir);
            if !gen_path.is_dir() {
                notes.push(format!(
                    "missing generation dir {} referenced by {}",
                    gen_path.display(),
                    meta_path.display()
                ));
                continue;
            }
            templates.push(PublishedTemplate {
                key: meta.key,
                generation_dir: meta.generation_dir,
                template_dir: path,
            });
        }
        templates.sort_by(|a, b| a.key.cmp(&b.key));
        (templates, notes)
    }

    async fn trigger_lazy_prewarm(runtime: &BoxliteRuntime, kernel: Option<&Path>, label: &str) {
        let bx = runtime
            .create(
                native_box_opts(kernel),
                Some(format!("app-snap-trigger-{label}")),
            )
            .await
            .unwrap_or_else(|e| panic!("trigger create ({label}) failed: {e}"));
        let id = bx.id().as_str().to_owned();
        runtime
            .remove(&id, true)
            .await
            .unwrap_or_else(|e| panic!("remove trigger box ({label}) failed: {e}"));
    }

    fn assert_app_snapshot_templates(
        home: &PerTestBoxHome,
        expected_count: usize,
    ) -> Vec<PublishedTemplate> {
        let app_snapshots_dir = home.path.join("app-snapshots");
        let (templates, notes) = scan_published_templates(&app_snapshots_dir);
        if templates.len() < expected_count {
            let dir_entries: Vec<String> = std::fs::read_dir(&app_snapshots_dir)
                .map(|iter| {
                    iter.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let root_entries = list_roots_entries(home);
            panic!(
                "expected {expected_count} app snapshot template(s) in {} after first create() prewarm; entries={dir_entries:?} roots={root_entries:?} discovered={templates:?} notes={notes:?}",
                app_snapshots_dir.display()
            );
        }
        templates
    }

    fn assert_log_matching(
        captured_logs: &Arc<Mutex<Vec<u8>>>,
        offset: usize,
        label: &str,
        predicate: impl Fn(&str) -> bool,
    ) -> String {
        let slice = {
            let bytes = captured_logs.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&bytes[offset..]).into_owned()
        };
        assert!(
            predicate(&slice),
            "expected log ({label}) after first create() prewarm; captured tail:\n{slice}"
        );
        slice
    }

    fn pin_image_ref(image_ref: &str, manifest_digest: &str) -> String {
        let trimmed = image_ref.trim();
        let digest = manifest_digest.trim().to_ascii_lowercase();
        assert!(
            matches!(
                digest.strip_prefix("sha256:"),
                Some(hex) if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
            ),
            "invalid manifest digest {manifest_digest:?}"
        );
        let name = trimmed.split_once('@').map_or(trimmed, |(repo, _)| repo);
        let repo = match name.rsplit_once(':') {
            Some((repository, tag)) if !tag.contains('/') && !tag.is_empty() => repository,
            _ => name,
        };
        format!("{repo}@{digest}")
    }

    #[derive(Clone)]
    struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
        type Writer = CapturingWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn install_log_capture() -> Arc<Mutex<Vec<u8>>> {
        static LOG_BUFFER: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
        Arc::clone(LOG_BUFFER.get_or_init(|| {
            let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(CapturingWriter(Arc::clone(&buffer)))
                .with_ansi(false)
                .try_init();
            buffer
        }))
    }

    const TEST_IMAGE: &str = "alpine:latest";
    const TEST_CPUS: u8 = 1;
    const TEST_MEMORY_MIB: u32 = 512;
    const WARMUP_MARKER_PATH: &str = "/var/tmp/warmup-marker";
    const WARMUP_MARKER_VALUE: &str = "warmed-v1";
    const POST_RESTORE_FAIL_SYMLINK: &str = "/var/tmp/post-restore-symlink";

    struct BorrowedHome {
        path: PathBuf,
    }

    type PerTestBoxHome = BorrowedHome;

    fn build_runtime(home: &PerTestBoxHome, enable_custom_kernel: bool) -> BoxliteRuntime {
        let mut builder = RuntimeBuilder::new(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: common::test_registries(),
            ..Default::default()
        });
        if enable_custom_kernel {
            builder = builder.enable(ExperimentalFeature::CustomKernel);
        }
        builder.build().expect("create native runtime")
    }

    fn disabled_env_json() -> String {
        serialize_env_config(&EnvAppSnapshotConfig {
            enabled: false,
            dir: None,
            kernel: None,
            security_enabled: false,
            profiles: Vec::new(),
        })
    }

    fn app_snapshot_env_json(
        kernel: Option<&Path>,
        warmup_cmd: Vec<String>,
        warmup_timeout_secs: u64,
    ) -> String {
        serialize_env_config(&EnvAppSnapshotConfig {
            enabled: true,
            dir: None,
            kernel: kernel.map(Path::to_path_buf),
            security_enabled: false,
            profiles: vec![EnvAppSnapshotProfile {
                image: TEST_IMAGE.to_string(),
                cpus: TEST_CPUS,
                memory_mib: TEST_MEMORY_MIB,
                disk_size_gb: None,
                max_cpus: None,
                boot_memory_limit_mib: None,
                network_enabled: false,
                nested_virtualization: false,
                warmup_cmd: Some(warmup_cmd),
                warmup_timeout_secs,
            }],
        })
    }

    fn default_warmup_env_json(kernel: Option<&Path>) -> String {
        app_snapshot_env_json(
            kernel,
            vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "printf '{WARMUP_MARKER_VALUE}' > {WARMUP_MARKER_PATH} && \
                 ln -sfn /var/tmp {POST_RESTORE_FAIL_SYMLINK} && sync"
                ),
            ],
            30,
        )
    }

    fn native_box_opts(kernel: Option<&Path>) -> BoxOptions {
        let mut options = common::alpine_opts();
        options.cpus = Some(f64::from(TEST_CPUS));
        options.memory_mib = Some(TEST_MEMORY_MIB);
        options.network = NetworkSpec::Disabled;
        options.advanced.security.jailer_enabled = false;
        options.advanced.vmm = Some(VmmKind::Native);
        if let Some(kernel) = kernel {
            custom_kernel::configure(
                &mut options,
                KernelOptions::new(kernel).with_format(KernelFormat::Elf),
            );
        }
        options
    }

    fn read_console_tail(home: &PerTestBoxHome, box_id: &str) -> String {
        let console_log = home
            .path
            .join("boxes")
            .join(box_id)
            .join("logs")
            .join("console.log");
        let text = std::fs::read_to_string(&console_log).unwrap_or_default();
        let len = text.len();
        text[len.saturating_sub(4096)..].to_string()
    }

    async fn shell_output(home: &PerTestBoxHome, bx: &LiteBox, script: &str) -> String {
        let mut execution = bx
            .exec(BoxCommand::new("sh").args(["-c", script]))
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "exec failed for {script:?} on box {}: {e}\nconsole:\n{}",
                    bx.id().as_str(),
                    read_console_tail(home, bx.id().as_str())
                )
            });
        let mut output = String::new();
        if let Some(mut stdout) = execution.stdout() {
            while let Some(chunk) = stdout.next().await {
                output.push_str(&chunk);
            }
        }
        let result = execution.wait().await.expect("wait for exec");
        assert_eq!(
            result.exit_code,
            0,
            "script failed (exit {}): {script}\nstdout: {output}\nconsole:\n{}",
            result.exit_code,
            read_console_tail(home, bx.id().as_str())
        );
        output
    }

    async fn assert_warmup_marker_absent(home: &PerTestBoxHome, bx: &LiteBox, label: &str) {
        let out = shell_output(
            home,
            bx,
            &format!(
                "if [ -e {WARMUP_MARKER_PATH} ]; then printf 'present'; else printf 'absent'; fi"
            ),
        )
        .await;
        assert_eq!(
            out, "absent",
            "{label} must not see {WARMUP_MARKER_PATH} (must cold-boot without warmup_cmd)"
        );
    }

    async fn assert_warmup_marker_value(home: &PerTestBoxHome, bx: &LiteBox, label: &str) {
        let out = shell_output(home, bx, &format!("cat {WARMUP_MARKER_PATH}")).await;
        assert_eq!(
            out, WARMUP_MARKER_VALUE,
            "{label} must observe persisted {WARMUP_MARKER_PATH} from snapshot warmup_cmd"
        );
    }

    async fn create_and_echo_with_opts(
        runtime: &BoxliteRuntime,
        home: &PerTestBoxHome,
        options: BoxOptions,
        name: &str,
        marker: &str,
    ) -> (LiteBox, Duration, Duration, Duration, Duration) {
        let start = Instant::now();
        let bx = runtime
            .create(options, Some(name.to_string()))
            .await
            .unwrap_or_else(|e| panic!("create {name} failed: {e}"));
        let create_elapsed = start.elapsed();

        let start_begin = Instant::now();
        if let Err(err) = bx.start().await {
            panic!(
                "start {name} failed: {err}\nconsole:\n{}",
                read_console_tail(home, bx.id().as_str())
            );
        }
        let start_elapsed = start_begin.elapsed();

        let exec_begin = Instant::now();
        let out = shell_output(home, &bx, &format!("printf '%s' '{marker}'")).await;
        assert_eq!(out, marker, "unexpected exec output for {name}");
        let exec_elapsed = exec_begin.elapsed();
        let total_elapsed = start.elapsed();
        (
            bx,
            create_elapsed,
            start_elapsed,
            exec_elapsed,
            total_elapsed,
        )
    }

    async fn create_and_echo(
        runtime: &BoxliteRuntime,
        home: &PerTestBoxHome,
        kernel: Option<&Path>,
        name: &str,
        marker: &str,
    ) -> (LiteBox, Duration, Duration, Duration, Duration) {
        create_and_echo_with_opts(runtime, home, native_box_opts(kernel), name, marker).await
    }

    fn list_template_dirs(home: &PerTestBoxHome) -> Vec<PathBuf> {
        let root = home.path.join("app-snapshots");
        if !root.exists() {
            return Vec::new();
        }
        std::fs::read_dir(&root)
            .unwrap_or_else(|e| panic!("read template root {} failed: {e}", root.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("app-v1-"))
            })
            .collect()
    }

    fn list_roots_entries(home: &PerTestBoxHome) -> BTreeSet<String> {
        let roots = home.path.join("app-snapshots").join("roots");
        if !roots.exists() {
            return BTreeSet::new();
        }
        std::fs::read_dir(&roots)
            .unwrap_or_else(|e| panic!("read template roots dir {} failed: {e}", roots.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn read_meta_generation_dir(template_dir: &Path) -> String {
        let meta_json = std::fs::read_to_string(template_dir.join("meta.json"))
            .expect("read template meta.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&meta_json).expect("parse template meta.json");
        parsed
            .get("generation_dir")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("meta.json missing generation_dir: {meta_json}"))
            .to_owned()
    }

    fn read_meta_artifact_path(template_dir: &Path, filename: &str) -> PathBuf {
        let gen_dir = read_meta_generation_dir(template_dir);
        let template_root = template_dir
            .parent()
            .expect("template_dir must have parent template_root");
        template_root.join("roots").join(gen_dir).join(filename)
    }

    fn assert_no_template_dirs(home: &PerTestBoxHome, label: &str) {
        let dirs = list_template_dirs(home);
        assert!(
            dirs.is_empty(),
            "{label}: expected no app-v1-* template dirs in {}/app-snapshots, got {dirs:?}",
            home.path.display()
        );
        let root = home.path.join("app-snapshots");
        if root.exists() {
            let staging: Vec<String> = std::fs::read_dir(&root)
                .unwrap_or_else(|e| panic!("read template root {} failed: {e}", root.display()))
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp."))
                .collect();
            assert!(
                staging.is_empty(),
                "{label}: expected no .tmp.* staging entries in {}, got {staging:?}",
                root.display()
            );
        }
        let root_artifacts: Vec<String> = list_roots_entries(home).into_iter().collect();
        assert!(
            root_artifacts.is_empty(),
            "{label}: expected no generation dirs or .tmp entries in {}/app-snapshots/roots, got {root_artifacts:?}",
            home.path.display()
        );
    }

    fn find_single_template_dir(home: &PerTestBoxHome) -> PathBuf {
        let entries = list_template_dirs(home);
        assert_eq!(
            entries.len(),
            1,
            "expected exactly 1 app-v1-* template dir in {}/app-snapshots, got {entries:?}",
            home.path.display()
        );
        entries.into_iter().next().unwrap()
    }

    async fn assert_no_orphan_boxes(runtime: &BoxliteRuntime, home: &PerTestBoxHome, label: &str) {
        let infos = runtime
            .list_info()
            .await
            .unwrap_or_else(|e| panic!("{label}: list_info failed: {e}"));
        assert!(
            infos.is_empty(),
            "{label}: expected runtime.list_info() to be empty, got {infos:?}"
        );
        let boxes_dir = home.path.join("boxes");
        if !boxes_dir.exists() {
            return;
        }
        let leftover: Vec<PathBuf> = std::fs::read_dir(&boxes_dir)
            .unwrap_or_else(|e| panic!("{label}: read {} failed: {e}", boxes_dir.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftover.is_empty(),
            "{label}: expected no leftover entries in {}, got {leftover:?}",
            boxes_dir.display()
        );
    }

    fn verify_template_artifacts(home: &PerTestBoxHome, template_dir: &Path) -> PathBuf {
        let key = template_dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("template dir name must be valid UTF-8");
        let meta_path = template_dir.join("meta.json");
        let meta_file = std::fs::metadata(&meta_path)
            .unwrap_or_else(|e| panic!("missing template artifact {}: {e}", meta_path.display()));
        assert!(
            meta_file.is_file() && meta_file.len() > 0,
            "template artifact {} must be a non-empty regular file",
            meta_path.display()
        );
        for legacy in ["state", "memory", "root.qcow2", "nonzero_chunks.bin"] {
            assert!(
                !template_dir.join(legacy).exists(),
                "legacy {legacy} must not exist inside {}",
                template_dir.display()
            );
        }
        let meta_json = std::fs::read_to_string(&meta_path).expect("read template meta.json");
        assert!(
            !meta_json.contains("nonzero_chunks") && !meta_json.contains("total_chunks"),
            "meta.json must not contain sparse THP fields: {meta_json}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&meta_json).expect("parse template meta.json");
        let roots_dir = home.path.join("app-snapshots").join("roots");
        let prefix = format!("{key}-");
        let generation_dir = parsed
            .get("generation_dir")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("meta.json missing generation_dir: {meta_json}"));
        let gen_id = generation_dir.strip_prefix(&prefix).unwrap_or_else(|| {
            panic!("unexpected generation_dir {generation_dir:?} for key {key:?}")
        });
        assert!(
            !gen_id.is_empty(),
            "empty generation id in generation_dir {generation_dir:?}"
        );
        let gen_path = roots_dir.join(generation_dir);
        assert!(
            gen_path.is_dir(),
            "missing immutable generation dir {}",
            gen_path.display()
        );
        for filename in ["root.qcow2", "state", "memory"] {
            let artifact_path = gen_path.join(filename);
            let artifact_meta = std::fs::metadata(&artifact_path).unwrap_or_else(|e| {
                panic!(
                    "missing immutable template artifact {}: {e}",
                    artifact_path.display()
                )
            });
            assert!(
                artifact_meta.is_file() && artifact_meta.len() > 0,
                "immutable template artifact {} must be a non-empty regular file",
                artifact_path.display()
            );
        }
        let root_qcow2_path = gen_path.join("root.qcow2");
        println!(
            "[app_snapshot_e2e] template dir={} gen_dir={} root={} meta={}",
            template_dir.display(),
            gen_path.display(),
            root_qcow2_path.display(),
            meta_json.trim()
        );
        root_qcow2_path
    }

    fn read_shim_pid(home: &PerTestBoxHome, box_id: &str) -> u32 {
        let pid_file = home.path.join("boxes").join(box_id).join("shim.pid");
        let contents = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|e| panic!("read {} failed: {e}", pid_file.display()));
        contents
            .lines()
            .next()
            .expect("shim.pid must contain a PID line")
            .trim()
            .parse::<u32>()
            .unwrap_or_else(|e| panic!("invalid PID in {}: {contents:?} ({e})", pid_file.display()))
    }

    struct VmaBlock {
        header: String,
        lines: Vec<String>,
    }

    fn parse_smaps_memory_vmas(pid: u32, memory_path: &Path) -> Vec<VmaBlock> {
        let smaps_path = format!("/proc/{pid}/smaps");
        let content = std::fs::read_to_string(&smaps_path)
            .unwrap_or_else(|e| panic!("read {smaps_path} failed: {e}"));
        let needle = memory_path.to_string_lossy();
        let mut blocks = Vec::new();
        let mut current: Option<VmaBlock> = None;

        for line in content.lines() {
            let is_header = line.split_whitespace().next().is_some_and(|first| {
                let Some((start, end)) = first.split_once('-') else {
                    return false;
                };
                !start.is_empty()
                    && !end.is_empty()
                    && start.bytes().all(|b| b.is_ascii_hexdigit())
                    && end.bytes().all(|b| b.is_ascii_hexdigit())
            });
            if is_header {
                if let Some(block) = current.take()
                    && block.header.contains(needle.as_ref())
                {
                    blocks.push(block);
                }
                current = Some(VmaBlock {
                    header: line.to_string(),
                    lines: Vec::new(),
                });
            } else if let Some(block) = &mut current {
                block.lines.push(line.to_string());
            }
        }
        if let Some(block) = current
            && block.header.contains(needle.as_ref())
        {
            blocks.push(block);
        }
        blocks
    }

    fn parse_smaps_kb(vma: &VmaBlock, key: &str) -> u64 {
        let line = vma
            .lines
            .iter()
            .find(|line| line.starts_with(key))
            .unwrap_or_else(|| panic!("missing {key} for VMA {}", vma.header));
        let value = line
            .trim_start_matches(key)
            .split_whitespace()
            .next()
            .unwrap_or_else(|| panic!("malformed {key} line: {line:?}"));
        value
            .parse::<u64>()
            .unwrap_or_else(|e| panic!("invalid kB value in {line:?}: {e}"))
    }

    fn thp_restore_expected() -> bool {
        if std::env::var_os("BOXLITE_VMM_USE_THP").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return false;
        }
        let Ok(content) = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
        else {
            return false;
        };
        let mut active = None;
        for token in content.split_whitespace() {
            if let Some(mode) = token.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if active.is_some() {
                    return false;
                }
                active = Some(mode);
            }
        }
        matches!(active, Some("always" | "madvise"))
    }

    fn read_proc_comm(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_owned())
    }

    fn read_proc_children(pid: u32) -> Vec<u32> {
        let mut children = Vec::new();
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return children;
        };
        for entry in tasks.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for tok in text.split_whitespace() {
                if let Ok(child) = tok.parse::<u32>() {
                    children.push(child);
                }
            }
        }
        children
    }

    /// Resolve the real `boxlite-shim` PID whose `smaps` holds guest RAM.
    ///
    /// When `jailer_enabled = true`, `shim.pid` points to the outer `bwrap`
    /// wrapper process (`Rss ~2 MiB`). Walk `/proc/<p>/task/*/children` to find
    /// the inner `boxlite-shim` descendant instead of checking `bwrap`.
    fn resolve_smaps_target_pid(outer_pid: u32) -> u32 {
        if read_proc_comm(outer_pid).as_deref() != Some("bwrap") {
            return outer_pid;
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![outer_pid];
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if pid != outer_pid
                && let Some(comm) = read_proc_comm(pid)
                && comm.contains("boxlite-shim")
            {
                return pid;
            }
            stack.extend(read_proc_children(pid));
        }
        panic!(
            "outer pid {outer_pid} is bwrap, but no boxlite-shim descendant found (visited={visited:?})"
        );
    }

    fn verify_private_no_thp_and_print_smaps(
        home: &PerTestBoxHome,
        box_id: &str,
        label: &str,
        template_dir: &Path,
    ) {
        let outer_pid = read_shim_pid(home, box_id);
        let pid = resolve_smaps_target_pid(outer_pid);
        let memory_path = read_meta_artifact_path(template_dir, "memory");
        let vmas = parse_smaps_memory_vmas(pid, &memory_path);
        if thp_restore_expected() {
            assert!(
                vmas.is_empty(),
                "expected no file-backed VMA for {} when BOXLITE_VMM_USE_THP=1 and host THP is active (outer pid {outer_pid}, shim pid {pid})",
                memory_path.display()
            );
        } else {
            assert!(
                !vmas.is_empty(),
                "expected at least one VMA mapping {} for {label} (outer pid {outer_pid}, shim pid {pid})",
                memory_path.display()
            );
        }

        if pid != outer_pid {
            println!(
                "[app_snapshot_e2e] smaps for {label} (box={box_id}, outer_pid={outer_pid}, shim_pid={pid}):"
            );
        } else {
            println!("[app_snapshot_e2e] smaps for {label} (box={box_id}, shim_pid={pid}):");
        }
        for vma in &vmas {
            let perms = vma
                .header
                .split_whitespace()
                .nth(1)
                .unwrap_or_else(|| panic!("malformed smaps header: {}", vma.header));
            assert_eq!(
                perms,
                "rw-p",
                "expected MAP_PRIVATE ('rw-p') mapping for {}, got perms={perms:?} header={}",
                memory_path.display(),
                vma.header
            );

            let vm_flags_line = vma
                .lines
                .iter()
                .find(|line| line.starts_with("VmFlags:"))
                .unwrap_or_else(|| panic!("missing VmFlags for VMA {}", vma.header));
            let flags: Vec<&str> = vm_flags_line
                .trim_start_matches("VmFlags:")
                .split_whitespace()
                .collect();
            assert!(
                !flags.contains(&"hg"),
                "VMA must not have THP 'hg' flag (MADV_HUGEPAGE): {vm_flags_line} header={}",
                vma.header
            );
            for key in ["AnonHugePages:", "ShmemPmdMapped:", "FilePmdMapped:"] {
                let kb = parse_smaps_kb(vma, key);
                assert_eq!(
                    kb, 0,
                    "expected {key} == 0 for template memory VMA, got {kb} kB header={}",
                    vma.header
                );
            }

            println!("  VMA: {}", vma.header);
            for prefix in [
                "Size:",
                "Rss:",
                "Pss:",
                "Shared_Clean:",
                "Shared_Dirty:",
                "Private_Clean:",
                "Private_Dirty:",
                "AnonHugePages:",
                "ShmemPmdMapped:",
                "FilePmdMapped:",
                "VmFlags:",
            ] {
                if let Some(line) = vma.lines.iter().find(|l| l.starts_with(prefix)) {
                    println!("    {line}");
                }
            }
        }

        let rollup_path = format!("/proc/{pid}/smaps_rollup");
        let rollup = std::fs::read_to_string(&rollup_path)
            .unwrap_or_else(|e| panic!("read {rollup_path} failed: {e}"));
        println!("[app_snapshot_e2e] smaps_rollup for {label} (shim_pid={pid}):");
        for line in rollup.lines() {
            for prefix in [
                "Rss:",
                "Pss:",
                "Shared_Clean:",
                "Shared_Dirty:",
                "Private_Clean:",
                "Private_Dirty:",
                "Anonymous:",
                "AnonHugePages:",
                "FilePmdMapped:",
            ] {
                if line.starts_with(prefix) {
                    println!("  {line}");
                    break;
                }
            }
        }
    }

    fn corrupt_template_state_same_length(template_dir: &Path) -> usize {
        let state_path = read_meta_artifact_path(template_dir, "state");
        let parent_dir = state_path
            .parent()
            .expect("state_path must have generation dir");
        let dir_perms = std::fs::metadata(parent_dir)
            .expect("stat generation dir")
            .permissions();
        let state_meta = std::fs::metadata(&state_path).expect("stat template state");
        let state_perms = state_meta.permissions();
        let orig_len = usize::try_from(state_meta.len()).expect("state len fits in usize");
        assert!(orig_len > 0, "template state must be non-empty");

        let mut writable_dir = dir_perms.clone();
        writable_dir.set_mode(dir_perms.mode() | 0o700);
        std::fs::set_permissions(parent_dir, writable_dir).expect("chmod generation dir writable");

        let mut writable_state = state_perms.clone();
        writable_state.set_mode(state_perms.mode() | 0o600);
        std::fs::set_permissions(&state_path, writable_state)
            .expect("chmod template state writable");

        // Preserve exact byte length so template validation passes and shim restore
        // fails in the real restore path before falling back to cold boot.
        let corrupted = vec![0xA5u8; orig_len];
        std::fs::write(&state_path, &corrupted).expect("corrupt state file");

        std::fs::set_permissions(&state_path, state_perms).expect("restore template state perms");
        std::fs::set_permissions(parent_dir, dir_perms).expect("restore generation dir perms");
        orig_len
    }

    async fn stop_and_remove(runtime: &BoxliteRuntime, label: &str, bx: LiteBox) {
        bx.stop()
            .await
            .unwrap_or_else(|e| panic!("stop {label} failed: {e}"));
        runtime
            .remove(bx.id().as_str(), true)
            .await
            .unwrap_or_else(|e| panic!("remove {label} failed: {e}"));
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    struct FastCreateStageState {
        cold_start_ms: u128,
        cold_total_ms: u128,
        template_key: String,
        meta_gen_before_reuse: String,
        template_dir: PathBuf,
        root_qcow2_path: PathBuf,
    }

    fn read_stage_state(path: &Path) -> FastCreateStageState {
        let raw = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read stage state {}: {e}", path.display()));
        serde_json::from_str(&raw).expect("parse stage state json")
    }

    fn write_stage_state(path: &Path, state: &FastCreateStageState) {
        let bytes = serde_json::to_vec(state).expect("serialize stage state json");
        std::fs::write(path, bytes)
            .unwrap_or_else(|e| panic!("write stage state {}: {e}", path.display()));
    }

    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm and a boxlite-shim built with native (optional VMM_KERNEL override)"]
    fn app_snapshot_fast_create_e2e() {
        let kernel = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        if let Some(path) = kernel.as_deref() {
            assert!(
                path.is_file(),
                "VMM_KERNEL does not exist or is not a file: {}",
                path.display()
            );
        }
        let enable_custom_kernel = kernel.is_some();
        let kernel_ref = kernel.as_deref();

        let Some(stage) = child_stage() else {
            let home = OwnedTestHome::isolated();
            let fail_home = OwnedTestHome::isolated();
            let state_dir = tempfile::TempDir::new().expect("create stage state dir");
            let state_path = state_dir.path().join("stage_state.json");
            let state_env = state_path.to_string_lossy().into_owned();
            let extra = [(CHILD_STATE_ENV, state_env.as_str())];
            let test_name = "kvm_e2e::app_snapshot_fast_create_e2e";
            let disabled_json = disabled_env_json();
            let warmup_json = default_warmup_env_json(kernel_ref);
            let exit_json = app_snapshot_env_json(
                kernel_ref,
                vec!["sh".into(), "-c".into(), "exit 42".into()],
                30,
            );
            let timeout_json = app_snapshot_env_json(
                kernel_ref,
                vec!["sh".into(), "-c".into(), "sleep 10".into()],
                1,
            );

            run_child_stage(test_name, "stage1-cold", &home.path, None, &extra);
            run_child_stage(
                test_name,
                "stage2-disabled",
                &home.path,
                Some(&disabled_json),
                &extra,
            );
            run_child_stage(
                test_name,
                "stage3a-prewarm",
                &home.path,
                Some(&warmup_json),
                &extra,
            );
            run_child_stage(
                test_name,
                "stage3b-to-9",
                &home.path,
                Some(&warmup_json),
                &extra,
            );
            run_child_stage(
                test_name,
                "stage6a-exit42",
                &fail_home.path,
                Some(&exit_json),
                &extra,
            );
            run_child_stage(
                test_name,
                "stage6b-timeout",
                &fail_home.path,
                Some(&timeout_json),
                &extra,
            );
            return;
        };

        let home = BorrowedHome {
            path: child_home_path(),
        };
        let state_path =
            PathBuf::from(std::env::var_os(CHILD_STATE_ENV).expect("missing stage state path"));

        if stage == "stage1-cold" {
            let cold_runtime = build_runtime(&home, enable_custom_kernel);
            let rt = current_thread_tokio_rt();
            let (cold_start, cold_total) = rt.block_on(async {
                let (warmup, _, _, _, _) = create_and_echo(
                    &cold_runtime,
                    &home,
                    kernel_ref,
                    "app-snap-warmup",
                    "warm-ok",
                )
                .await;
                stop_and_remove(&cold_runtime, "warmup", warmup).await;

                let (cold, cold_create, cold_start, cold_exec, cold_total) =
                    create_and_echo(&cold_runtime, &home, kernel_ref, "app-snap-cold", "cold-ok")
                        .await;
                println!(
                    "[app_snapshot_e2e] STAGE 1 COLD     create={}ms start={}ms exec={}ms total={}ms",
                    cold_create.as_millis(),
                    cold_start.as_millis(),
                    cold_exec.as_millis(),
                    cold_total.as_millis()
                );
                stop_and_remove(&cold_runtime, "cold", cold).await;
                cold_runtime
                    .shutdown(None)
                    .await
                    .expect("shutdown cold runtime");
                (cold_start, cold_total)
            });
            write_stage_state(
                &state_path,
                &FastCreateStageState {
                    cold_start_ms: cold_start.as_millis(),
                    cold_total_ms: cold_total.as_millis(),
                    ..Default::default()
                },
            );
            return;
        }

        if stage == "stage2-disabled" {
            let disabled_runtime = build_runtime(&home, enable_custom_kernel);
            let rt = current_thread_tokio_rt();
            rt.block_on(async {
                let (miss_box, miss_create, miss_start, miss_exec, miss_total) = create_and_echo(
                    &disabled_runtime,
                    &home,
                    kernel_ref,
                    "app-snap-miss-1",
                    "miss-ok",
                )
                .await;
                println!(
                    "[app_snapshot_e2e] STAGE 2 DISABLED create={}ms start={}ms exec={}ms total={}ms",
                    miss_create.as_millis(),
                    miss_start.as_millis(),
                    miss_exec.as_millis(),
                    miss_total.as_millis()
                );
                assert_warmup_marker_absent(&home, &miss_box, "stage-2 disabled").await;
                assert_no_template_dirs(&home, "stage-2 disabled");
                stop_and_remove(&disabled_runtime, "miss-1", miss_box).await;
                assert_no_orphan_boxes(&disabled_runtime, &home, "stage-2 after disabled cleanup")
                    .await;
                disabled_runtime
                    .shutdown(None)
                    .await
                    .expect("shutdown disabled runtime");
            });
            return;
        }

        if stage == "stage3a-prewarm" {
            let initial_runtime = build_runtime(&home, enable_custom_kernel);
            let rt = current_thread_tokio_rt();
            let (item1_key, template_dir, root_qcow2_path, meta_gen_before_reuse) =
                rt.block_on(async {
                    let prep1_begin = Instant::now();
                    trigger_lazy_prewarm(&initial_runtime, kernel_ref, "stage3a").await;
                    let prep1_elapsed = prep1_begin.elapsed();
                    let published1 = assert_app_snapshot_templates(&home, 1);
                    assert_eq!(
                        published1.len(),
                        1,
                        "stage-3 expected 1 published template, got {published1:?}"
                    );
                    let item1 = &published1[0];
                    let template_dir = find_single_template_dir(&home);
                    assert_eq!(
                        item1.template_dir, template_dir,
                        "stage-3 discovered template_dir must match published dir"
                    );
                    let root_qcow2_path = verify_template_artifacts(&home, &template_dir);
                    let meta_gen_before_reuse = read_meta_generation_dir(&template_dir);
                    assert_eq!(item1.generation_dir, meta_gen_before_reuse);
                    let expected_roots = BTreeSet::from([meta_gen_before_reuse.clone()]);
                    assert_eq!(
                        list_roots_entries(&home),
                        expected_roots,
                        "stage-3 after initial prewarm: roots/ must contain exactly [meta.generation_dir]"
                    );
                    let root_dir = home.path.join("app-snapshots");
                    let staging: Vec<String> = std::fs::read_dir(&root_dir)
                        .unwrap_or_else(|e| {
                            panic!(
                                "stage-3 after initial prewarm: read {} failed: {e}",
                                root_dir.display()
                            )
                        })
                        .filter_map(Result::ok)
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name.contains(".tmp."))
                        .collect();
                    assert!(
                        staging.is_empty(),
                        "stage-3 after initial prewarm: expected no .tmp.* staging entries in {}, got {staging:?}",
                        root_dir.display()
                    );
                    assert_no_orphan_boxes(&initial_runtime, &home, "stage-3 after initial prewarm")
                        .await;
                    println!(
                        "[app_snapshot_e2e] STAGE 3 PREWARM  elapsed={}ms key={} gen={}",
                        prep1_elapsed.as_millis(),
                        item1.key,
                        item1.generation_dir
                    );
                    initial_runtime
                        .shutdown(None)
                        .await
                        .expect("shutdown initial prewarm runtime");
                    (
                        item1.key.clone(),
                        template_dir,
                        root_qcow2_path,
                        meta_gen_before_reuse,
                    )
                });
            let mut st = read_stage_state(&state_path);
            st.template_key = item1_key;
            st.template_dir = template_dir;
            st.root_qcow2_path = root_qcow2_path;
            st.meta_gen_before_reuse = meta_gen_before_reuse;
            write_stage_state(&state_path, &st);
            return;
        }

        if stage == "stage6a-exit42" {
            let captured_logs = install_log_capture();
            let exit_log_offset = captured_logs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let exit_rt = build_runtime(&home, enable_custom_kernel);
            let rt = current_thread_tokio_rt();
            rt.block_on(async {
                trigger_lazy_prewarm(&exit_rt, kernel_ref, "stage6a-exit42").await;
                assert_log_matching(
                    &captured_logs,
                    exit_log_offset,
                    "stage-6 exit_code=42",
                    |logs| logs.contains("warmup command failed") && logs.contains("exit_code=42"),
                );
                assert_no_template_dirs(&home, "stage-6 nonzero warmup_cmd");
                assert_no_orphan_boxes(&exit_rt, &home, "stage-6 nonzero warmup_cmd").await;
                println!("[app_snapshot_e2e] STAGE 6 EXIT_42 fail-open verified");
                exit_rt
                    .shutdown(None)
                    .await
                    .expect("shutdown exit-42 runtime");
            });
            return;
        }

        if stage == "stage6b-timeout" {
            let captured_logs = install_log_capture();
            let timeout_log_offset = captured_logs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let timeout_rt = build_runtime(&home, enable_custom_kernel);
            let rt = current_thread_tokio_rt();
            rt.block_on(async {
                trigger_lazy_prewarm(&timeout_rt, kernel_ref, "stage6b-timeout").await;
                assert_log_matching(
                    &captured_logs,
                    timeout_log_offset,
                    "stage-6 warmup timeout",
                    |logs| logs.contains("warmup command timed out after 1s"),
                );
                assert_no_template_dirs(&home, "stage-6 timed-out warmup_cmd");
                assert_no_orphan_boxes(&timeout_rt, &home, "stage-6 timed-out warmup_cmd").await;
                println!("[app_snapshot_e2e] STAGE 6 TIMEOUT fail-open verified");
                timeout_rt
                    .shutdown(None)
                    .await
                    .expect("shutdown timeout runtime");
            });
            return;
        }

        assert_eq!(stage, "stage3b-to-9", "unexpected child stage: {stage}");
        let captured_logs = install_log_capture();
        let st = read_stage_state(&state_path);
        let cold_start = Duration::from_millis(st.cold_start_ms as u64);
        let cold_total = Duration::from_millis(st.cold_total_ms as u64);
        let item1_key = st.template_key;
        let template_dir = st.template_dir;
        let root_qcow2_path = st.root_qcow2_path;
        let meta_gen_before_reuse = st.meta_gen_before_reuse;

        // Start a second new runtime and confirm first create() reuses the existing generation without creating a new one.
        let reuse_log_offset = captured_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let snap_runtime = build_runtime(&home, enable_custom_kernel);
        let rt = current_thread_tokio_rt();
        rt.block_on(async {
            let prep2_begin = Instant::now();
            trigger_lazy_prewarm(&snap_runtime, kernel_ref, "stage3b-reuse").await;
            let prep2_elapsed = prep2_begin.elapsed();
            let expected_key = item1_key.clone();
            assert_log_matching(
                &captured_logs,
                reuse_log_offset,
                "second runtime prewarm reuse",
                |logs| {
                    logs.lines().any(|line| {
                        let lower = line.to_ascii_lowercase();
                        line.contains(&expected_key)
                            && lower.contains("reused")
                            && lower.contains("true")
                    })
                },
            );
            let meta_gen_after_reuse = read_meta_generation_dir(&template_dir);
            assert_eq!(
                meta_gen_after_reuse, meta_gen_before_reuse,
                "stage-3 second runtime must reuse the exact first generation_dir"
            );
            let expected_roots = BTreeSet::from([meta_gen_after_reuse.clone()]);
            assert_eq!(
                list_roots_entries(&home),
                expected_roots,
                "stage-3 after second runtime reuse: roots/ must contain exactly [meta.generation_dir]"
            );
            let root_dir = home.path.join("app-snapshots");
            let staging: Vec<String> = std::fs::read_dir(&root_dir)
                .unwrap_or_else(|e| {
                    panic!(
                        "stage-3 after second runtime reuse: read {} failed: {e}",
                        root_dir.display()
                    )
                })
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp."))
                .collect();
            assert!(
                staging.is_empty(),
                "stage-3 after second runtime reuse: expected no .tmp.* staging entries in {}, got {staging:?}",
                root_dir.display()
            );
            assert_no_orphan_boxes(&snap_runtime, &home, "stage-3 after second runtime reuse")
                .await;
            println!(
                "[app_snapshot_e2e] STAGE 3 REUSE    elapsed={}ms key={} gen={}",
                prep2_elapsed.as_millis(),
                item1_key,
                meta_gen_after_reuse
            );

        // Stage 4: Matching box hit fast restore, persisted warmup state, MAP_PRIVATE/no-THP, isolation, restart.
        let (box2, hit2_create, hit2_start, hit2_exec, hit2_total) = create_and_echo(
            &snap_runtime,
            &home,
            kernel_ref,
            "app-snap-hit-2",
            "hit2-ok",
        )
        .await;
        assert_warmup_marker_value(&home, &box2, "stage-4 hit-2").await;
        let (box3, hit3_create, hit3_start, hit3_exec, hit3_total) = create_and_echo(
            &snap_runtime,
            &home,
            kernel_ref,
            "app-snap-hit-3",
            "hit3-ok",
        )
        .await;
        assert_warmup_marker_value(&home, &box3, "stage-4 hit-3").await;
        println!(
            "[app_snapshot_e2e] STAGE 4 HIT-2    create={}ms start={}ms exec={}ms total={}ms",
            hit2_create.as_millis(),
            hit2_start.as_millis(),
            hit2_exec.as_millis(),
            hit2_total.as_millis()
        );
        println!(
            "[app_snapshot_e2e] STAGE 4 HIT-3    create={}ms start={}ms exec={}ms total={}ms",
            hit3_create.as_millis(),
            hit3_start.as_millis(),
            hit3_exec.as_millis(),
            hit3_total.as_millis()
        );
        println!(
            "[app_snapshot_e2e] TIMING SUMMARY cold_start={}ms cold_total={}ms hit2_start={}ms hit2_total={}ms hit3_start={}ms hit3_total={}ms",
            cold_start.as_millis(),
            cold_total.as_millis(),
            hit2_start.as_millis(),
            hit2_total.as_millis(),
            hit3_start.as_millis(),
            hit3_total.as_millis()
        );
        for (label, bx) in [("hit-2", &box2), ("hit-3", &box3)] {
            let log_dir = home.path.join("boxes").join(bx.id().as_str()).join("logs");
            if let Ok(entries) = std::fs::read_dir(&log_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("boxlite-shim.log")
                        && let Ok(text) = std::fs::read_to_string(entry.path())
                    {
                        println!(
                            "[app_snapshot_e2e] {label} {} ({} bytes):",
                            name.to_string_lossy(),
                            text.len()
                        );
                        for line in text.lines().take(25) {
                            println!("  {line}");
                        }
                    }
                }
            }
        }

        verify_private_no_thp_and_print_smaps(&home, box2.id().as_str(), "hit-2", &template_dir);
        verify_private_no_thp_and_print_smaps(&home, box3.id().as_str(), "hit-3", &template_dir);

        shell_output(
            &home,
            &box2,
            "printf 'box2-tmp' > /tmp/iso-check && printf 'box2-disk' > /var/tmp/iso-check && sync",
        )
        .await;
        shell_output(
            &home,
            &box3,
            "printf 'box3-tmp' > /tmp/iso-check && printf 'box3-disk' > /var/tmp/iso-check && sync",
        )
        .await;
        assert_eq!(
            shell_output(&home, &box2, "cat /tmp/iso-check").await,
            "box2-tmp"
        );
        assert_eq!(
            shell_output(&home, &box2, "cat /var/tmp/iso-check").await,
            "box2-disk"
        );
        assert_eq!(
            shell_output(&home, &box3, "cat /tmp/iso-check").await,
            "box3-tmp"
        );
        assert_eq!(
            shell_output(&home, &box3, "cat /var/tmp/iso-check").await,
            "box3-disk"
        );
        println!(
            "[app_snapshot_e2e] STAGE 4 ISOLATION ok (box2 and box3 /tmp and /var/tmp disjoint)"
        );

        let box2_id = box2.id().as_str().to_string();
        box2.stop().await.expect("stop box2");
        drop(box2);
        let box2_restarted = snap_runtime
            .get(&box2_id)
            .await
            .expect("get box2 after stop")
            .expect("box2 must still exist after stop");
        assert_eq!(
            box2_restarted
                .info()
                .await
                .expect("box2 info after stop")
                .status,
            BoxStatus::Stopped
        );
        box2_restarted.start().await.expect("restart box2");
        assert_eq!(
            box2_restarted
                .info()
                .await
                .expect("box2 info after restart")
                .status,
            BoxStatus::Running
        );
        assert_eq!(
            shell_output(&home, &box2_restarted, "cat /var/tmp/iso-check").await,
            "box2-disk"
        );
        assert_warmup_marker_value(&home, &box2_restarted, "stage-4 hit-2 after restart").await;
        println!("[app_snapshot_e2e] STAGE 4 RESTART ok");

        stop_and_remove(&snap_runtime, "hit-2", box2_restarted).await;
        stop_and_remove(&snap_runtime, "hit-3", box3).await;

        // Stage 5: Container-level overrides must miss the prepared snapshot and cold-boot.
        let mut user_override_opts = native_box_opts(kernel_ref);
        user_override_opts.user = Some("root".into());
        let (user_box, uo_create, uo_start, uo_exec, uo_total) = create_and_echo_with_opts(
            &snap_runtime,
            &home,
            user_override_opts,
            "app-snap-override-user",
            "override-user-ok",
        )
        .await;
        assert_warmup_marker_absent(&home, &user_box, "stage-5 user override").await;
        println!(
            "[app_snapshot_e2e] STAGE 5 USER_OVR create={}ms start={}ms exec={}ms total={}ms",
            uo_create.as_millis(),
            uo_start.as_millis(),
            uo_exec.as_millis(),
            uo_total.as_millis()
        );
        stop_and_remove(&snap_runtime, "override-user", user_box).await;

        let mut wd_override_opts = native_box_opts(kernel_ref);
        wd_override_opts.working_dir = Some("/var/tmp".into());
        let (wd_box, wd_create, wd_start, wd_exec, wd_total) = create_and_echo_with_opts(
            &snap_runtime,
            &home,
            wd_override_opts,
            "app-snap-override-wd",
            "override-wd-ok",
        )
        .await;
        assert_warmup_marker_absent(&home, &wd_box, "stage-5 working_dir override").await;
        println!(
            "[app_snapshot_e2e] STAGE 5 WD_OVR   create={}ms start={}ms exec={}ms total={}ms",
            wd_create.as_millis(),
            wd_start.as_millis(),
            wd_exec.as_millis(),
            wd_total.as_millis()
        );
        stop_and_remove(&snap_runtime, "override-wd", wd_box).await;

        // Stage 7: Post-restore dynamic volumes (RO/RW dir + RO/RW single file),
        // dynamic env injection, and relaxed inbound_network hit the 0-vol/0-env
        // template under KVM + Jailer.
        let vol_root = home.path.join("e2e-vols");
        let ro_dir = vol_root.join("agents");
        let rw_dir = vol_root.join("workspace");
        let ro_file = vol_root.join("readonly.conf");
        let rw_file = vol_root.join("writable.conf");
        std::fs::create_dir_all(&ro_dir).expect("create ro_dir");
        std::fs::create_dir_all(&rw_dir).expect("create rw_dir");
        std::fs::write(ro_dir.join("agent.txt"), "agent-ro-v1").expect("seed ro_dir");
        std::fs::write(rw_dir.join("host.txt"), "host-rw-v1").expect("seed rw_dir");
        std::fs::write(&ro_file, "ro-file-v1").expect("seed ro_file");
        std::fs::write(&rw_file, "rw-file-v1").expect("seed rw_file");

        let mut post_restore_opts = native_box_opts(kernel_ref);
        post_restore_opts.advanced.security.jailer_enabled = true;
        post_restore_opts.inbound_network = NetworkSpec::Enabled { allow_net: vec![] };
        post_restore_opts.volumes = vec![
            VolumeSpec {
                host_path: ro_dir.to_string_lossy().into_owned(),
                guest_path: "/opt/boxlite/agents".into(),
                read_only: true,
                ..Default::default()
            },
            VolumeSpec {
                host_path: rw_dir.to_string_lossy().into_owned(),
                guest_path: "/workspace".into(),
                read_only: false,
                ..Default::default()
            },
            VolumeSpec {
                host_path: ro_file.to_string_lossy().into_owned(),
                guest_path: "/etc/boxlite-ro.conf".into(),
                read_only: true,
                ..Default::default()
            },
            VolumeSpec {
                host_path: rw_file.to_string_lossy().into_owned(),
                guest_path: "/etc/boxlite-rw.conf".into(),
                read_only: false,
                ..Default::default()
            },
        ];
        post_restore_opts.env = vec![
            ("BOXLITE_BOX_ID".into(), "e2e-box-42".into()),
            ("BOXLITE_ORGANIZATION_ID".into(), "org-77".into()),
            ("BOXLITE_REGION_ID".into(), "us-west-2".into()),
        ];
        let (pr_box, pr_create, pr_start, pr_exec, pr_total) = create_and_echo_with_opts(
            &snap_runtime,
            &home,
            post_restore_opts,
            "app-snap-post-restore",
            "post-restore-ok",
        )
        .await;
        assert_warmup_marker_value(&home, &pr_box, "stage-7 post-restore hit").await;
        verify_private_no_thp_and_print_smaps(
            &home,
            pr_box.id().as_str(),
            "post-restore",
            &template_dir,
        );

        // 1. RO directory volume: readable, write fails with read-only error.
        assert_eq!(
            shell_output(&home, &pr_box, "cat /opt/boxlite/agents/agent.txt").await,
            "agent-ro-v1"
        );
        let ro_dir_write = shell_output(
        &home,
        &pr_box,
        "if touch /opt/boxlite/agents/nope 2>/dev/null; then printf 'wrote'; else printf 'ro-blocked'; fi",
    )
    .await;
        assert_eq!(
            ro_dir_write, "ro-blocked",
            "RO dir volume must reject writes"
        );
        assert!(!ro_dir.join("nope").exists());

        // 2. RW directory volume: readable and writable, persisted on host.
        assert_eq!(
            shell_output(&home, &pr_box, "cat /workspace/host.txt").await,
            "host-rw-v1"
        );
        shell_output(
            &home,
            &pr_box,
            "printf 'guest-rw-ok' > /workspace/from-guest.txt && sync",
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(rw_dir.join("from-guest.txt")).expect("read host rw_dir file"),
            "guest-rw-ok"
        );

        // 3. Single-file volumes (RO + RW): readable; RO rejects writes; RW writes back to host.
        assert_eq!(
            shell_output(&home, &pr_box, "cat /etc/boxlite-ro.conf").await,
            "ro-file-v1"
        );
        let ro_file_write = shell_output(
        &home,
        &pr_box,
        "if sh -c \"printf 'bad' > /etc/boxlite-ro.conf\" 2>/dev/null; then printf 'wrote'; else printf 'ro-blocked'; fi",
    )
    .await;
        assert_eq!(
            ro_file_write, "ro-blocked",
            "RO single-file volume must reject writes"
        );
        assert_eq!(
            std::fs::read_to_string(&ro_file).expect("read host ro_file"),
            "ro-file-v1"
        );

        assert_eq!(
            shell_output(&home, &pr_box, "cat /etc/boxlite-rw.conf").await,
            "rw-file-v1"
        );
        shell_output(
            &home,
            &pr_box,
            "printf 'rw-file-from-guest' > /etc/boxlite-rw.conf && sync",
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(&rw_file).expect("read host rw_file"),
            "rw-file-from-guest"
        );

        // 4. Dynamic env injection preserves untouched image default PATH (not synthesized HOME).
        let env_check = shell_output(
        &home,
        &pr_box,
        "printf '%s|%s|%s|%s' \"$BOXLITE_BOX_ID\" \"$BOXLITE_ORGANIZATION_ID\" \"$BOXLITE_REGION_ID\" \"$PATH\"",
    )
    .await;
        let parts: Vec<&str> = env_check.split('|').collect();
        assert_eq!(parts.len(), 4, "unexpected env check output: {env_check:?}");
        assert_eq!(parts[0], "e2e-box-42");
        assert_eq!(parts[1], "org-77");
        assert_eq!(parts[2], "us-west-2");
        assert_eq!(
            parts[3], "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "untouched image default PATH must be preserved after PostRestore merge"
        );
        println!(
            "[app_snapshot_e2e] STAGE 7 POST_RESTORE ok (jailed + inbound + ro/rw dir + ro/rw file + env) create={}ms start={}ms exec={}ms total={}ms",
            pr_create.as_millis(),
            pr_start.as_millis(),
            pr_exec.as_millis(),
            pr_total.as_millis()
        );
        stop_and_remove(&snap_runtime, "post-restore", pr_box).await;

        // 4b. Overriding image default PATH on another restored box hits the same
        // 0-vol/0-env template and applies the custom prefix.
        let mut path_override_opts = native_box_opts(kernel_ref);
        path_override_opts.advanced.security.jailer_enabled = true;
        path_override_opts.env = vec![
            ("BOXLITE_BOX_ID".into(), "e2e-box-43".into()),
            (
                "PATH".into(),
                "/opt/custom/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
                    .into(),
            ),
        ];
        let (po_box, po_create, po_start, po_exec, po_total) = create_and_echo_with_opts(
            &snap_runtime,
            &home,
            path_override_opts,
            "app-snap-post-restore-path-override",
            "path-override-ok",
        )
        .await;
        assert_warmup_marker_value(&home, &po_box, "stage-7b post-restore path override").await;
        let po_env = shell_output(
            &home,
            &po_box,
            "printf '%s|%s' \"$BOXLITE_BOX_ID\" \"$PATH\"",
        )
        .await;
        let po_parts: Vec<&str> = po_env.split('|').collect();
        assert_eq!(
            po_parts.len(),
            2,
            "unexpected path override env: {po_env:?}"
        );
        assert_eq!(po_parts[0], "e2e-box-43");
        assert!(
            po_parts[1].starts_with("/opt/custom/bin:"),
            "overridden PATH must start with custom prefix, got {:?}",
            po_parts[1]
        );
        println!(
            "[app_snapshot_e2e] STAGE 7B PATH_OVERRIDE ok create={}ms start={}ms exec={}ms total={}ms",
            po_create.as_millis(),
            po_start.as_millis(),
            po_exec.as_millis(),
            po_total.as_millis()
        );
        stop_and_remove(&snap_runtime, "post-restore-path-override", po_box).await;

        // Stage 8A: Read-only volume PostRestore failure (template has symlink at
        // destination; O_NOFOLLOW rejects it) cleanly stops the restored VM and
        // falls back to cold boot because no host mount is writable.
        let fb_vol_dir = vol_root.join("post-restore-fb");
        std::fs::create_dir_all(&fb_vol_dir).expect("create fb_vol_dir");
        std::fs::write(fb_vol_dir.join("ro.txt"), "ro-fb-ok").expect("write ro fixture");
        let mut pr_fail_opts = native_box_opts(kernel_ref);
        pr_fail_opts.volumes = vec![VolumeSpec {
            host_path: fb_vol_dir.to_string_lossy().into_owned(),
            guest_path: POST_RESTORE_FAIL_SYMLINK.into(),
            read_only: true,
            ..Default::default()
        }];
        let pr_fail_log_offset = captured_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let (pr_fb_box, prfb_create, prfb_start, prfb_exec, prfb_total) =
            create_and_echo_with_opts(
                &snap_runtime,
                &home,
                pr_fail_opts,
                "app-snap-post-restore-fallback",
                "pr-fallback-ok",
            )
            .await;
        assert_warmup_marker_absent(&home, &pr_fb_box, "stage-8a post-restore fallback").await;
        let ro_out = shell_output(
            &home,
            &pr_fb_box,
            &format!("cat {POST_RESTORE_FAIL_SYMLINK}/ro.txt"),
        )
        .await;
        assert_eq!(ro_out, "ro-fb-ok");
        let pr_fail_logs = {
            let bytes = captured_logs.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&bytes[pr_fail_log_offset..]).into_owned()
        };
        let pr_fb_id = pr_fb_box.id().as_str();
        assert!(
            pr_fail_logs.contains(
                "Container.PostRestore failed; stopping restored VM for cold-boot fallback"
            ),
            "expected PostRestore failure log for box {pr_fb_id}:\n{pr_fail_logs}"
        );
        assert!(
            pr_fail_logs.contains("App-level snapshot restore failed; falling back to cold boot"),
            "expected cold-boot fallback log for box {pr_fb_id}:\n{pr_fail_logs}"
        );
        println!(
            "[app_snapshot_e2e] STAGE 8A POST_RESTORE_RO_FALLBACK ok create={}ms start={}ms exec={}ms total={}ms",
            prfb_create.as_millis(),
            prfb_start.as_millis(),
            prfb_exec.as_millis(),
            prfb_total.as_millis()
        );
        stop_and_remove(&snap_runtime, "post-restore-fallback", pr_fb_box).await;

        // Stage 8B: Writable volume PostRestore failure must fail closed after
        // stopping the restored VM and must NOT fall back to cold boot.
        let rw_fail_vol_dir = vol_root.join("post-restore-rw-fail");
        std::fs::create_dir_all(&rw_fail_vol_dir).expect("create rw_fail_vol_dir");
        let mut pr_rw_fail_opts = native_box_opts(kernel_ref);
        pr_rw_fail_opts.volumes = vec![VolumeSpec {
            host_path: rw_fail_vol_dir.to_string_lossy().into_owned(),
            guest_path: POST_RESTORE_FAIL_SYMLINK.into(),
            read_only: false,
            ..Default::default()
        }];
        let pr_rw_log_offset = captured_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let pr_rw_box = snap_runtime
            .create(
                pr_rw_fail_opts,
                Some("app-snap-post-restore-rw-fail".to_string()),
            )
            .await
            .expect("create stage-8b writable post-restore fail box");
        let pr_rw_id = pr_rw_box.id().as_str().to_owned();
        let pr_rw_err = pr_rw_box
            .start()
            .await
            .expect_err("writable PostRestore failure must fail closed without cold-boot fallback");
        let pr_rw_logs = {
            let bytes = captured_logs.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&bytes[pr_rw_log_offset..]).into_owned()
        };
        assert!(
        pr_rw_logs.contains(
            "App snapshot Container.PostRestore failed with writable host mounts; stopping restored VM without cold-boot fallback"
        ),
        "expected writable PostRestore fail-closed log for box {pr_rw_id} (err={pr_rw_err}):\n{pr_rw_logs}"
    );
        assert!(
        pr_rw_logs.contains(
            "App-level snapshot PostRestore failed with writable host mounts; aborting without cold-boot fallback"
        ),
        "expected no-fallback abort log for box {pr_rw_id} (err={pr_rw_err}):\n{pr_rw_logs}"
    );
        assert!(
            !pr_rw_logs.contains("App-level snapshot restore failed; falling back to cold boot"),
            "writable PostRestore failure must NOT trigger cold-boot fallback for box {pr_rw_id}:\n{pr_rw_logs}"
        );
        let pr_rw_box_dir = home.path.join("boxes").join(&pr_rw_id);
        let pr_rw_disk = pr_rw_box_dir.join("disks").join("disk.qcow2");
        let pr_rw_pid = pr_rw_box_dir.join("shim.pid");
        assert!(
            !pr_rw_disk.exists(),
            "failed writable PostRestore must remove COW disk {} before remove()",
            pr_rw_disk.display()
        );
        assert!(
            !pr_rw_pid.exists(),
            "failed writable PostRestore must remove shim.pid {} before remove()",
            pr_rw_pid.display()
        );
        println!("[app_snapshot_e2e] STAGE 8B POST_RESTORE_RW_FAIL_CLOSED ok err={pr_rw_err}");
        snap_runtime
            .remove(&pr_rw_id, true)
            .await
            .unwrap_or_else(|e| panic!("remove post-restore-rw-fail failed: {e}"));

        // Stage 9: Same-length corrupted `state` triggers transparent cold-boot fallback and preserves roots/.
        let template_key = template_dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("template dir name must be valid UTF-8")
            .to_owned();
        let corrupted_len = corrupt_template_state_same_length(&template_dir);
        let log_offset = captured_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let (fallback, fb_create, fb_start, fb_exec, fb_total) = create_and_echo(
            &snap_runtime,
            &home,
            kernel_ref,
            "app-snap-fallback",
            "fallback-ok",
        )
        .await;
        assert_warmup_marker_absent(&home, &fallback, "stage-9 corrupted-template fallback").await;
        println!(
            "[app_snapshot_e2e] STAGE 9 FALLBACK (same-length corrupted state={}B) create={}ms start={}ms exec={}ms total={}ms",
            corrupted_len,
            fb_create.as_millis(),
            fb_start.as_millis(),
            fb_exec.as_millis(),
            fb_total.as_millis()
        );
        assert!(
            root_qcow2_path.is_file(),
            "old generation root disk {} must remain after same-length corrupt fallback",
            root_qcow2_path.display()
        );
        println!(
            "[app_snapshot_e2e] STAGE 9 ROOTS PRESERVED ok ({})",
            root_qcow2_path.display()
        );

        let fallback_id = fallback.id().as_str();
        let fallback_host_logs = {
            let bytes = captured_logs.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&bytes[log_offset..]).into_owned()
        };
        let shim_stderr_path = home
            .path
            .join("boxes")
            .join(fallback_id)
            .join("shim.stderr");
        let shim_stderr = std::fs::read_to_string(&shim_stderr_path).unwrap_or_default();
        let fallback_line = fallback_host_logs
            .lines()
            .find(|line| {
                line.contains(fallback_id)
                    && line.contains("App-level snapshot restore failed; falling back to cold boot")
            })
            .unwrap_or_else(|| {
                panic!(
                    "expected restore-failure cold-boot fallback log for box {fallback_id} \
                 (template {template_key}); host logs:\n{fallback_host_logs}\n\
                 shim.stderr ({}):\n{shim_stderr}",
                    shim_stderr_path.display()
                )
            });
        assert!(
            fallback_line.contains(&format!("key={template_key}")),
            "fallback log line must reference corrupted template key {template_key}: {fallback_line}"
        );
        assert!(
            fallback_line.contains("error="),
            "fallback log line must include restore error cause: {fallback_line}"
        );
        let crash_header = format!("Box crash details:\nBox {fallback_id} failed to start");
        let crash_start = fallback_host_logs.find(&crash_header).unwrap_or_else(|| {
            panic!(
                "expected crash report for box {fallback_id} after corrupted state restore; \
             host logs:\n{fallback_host_logs}\n\
             shim.stderr ({}):\n{shim_stderr}",
                shim_stderr_path.display()
            )
        });
        let crash_report = &fallback_host_logs[crash_start..];
        let crash_block = crash_report
            .find("\nDebug files:")
            .map_or(crash_report, |end| &crash_report[..end]);
        assert!(
            crash_block.contains("unknown snapshot magic or version"),
            "expected crash report for box {fallback_id} to contain VMM snapshot header error \
         ('unknown snapshot magic or version'), got:\n{crash_block}"
        );
        println!("[app_snapshot_e2e] STAGE 9 FALLBACK_LOG_VERIFIED: {fallback_line}");

        stop_and_remove(&snap_runtime, "fallback", fallback).await;
        snap_runtime
            .shutdown(None)
            .await
            .expect("shutdown snap runtime");
        });
    }

    fn host_nested_kvm_enabled() -> bool {
        [
            "/sys/module/kvm_intel/parameters/nested",
            "/sys/module/kvm_amd/parameters/nested",
        ]
        .iter()
        .any(|path| {
            std::fs::read_to_string(path)
                .map(|value| matches!(value.trim(), "Y" | "1"))
                .unwrap_or(false)
        })
    }

    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm, nested=1/Y, cgroup v2, user namespaces, and a boxlite-shim built with native"]
    fn app_snapshot_nested_virtualization_e2e() {
        assert!(
            host_nested_kvm_enabled(),
            "host must enable nested KVM (/sys/module/kvm_intel/parameters/nested or kvm_amd = Y/1)"
        );

        let kernel_path = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        let kernel_ref = kernel_path.as_deref();
        let nested_marker = "nested-warmed-v1";
        if child_stage().as_deref() != Some("nested") {
            let home = OwnedTestHome::isolated();
            let nested_json = serialize_env_config(&EnvAppSnapshotConfig {
                enabled: true,
                dir: None,
                kernel: kernel_ref.map(Path::to_path_buf),
                security_enabled: false,
                profiles: vec![EnvAppSnapshotProfile {
                    image: TEST_IMAGE.to_string(),
                    cpus: TEST_CPUS,
                    memory_mib: TEST_MEMORY_MIB,
                    disk_size_gb: None,
                    max_cpus: None,
                    boot_memory_limit_mib: None,
                    network_enabled: false,
                    nested_virtualization: true,
                    warmup_cmd: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        format!("printf '{nested_marker}' > {WARMUP_MARKER_PATH} && sync"),
                    ]),
                    warmup_timeout_secs: 30,
                }],
            });
            run_child_stage(
                "kvm_e2e::app_snapshot_nested_virtualization_e2e",
                "nested",
                &home.path,
                Some(&nested_json),
                &[],
            );
            return;
        }
        let home = BorrowedHome {
            path: child_home_path(),
        };

        let mut builder = RuntimeBuilder::new(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: common::test_registries(),
            ..Default::default()
        })
        .enable(ExperimentalFeature::NestedVirtualization);
        if kernel_ref.is_some() {
            builder = builder.enable(ExperimentalFeature::CustomKernel);
        }
        let runtime = builder.build().expect("create nested native runtime");
        current_thread_tokio_rt().block_on(async {
            trigger_lazy_prewarm(&runtime, kernel_ref, "nested").await;
            let published = assert_app_snapshot_templates(&home, 1);
            assert_eq!(published.len(), 1);
            let template_dir = find_single_template_dir(&home);
            assert_eq!(published[0].template_dir, template_dir);
            verify_template_artifacts(&home, &template_dir);

        // Warm hit with nested_virtualization=true, jailer enabled, and PostRestore env.
        let mut nested_opts = native_box_opts(kernel_ref);
        boxlite::experimental::nested_virtualization::configure(&mut nested_opts);
        nested_opts.advanced.security.jailer_enabled = true;
        nested_opts.env = vec![("NESTED_POST_RESTORE".into(), "ok".into())];
        let (nested_box, n_create, n_start, n_exec, n_total) = create_and_echo_with_opts(
            &runtime,
            &home,
            nested_opts,
            "app-snap-nested-hit",
            "nested-hit-ok",
        )
        .await;

        let marker = shell_output(&home, &nested_box, &format!("cat {WARMUP_MARKER_PATH}")).await;
        assert_eq!(marker, nested_marker, "nested box must hit nested template");

        let pr_env = shell_output(&home, &nested_box, "printf '%s' \"$NESTED_POST_RESTORE\"").await;
        assert_eq!(pr_env, "ok", "PostRestore env must apply on nested restore");

        let cpu_flags = shell_output(
            &home,
            &nested_box,
            "grep -m1 -oE '\\b(vmx|svm)\\b' /proc/cpuinfo",
        )
        .await;
        assert!(
            matches!(cpu_flags.trim(), "vmx" | "svm"),
            "expected vmx or svm in restored guest /proc/cpuinfo, got {cpu_flags:?}"
        );
        let kvm_node = shell_output(&home, &nested_box, "test -c /dev/kvm && printf 'ok'").await;
        assert_eq!(kvm_node, "ok", "restored nested guest must expose /dev/kvm");

        verify_private_no_thp_and_print_smaps(
            &home,
            nested_box.id().as_str(),
            "nested-hit",
            &template_dir,
        );
        println!(
            "[app_snapshot_e2e] NESTED WARM HIT ok flag={} create={}ms start={}ms exec={}ms total={}ms",
            cpu_flags.trim(),
            n_create.as_millis(),
            n_start.as_millis(),
            n_exec.as_millis(),
            n_total.as_millis()
        );
        stop_and_remove(&runtime, "nested-hit", nested_box).await;

        // Isolation: identical box with nested_virtualization=false must NOT hit the nested template.
        let mut non_nested_opts = native_box_opts(kernel_ref);
        non_nested_opts.advanced.security.jailer_enabled = true;
        let (plain_box, _, _, _, _) = create_and_echo_with_opts(
            &runtime,
            &home,
            non_nested_opts,
            "app-snap-nested-isolated",
            "plain-ok",
        )
        .await;
        assert_warmup_marker_absent(&home, &plain_box, "non-nested isolation check").await;
        let plain_kvm = shell_output(
            &home,
            &plain_box,
            "if [ -e /dev/kvm ]; then printf 'present'; else printf 'absent'; fi",
        )
        .await;
        assert_eq!(
            plain_kvm, "absent",
            "non-nested box must not inherit /dev/kvm from nested template"
        );
        stop_and_remove(&runtime, "nested-isolated", plain_box).await;

        runtime
            .shutdown(None)
            .await
            .expect("shutdown nested runtime");
        });
    }

    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm, cgroup v2, user namespaces, and a boxlite-shim built with native (optional VMM_KERNEL override)"]
    fn app_snapshot_restore_full_checkpoint_export_e2e() {
        let kernel = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        if let Some(path) = kernel.as_deref() {
            assert!(
                path.is_file(),
                "VMM_KERNEL does not exist or is not a file: {}",
                path.display()
            );
        }
        let enable_custom_kernel = kernel.is_some();
        let kernel_ref = kernel.as_deref();

        if child_stage().as_deref() != Some("ckpt-export") {
            let home = OwnedTestHome::isolated();
            let warmup_json = default_warmup_env_json(kernel_ref);
            run_child_stage(
                "kvm_e2e::app_snapshot_restore_full_checkpoint_export_e2e",
                "ckpt-export",
                &home.path,
                Some(&warmup_json),
                &[],
            );
            return;
        }
        let home = BorrowedHome {
            path: child_home_path(),
        };
        let runtime = build_runtime(&home, enable_custom_kernel);
        current_thread_tokio_rt().block_on(async {
            trigger_lazy_prewarm(&runtime, kernel_ref, "ckpt-export").await;
            let published = assert_app_snapshot_templates(&home, 1);
            assert_eq!(published.len(), 1);
            let template_dir = find_single_template_dir(&home);
            assert_eq!(published[0].template_dir, template_dir);
            verify_template_artifacts(&home, &template_dir);

        // 2. Hit the template with jailer enabled and establish disk + /dev/shm + live process state.
        let mut box_a_opts = native_box_opts(kernel_ref);
        box_a_opts.advanced.security.jailer_enabled = true;
        let box_a = runtime
            .create(box_a_opts, Some("app-snap-ckpt-src".to_string()))
            .await
            .expect("create box A");
        if let Err(err) = box_a.start().await {
            panic!(
                "start box A failed: {err}\nconsole:\n{}",
                read_console_tail(&home, box_a.id().as_str())
            );
        }
        assert_eq!(
            box_a.info().await.expect("box A info").status,
            BoxStatus::Running
        );
        assert_warmup_marker_value(&home, &box_a, "app-snap-ckpt-src").await;

        const DISK_SENTINEL_PATH: &str = "/var/tmp/app_snap_ckpt_disk";
        const DISK_SENTINEL_VALUE: &str = "app-snap-disk-v1";
        const RAM_SENTINEL_PATH: &str = "/dev/shm/app_snap_ckpt_ram";
        const RAM_SENTINEL_VALUE: &str = "app-snap-ram-v1";
        const PID_FILE: &str = "/tmp/app_snap_ckpt_pid";
        const TICK_FILE: &str = "/tmp/app_snap_ckpt_tick";

        assert_eq!(
            shell_output(
                &home,
                &box_a,
                "awk '$2 == \"/dev/shm\" { print $3 }' /proc/mounts"
            )
            .await
            .trim(),
            "tmpfs"
        );

        shell_output(
        &home,
        &box_a,
        &format!(
            "printf '%s' '{DISK_SENTINEL_VALUE}' > {DISK_SENTINEL_PATH} && sync && \
             printf '%s' '{RAM_SENTINEL_VALUE}' > {RAM_SENTINEL_PATH} && \
             sh -c 'echo $$ > {PID_FILE}; i=0; while true; do i=$((i+1)); echo \"$i\" > {TICK_FILE}.tmp && mv {TICK_FILE}.tmp {TICK_FILE}; sleep 0.2; done' \
             </dev/null >/dev/null 2>&1 &"
        ),
    )
    .await;

        let snapshot_state = shell_output(
            &home,
            &box_a,
            &format!(
                "i=0; while [ \"$i\" -lt 50 ]; do \
               if [ -s {PID_FILE} ] && [ -s {TICK_FILE} ]; then \
                 pid=$(cat {PID_FILE}); tick=$(cat {TICK_FILE}); \
                 if [ -d \"/proc/$pid\" ] && [ \"$tick\" -ge 2 ]; then \
                   printf '%s %s' \"$pid\" \"$tick\"; exit 0; \
                 fi; \
               fi; \
               i=$((i+1)); sleep 0.1; \
             done; \
             exit 1"
            ),
        )
        .await;
        let mut parts = snapshot_state.split_whitespace();
        let src_pid: u64 = parts
            .next()
            .expect("source pid")
            .parse()
            .expect("parse source pid");
        let tick_before_export: u64 = parts
            .next()
            .expect("source tick")
            .parse()
            .expect("parse source tick");
        assert!(tick_before_export >= 2);

        // 3. Export a full memory checkpoint from the app-template-restored Box A.
        let export_dir = tempfile::TempDir::new_in("/tmp").expect("create export dir");
        let archive = box_a
            .export(ExportOptions::full(), export_dir.path())
            .await
            .expect("export full checkpoint from app-template-restored box");
        assert!(archive.path().is_file(), "exported archive must exist");
        assert_eq!(
            box_a.info().await.expect("box A info after export").status,
            BoxStatus::Running
        );

        // 4. Stop/remove Box A and delete the entire template_root to prove archive independence.
        stop_and_remove(&runtime, "app-snap-ckpt-src", box_a).await;
        let template_root = home.path.join("app-snapshots");
        std::fs::remove_dir_all(&template_root).expect("remove entire template_root");
        assert!(!template_root.exists(), "template_root must be deleted");

        // 5. Import and restore Box B from the exported archive and verify disk, /dev/shm, live pid, and exec.
        let box_b = runtime
            .import_box(archive, Some("app-snap-ckpt-restored".to_string()))
            .await
            .expect("import full checkpoint archive");
        if let Err(err) = box_b.start().await {
            panic!(
                "start box B failed: {err}\nconsole:\n{}",
                read_console_tail(&home, box_b.id().as_str())
            );
        }
        assert_eq!(
            box_b.info().await.expect("box B info").status,
            BoxStatus::Running
        );

        assert_warmup_marker_value(&home, &box_b, "app-snap-ckpt-restored").await;
        assert_eq!(
            shell_output(&home, &box_b, &format!("cat {DISK_SENTINEL_PATH}")).await,
            DISK_SENTINEL_VALUE
        );
        assert_eq!(
            shell_output(
                &home,
                &box_b,
                "awk '$2 == \"/dev/shm\" { print $3 }' /proc/mounts"
            )
            .await
            .trim(),
            "tmpfs"
        );
        assert_eq!(
            shell_output(&home, &box_b, &format!("cat {RAM_SENTINEL_PATH}")).await,
            RAM_SENTINEL_VALUE
        );
        let restored_pid: u64 = shell_output(&home, &box_b, &format!("cat {PID_FILE}"))
            .await
            .trim()
            .parse()
            .expect("parse restored pid");
        assert_eq!(restored_pid, src_pid);
        assert_eq!(
            shell_output(
                &home,
                &box_b,
                &format!(
                    "kill -0 {restored_pid} && [ -d \"/proc/{restored_pid}\" ] && printf alive"
                )
            )
            .await,
            "alive"
        );

        let tick_base: u64 = shell_output(&home, &box_b, &format!("cat {TICK_FILE}"))
            .await
            .trim()
            .parse()
            .expect("parse restored tick baseline");
        assert!(tick_base >= tick_before_export);
        let tick_after: u64 = shell_output(
            &home,
            &box_b,
            &format!(
                "i=0; while [ \"$i\" -lt 50 ]; do \
               tick=$(cat {TICK_FILE}); \
               if [ \"$tick\" -gt {tick_base} ]; then \
                 printf '%s' \"$tick\"; exit 0; \
               fi; \
               i=$((i+1)); sleep 0.1; \
             done; \
             exit 1"
            ),
        )
        .await
        .trim()
        .parse()
        .expect("parse advancing restored tick");
        assert!(tick_after > tick_base);

        assert_eq!(
            shell_output(&home, &box_b, "printf 'post-restore-exec-ok'").await,
            "post-restore-exec-ok"
        );

        stop_and_remove(&runtime, "app-snap-ckpt-restored", box_b).await;
        runtime.shutdown(None).await.expect("shutdown runtime");
        });
    }

    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm, cgroup v2, user namespaces, and a boxlite-shim built with native (optional VMM_KERNEL override)"]
    fn app_snapshot_stop_start_then_full_checkpoint_export_e2e() {
        let kernel = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        if let Some(path) = kernel.as_deref() {
            assert!(
                path.is_file(),
                "VMM_KERNEL does not exist or is not a file: {}",
                path.display()
            );
        }
        let enable_custom_kernel = kernel.is_some();
        let kernel_ref = kernel.as_deref();

        if child_stage().as_deref() != Some("ckpt-stop-start-export") {
            let home = OwnedTestHome::isolated();
            let warmup_json = default_warmup_env_json(kernel_ref);
            run_child_stage(
                "kvm_e2e::app_snapshot_stop_start_then_full_checkpoint_export_e2e",
                "ckpt-stop-start-export",
                &home.path,
                Some(&warmup_json),
                &[],
            );
            return;
        }
        let home = BorrowedHome {
            path: child_home_path(),
        };
        let runtime = build_runtime(&home, enable_custom_kernel);
        current_thread_tokio_rt().block_on(async {
            trigger_lazy_prewarm(&runtime, kernel_ref, "ckpt-stop-start-export").await;
            let published = assert_app_snapshot_templates(&home, 1);
            assert_eq!(published.len(), 1);
            let template_dir = find_single_template_dir(&home);
            assert_eq!(published[0].template_dir, template_dir);
            verify_template_artifacts(&home, &template_dir);

            // 1. Hit the template with jailer enabled and write a persistent rootfs marker before stop.
            let mut box_a_opts = native_box_opts(kernel_ref);
            box_a_opts.advanced.security.jailer_enabled = true;
            let box_a = runtime
                .create(box_a_opts, Some("app-snap-stop-start-ckpt-src".to_string()))
                .await
                .expect("create box A");
            if let Err(err) = box_a.start().await {
                panic!(
                    "start box A failed: {err}\nconsole:\n{}",
                    read_console_tail(&home, box_a.id().as_str())
                );
            }
            assert_eq!(
                box_a.info().await.expect("box A info").status,
                BoxStatus::Running
            );
            assert_warmup_marker_value(&home, &box_a, "app-snap-stop-start-ckpt-src").await;

            const PRE_STOP_DISK_PATH: &str = "/var/tmp/app_snap_stop_start_disk";
            const PRE_STOP_DISK_VALUE: &str = "app-snap-pre-stop-disk-v1";
            const RAM_SENTINEL_PATH: &str = "/dev/shm/app_snap_stop_start_ram";
            const RAM_SENTINEL_VALUE: &str = "app-snap-stop-start-ram-v1";
            const PID_FILE: &str = "/tmp/app_snap_stop_start_pid";
            const TICK_FILE: &str = "/tmp/app_snap_stop_start_tick";

            let var_tmp_fs = shell_output(
                &home,
                &box_a,
                "awk '$2 == \"/var/tmp\" || $2 == \"/var\" { print $3 }' /proc/mounts",
            )
            .await;
            assert!(
                !var_tmp_fs.lines().any(|fs| fs.trim() == "tmpfs"),
                "/var/tmp must be backed by rootfs rather than tmpfs, got: {var_tmp_fs:?}"
            );
            shell_output(
                &home,
                &box_a,
                &format!("printf '%s' '{PRE_STOP_DISK_VALUE}' > {PRE_STOP_DISK_PATH} && sync"),
            )
            .await;

            // 2. Stop and restart Box A (re-fetching the handle because stop() cancels the
            //    original handle's shutdown_token) so it cold-boots reusing
            //    boxes/<id>/disks/disk.qcow2 backed by app-snapshots/roots/<gen>/root.qcow2.
            let box_a_id = box_a.id().as_str().to_owned();
            box_a.stop().await.expect("stop box A");
            drop(box_a);

            let box_a = runtime
                .get(&box_a_id)
                .await
                .expect("get box A")
                .expect("box A must survive stop");
            assert_eq!(
                box_a.info().await.expect("box A info after stop").status,
                BoxStatus::Stopped
            );
            let box_a_disk = home
                .path
                .join("boxes")
                .join(&box_a_id)
                .join("disks")
                .join("disk.qcow2");
            assert!(
                box_a_disk.is_file(),
                "box A rootfs disk must exist across stop/start: {}",
                box_a_disk.display()
            );

            if let Err(err) = box_a.start().await {
                panic!(
                    "restart box A failed: {err}\nconsole:\n{}",
                    read_console_tail(&home, &box_a_id)
                );
            }
            assert_eq!(
                box_a.info().await.expect("box A info after restart").status,
                BoxStatus::Running
            );
            assert_warmup_marker_value(&home, &box_a, "app-snap-stop-start-ckpt-src after restart")
                .await;
            assert_eq!(
                shell_output(&home, &box_a, &format!("cat {PRE_STOP_DISK_PATH}")).await,
                PRE_STOP_DISK_VALUE
            );

            // Confirm the restarted rootfs qcow2 still backs directly onto the prewarmed generation.
            let backing_path = {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(&box_a_disk).expect("open restarted disk.qcow2");
                let mut header = [0u8; 20];
                f.read_exact(&mut header)
                    .expect("read restarted disk.qcow2 header");
                assert_eq!(&header[0..4], b"QFI\xfb", "restarted disk must be QCOW2");
                let offset = u64::from_be_bytes(header[8..16].try_into().unwrap());
                let size = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;
                assert!(
                    offset != 0 && size != 0,
                    "restarted disk.qcow2 must retain its backing file reference"
                );
                f.seek(SeekFrom::Start(offset))
                    .expect("seek to backing file path");
                let mut buf = vec![0u8; size];
                f.read_exact(&mut buf).expect("read backing file path");
                String::from_utf8(buf).expect("backing file path must be UTF-8")
            };
            let expected_suffix = format!(
                "app-snapshots/roots/{}/root.qcow2",
                published[0].generation_dir
            );
            assert!(
                backing_path.ends_with(&expected_suffix),
                "expected restarted disk.qcow2 backing path to end with {expected_suffix:?}, got {backing_path:?}"
            );

            // 3. Establish /dev/shm and live background process state after restart.
            assert_eq!(
                shell_output(
                    &home,
                    &box_a,
                    "awk '$2 == \"/dev/shm\" { print $3 }' /proc/mounts"
                )
                .await
                .trim(),
                "tmpfs"
            );
            shell_output(
                &home,
                &box_a,
                &format!(
                    "printf '%s' '{RAM_SENTINEL_VALUE}' > {RAM_SENTINEL_PATH} && \
                     sh -c 'echo $$ > {PID_FILE}; i=0; while true; do i=$((i+1)); echo \"$i\" > {TICK_FILE}.tmp && mv {TICK_FILE}.tmp {TICK_FILE}; sleep 0.2; done' \
                     </dev/null >/dev/null 2>&1 &"
                ),
            )
            .await;

            let snapshot_state = shell_output(
                &home,
                &box_a,
                &format!(
                    "i=0; while [ \"$i\" -lt 50 ]; do \
                       if [ -s {PID_FILE} ] && [ -s {TICK_FILE} ]; then \
                         pid=$(cat {PID_FILE}); tick=$(cat {TICK_FILE}); \
                         if [ -d \"/proc/$pid\" ] && [ \"$tick\" -ge 2 ]; then \
                           printf '%s %s' \"$pid\" \"$tick\"; exit 0; \
                         fi; \
                       fi; \
                       i=$((i+1)); sleep 0.1; \
                     done; \
                     exit 1"
                ),
            )
            .await;
            let mut parts = snapshot_state.split_whitespace();
            let src_pid: u64 = parts
                .next()
                .expect("source pid")
                .parse()
                .expect("parse source pid");
            let tick_before_export: u64 = parts
                .next()
                .expect("source tick")
                .parse()
                .expect("parse source tick");
            assert!(tick_before_export >= 2);

            // 4. Export a full memory checkpoint from the restarted Box A.
            let export_dir = tempfile::TempDir::new_in("/tmp").expect("create export dir");
            let archive = box_a
                .export(ExportOptions::full(), export_dir.path())
                .await
                .expect("export full checkpoint after app-snapshot stop/start");
            assert!(archive.path().is_file(), "exported archive must exist");
            assert_eq!(
                box_a.info().await.expect("box A info after export").status,
                BoxStatus::Running
            );

            // 5. Stop/remove Box A and delete the entire template_root to prove archive independence.
            stop_and_remove(&runtime, "app-snap-stop-start-ckpt-src", box_a).await;
            let template_root = home.path.join("app-snapshots");
            std::fs::remove_dir_all(&template_root).expect("remove entire template_root");
            assert!(!template_root.exists(), "template_root must be deleted");

            // 6. Import and restore Box B, verifying warmup marker, pre-stop disk marker,
            //    post-restart /dev/shm marker, live pid, and exec.
            let box_b = runtime
                .import_box(
                    archive,
                    Some("app-snap-stop-start-ckpt-restored".to_string()),
                )
                .await
                .expect("import full checkpoint archive");
            if let Err(err) = box_b.start().await {
                panic!(
                    "start box B failed: {err}\nconsole:\n{}",
                    read_console_tail(&home, box_b.id().as_str())
                );
            }
            assert_eq!(
                box_b.info().await.expect("box B info").status,
                BoxStatus::Running
            );

            assert_warmup_marker_value(&home, &box_b, "app-snap-stop-start-ckpt-restored").await;
            assert_eq!(
                shell_output(&home, &box_b, &format!("cat {PRE_STOP_DISK_PATH}")).await,
                PRE_STOP_DISK_VALUE
            );
            assert_eq!(
                shell_output(
                    &home,
                    &box_b,
                    "awk '$2 == \"/dev/shm\" { print $3 }' /proc/mounts"
                )
                .await
                .trim(),
                "tmpfs"
            );
            assert_eq!(
                shell_output(&home, &box_b, &format!("cat {RAM_SENTINEL_PATH}")).await,
                RAM_SENTINEL_VALUE
            );
            let restored_pid: u64 = shell_output(&home, &box_b, &format!("cat {PID_FILE}"))
                .await
                .trim()
                .parse()
                .expect("parse restored pid");
            assert_eq!(restored_pid, src_pid);
            assert_eq!(
                shell_output(
                    &home,
                    &box_b,
                    &format!(
                        "kill -0 {restored_pid} && [ -d \"/proc/{restored_pid}\" ] && printf alive"
                    )
                )
                .await,
                "alive"
            );

            let tick_base: u64 = shell_output(&home, &box_b, &format!("cat {TICK_FILE}"))
                .await
                .trim()
                .parse()
                .expect("parse restored tick baseline");
            assert!(tick_base >= tick_before_export);
            let tick_after: u64 = shell_output(
                &home,
                &box_b,
                &format!(
                    "i=0; while [ \"$i\" -lt 50 ]; do \
                       tick=$(cat {TICK_FILE}); \
                       if [ \"$tick\" -gt {tick_base} ]; then \
                         printf '%s' \"$tick\"; exit 0; \
                       fi; \
                       i=$((i+1)); sleep 0.1; \
                     done; \
                     exit 1"
                ),
            )
            .await
            .trim()
            .parse()
            .expect("parse advancing restored tick");
            assert!(tick_after > tick_base);

            assert_eq!(
                shell_output(&home, &box_b, "printf 'post-restore-exec-ok'").await,
                "post-restore-exec-ok"
            );

            stop_and_remove(&runtime, "app-snap-stop-start-ckpt-restored", box_b).await;
            runtime.shutdown(None).await.expect("shutdown runtime");
        });
    }

    #[cfg(feature = "runner-internal")]
    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm, runner-internal feature, and a boxlite-shim built with native (optional VMM_KERNEL override)"]
    fn app_snapshot_boot_limits_exact_match_e2e() {
        let kernel = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        if let Some(path) = kernel.as_deref() {
            assert!(
                path.is_file(),
                "VMM_KERNEL does not exist or is not a file: {}",
                path.display()
            );
        }
        let enable_custom_kernel = kernel.is_some();
        let kernel_ref = kernel.as_deref();
        let marker_limited = "limits-4-8192";
        let marker_unlimited = "limits-none";
        if child_stage().as_deref() != Some("boot-limits") {
            let home = OwnedTestHome::isolated();
            let cfg_json = serialize_env_config(&EnvAppSnapshotConfig {
                enabled: true,
                dir: None,
                kernel: kernel_ref.map(Path::to_path_buf),
                security_enabled: false,
                profiles: vec![
                    EnvAppSnapshotProfile {
                        image: TEST_IMAGE.to_string(),
                        cpus: 1,
                        memory_mib: 256,
                        disk_size_gb: Some(10),
                        max_cpus: Some(4),
                        boot_memory_limit_mib: Some(8192),
                        network_enabled: false,
                        nested_virtualization: false,
                        warmup_cmd: Some(vec![
                            "sh".into(),
                            "-c".into(),
                            format!("printf '{marker_limited}' > {WARMUP_MARKER_PATH} && sync"),
                        ]),
                        warmup_timeout_secs: 30,
                    },
                    EnvAppSnapshotProfile {
                        image: TEST_IMAGE.to_string(),
                        cpus: 1,
                        memory_mib: 256,
                        disk_size_gb: Some(10),
                        max_cpus: None,
                        boot_memory_limit_mib: None,
                        network_enabled: false,
                        nested_virtualization: false,
                        warmup_cmd: Some(vec![
                            "sh".into(),
                            "-c".into(),
                            format!("printf '{marker_unlimited}' > {WARMUP_MARKER_PATH} && sync"),
                        ]),
                        warmup_timeout_secs: 30,
                    },
                ],
            });
            run_child_stage(
                "kvm_e2e::app_snapshot_boot_limits_exact_match_e2e",
                "boot-limits",
                &home.path,
                Some(&cfg_json),
                &[],
            );
            return;
        }
        let home = BorrowedHome {
            path: child_home_path(),
        };
        let runtime = build_runtime(&home, enable_custom_kernel);
        current_thread_tokio_rt().block_on(async {
            trigger_lazy_prewarm(&runtime, kernel_ref, "boot-limits").await;
            let published = assert_app_snapshot_templates(&home, 2);
            assert_eq!(published.len(), 2);
            assert_ne!(published[0].key, published[1].key);
            assert_ne!(published[0].generation_dir, published[1].generation_dir);
            for item in &published {
                verify_template_artifacts(&home, &item.template_dir);
            }

            let make_opts = || {
                let mut opts = native_box_opts(kernel_ref);
                opts.cpus = Some(1.0);
                opts.memory_mib = Some(256);
                opts.disk_size_gb = Some(10);
                opts
            };

            // 1. Matching BootLimits (4, 8192) hits the limited template.
            let hit_limited = runtime
                .create(make_opts(), Some("app-snap-limits-hit".into()))
                .await
                .expect("create limits-hit box");
            hit_limited
                .start_with_limits(4, 8192)
                .await
                .expect("start limits-hit box");
            assert_eq!(
                shell_output(&home, &hit_limited, &format!("cat {WARMUP_MARKER_PATH}")).await,
                marker_limited
            );
            assert_eq!(shell_output(&home, &hit_limited, "printf 'ok'").await, "ok");
            stop_and_remove(&runtime, "app-snap-limits-hit", hit_limited).await;

            // 2. Different BootLimits (8, 16384) misses both templates and cold-boots cleanly.
            let miss_other = runtime
                .create(make_opts(), Some("app-snap-limits-miss".into()))
                .await
                .expect("create limits-miss box");
            miss_other
                .start_with_limits(8, 16384)
                .await
                .expect("start limits-miss box");
            assert_warmup_marker_absent(&home, &miss_other, "different BootLimits (8, 16384)")
                .await;
            assert_eq!(shell_output(&home, &miss_other, "printf 'ok'").await, "ok");
            stop_and_remove(&runtime, "app-snap-limits-miss", miss_other).await;

            // 3. No BootLimits (None, None) hits the unlimited template.
            let hit_none = runtime
                .create(make_opts(), Some("app-snap-limits-none".into()))
                .await
                .expect("create limits-none box");
            hit_none.start().await.expect("start limits-none box");
            assert_eq!(
                shell_output(&home, &hit_none, &format!("cat {WARMUP_MARKER_PATH}")).await,
                marker_unlimited
            );
            assert_eq!(shell_output(&home, &hit_none, "printf 'ok'").await, "ok");
            stop_and_remove(&runtime, "app-snap-limits-none", hit_none).await;

            runtime.shutdown(None).await.expect("shutdown runtime");
        });
    }

    #[test]
    #[ignore = "requires Linux x86_64 with /dev/kvm and a boxlite-shim built with native (optional VMM_KERNEL override)"]
    fn app_snapshot_digest_pin_hits_tag_template_e2e() {
        let kernel = std::env::var_os("VMM_KERNEL").map(PathBuf::from);
        if let Some(path) = kernel.as_deref() {
            assert!(
                path.is_file(),
                "VMM_KERNEL does not exist or is not a file: {}",
                path.display()
            );
        }
        let enable_custom_kernel = kernel.is_some();
        let kernel_ref = kernel.as_deref();
        if child_stage().as_deref() != Some("digest-pin") {
            let home = OwnedTestHome::isolated();
            let warmup_json = default_warmup_env_json(kernel_ref);
            run_child_stage(
                "kvm_e2e::app_snapshot_digest_pin_hits_tag_template_e2e",
                "digest-pin",
                &home.path,
                Some(&warmup_json),
                &[],
            );
            return;
        }
        let home = BorrowedHome {
            path: child_home_path(),
        };
        let captured_logs = install_log_capture();
        let runtime = build_runtime(&home, enable_custom_kernel);
        current_thread_tokio_rt().block_on(async {
            trigger_lazy_prewarm(&runtime, kernel_ref, "digest-pin").await;
            let published = assert_app_snapshot_templates(&home, 1);
            assert_eq!(published.len(), 1);
            let template_dir = find_single_template_dir(&home);
            assert_eq!(published[0].template_dir, template_dir);
            verify_template_artifacts(&home, &template_dir);

        let pulled = runtime
            .images()
            .expect("images API")
            .pull(TEST_IMAGE)
            .await
            .expect("pull TEST_IMAGE to resolve manifest digest");
        let digest = pulled.manifest_digest().to_owned();
        let pinned_image = pin_image_ref(TEST_IMAGE, &digest);
        println!("[app_snapshot_e2e] DIGEST PIN tag={TEST_IMAGE} pinned={pinned_image}");

        let mut pinned_opts = native_box_opts(kernel_ref);
        pinned_opts.rootfs = boxlite::runtime::options::RootfsSpec::Image(pinned_image);
        let (pinned_box, create_elapsed, start_elapsed, exec_elapsed, total_elapsed) =
            create_and_echo_with_opts(
                &runtime,
                &home,
                pinned_opts,
                "app-snap-digest-pin",
                "digest-pin-ok",
            )
            .await;
        assert_warmup_marker_value(&home, &pinned_box, "digest-pin hit against tag template").await;
        assert_eq!(
            list_roots_entries(&home),
            BTreeSet::from([published[0].generation_dir.clone()])
        );
        println!(
            "[app_snapshot_e2e] DIGEST PIN HIT ok create={}ms start={}ms exec={}ms total={}ms",
            create_elapsed.as_millis(),
            start_elapsed.as_millis(),
            exec_elapsed.as_millis(),
            total_elapsed.as_millis()
        );
        stop_and_remove(&runtime, "app-snap-digest-pin", pinned_box).await;

        // Negative check: a same-repository request pinned to a different digest must NOT
        // short-circuit to the tag-prewarmed template. (Full cold-boot completion for a second
        // valid digest requires a second published image digest in the same repository.)
        let mismatched_digest = if digest.ends_with('0') {
            "sha256:1111111111111111111111111111111111111111111111111111111111111111"
        } else {
            "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        };
        let mismatched_image = pin_image_ref(TEST_IMAGE, mismatched_digest);
        let neg_log_offset = captured_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let mut mismatched_opts = native_box_opts(kernel_ref);
        mismatched_opts.rootfs = boxlite::runtime::options::RootfsSpec::Image(mismatched_image);
        let mismatched_box = runtime
            .create(mismatched_opts, Some("app-snap-digest-mismatch".into()))
            .await
            .expect("create mismatched-digest box");
        let mismatched_id = mismatched_box.id().as_str().to_owned();
        let mismatched_err = mismatched_box
            .start()
            .await
            .expect_err("nonexistent same-repo digest must not restore the tag template");
        let neg_logs = {
            let bytes = captured_logs.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&bytes[neg_log_offset..]).into_owned()
        };
        assert!(
            !neg_logs.lines().any(|line| {
                line.contains(&mismatched_id)
                    && line.contains("App snapshot template restore completed")
            }),
            "mismatched digest must never emit template restore completed log:\n{neg_logs}"
        );
        println!(
            "[app_snapshot_e2e] DIGEST MISMATCH REJECTED ok box={mismatched_id} err={mismatched_err}"
        );
        runtime
            .remove(&mismatched_id, true)
            .await
            .expect("remove mismatched-digest box");
        runtime.shutdown(None).await.expect("shutdown runtime");
        });
    }
}
