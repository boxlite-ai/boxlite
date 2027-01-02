//! Linux no-fork spawn (`clone3` + `CLONE_INTO_CGROUP`) contract and boundary tests.

use super::ShimSpawner;
use crate::BoxOptions;
use crate::jailer::{Jail, JailerBuilder, LinuxSpawnPlan, ResourceLimits};
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::vmm::controller::linux_spawn::{NoForkOutcome, spawn_no_fork};
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct TestEnv {
    _home: tempfile::TempDir,
    layout: BoxFilesystemLayout,
    box_id: String,
}

impl TestEnv {
    fn new(box_id: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let layout = BoxFilesystemLayout::new(
            home.path().join("boxes").join(box_id),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        Self {
            _home: home,
            layout,
            box_id: box_id.to_string(),
        }
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(content) = fs::read_to_string(path)
            && !content.is_empty()
        {
            return content;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for non-empty file {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn capture_spawn_log<T>(spawn: impl FnOnce() -> T) -> (T, String) {
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let result = tracing::subscriber::with_default(subscriber, spawn);
    (result, fs::read_to_string(log.path()).unwrap())
}

fn waitpid_exit(pid: u32) -> i32 {
    let mut status: i32 = 0;
    loop {
        let ret = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            panic!("waitpid({pid}) failed: {err}");
        }
        return status;
    }
}

fn pipe_no_cloexec() -> (OwnedFd, OwnedFd) {
    let mut fds = [0 as RawFd; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn parse_proc_limit(limits_text: &str, label: &str) -> (String, String) {
    for line in limits_text.lines() {
        if let Some(rest) = line.strip_prefix(label) {
            let cols: Vec<&str> = rest.split_whitespace().collect();
            assert!(
                cols.len() >= 2,
                "unexpected /proc/self/limits row for {label}: {line}"
            );
            return (cols[0].to_string(), cols[1].to_string());
        }
    }
    panic!("missing {label} in /proc/self/limits:\n{limits_text}");
}

fn parse_stat_pgid_sid(stat_line: &str) -> (u32, i32, i32) {
    let rparen = stat_line.rfind(')').expect("valid /proc/self/stat");
    let pid: u32 = stat_line[..stat_line.find('(').unwrap()]
        .trim()
        .parse()
        .unwrap();
    let fields: Vec<&str> = stat_line[rparen + 2..].split_whitespace().collect();
    // After ')': field[0]=state, field[1]=ppid, field[2]=pgrp, field[3]=session
    let pgid: i32 = fields[2].parse().unwrap();
    let sid: i32 = fields[3].parse().unwrap();
    (pid, pgid, sid)
}

fn require_writable_cgroup_dir(box_id: &str) -> PathBuf {
    let dir = crate::jailer::cgroup::cgroup_path(box_id);
    if !crate::jailer::cgroup::is_cgroup_v2_available() {
        panic!("cgroup v2 is not available on this host; requires writable cgroup v2");
    }
    if let Some(parent) = dir.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::write(parent.join("cgroup.subtree_control"), "+pids");
    }
    if let Err(e) = fs::create_dir_all(&dir) {
        panic!(
            "cannot create writable cgroup dir {} (requires root /sys/fs/cgroup/boxlite or systemd delegated user slice): {e}",
            dir.display()
        );
    }
    let procs = dir.join("cgroup.procs");
    if !procs.exists() {
        let _ = fs::remove_dir(&dir);
        panic!(
            "cgroup dir {} lacks cgroup.procs; requires writable cgroup v2",
            dir.display()
        );
    }
    dir
}

#[test]
fn shim_pid_written_before_spawn_returns() {
    let env = TestEnv::new("no-fork-pid");
    let script_dir = tempfile::tempdir().unwrap();
    let binary = write_script(script_dir.path(), "shim.sh", "cat >/dev/null\nsleep 0.2");

    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;

    let mut spawned = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options)
        .spawn("{}", true)
        .unwrap();

    let pid_text = fs::read_to_string(env.layout.pid_file_path())
        .expect("shim.pid must already exist when spawn() returns");
    let lines: Vec<&str> = pid_text.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected 3-line shim.pid, got: {pid_text:?}"
    );

    let file_pid: u32 = lines[0].parse().expect("line 1 must be u32 pid");
    assert_eq!(file_pid, spawned.child.id());

    let start_time: u64 = lines[1]
        .parse()
        .expect("line 2 must be positive u64 start_time");
    assert!(start_time > 0, "start_time must be positive");
    assert_eq!(lines[2], "services-mux-v1");

    assert!(spawned.child.wait().unwrap().success());
}

#[test]
fn rlimits_enforced_before_exec_without_polluting_parent() {
    let env = TestEnv::new("no-fork-rlimits");
    let script_dir = tempfile::tempdir().unwrap();
    let out = env.layout.logs_dir().join("limits.txt");
    let binary = write_script(
        script_dir.path(),
        "limits.sh",
        &format!(
            "cat >/dev/null\ncat /proc/self/limits > '{}'",
            out.display()
        ),
    );

    let mut parent_nofile = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let mut parent_fsize = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let mut parent_cpu = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut parent_nofile), 0);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut parent_fsize), 0);
        assert_eq!(libc::getrlimit(libc::RLIMIT_CPU, &mut parent_cpu), 0);
    }

    let target_nofile = 512u64.min(parent_nofile.rlim_max);
    let target_fsize = (64 * 1024 * 1024u64).min(parent_fsize.rlim_max);
    let target_cpu = 120u64.min(parent_cpu.rlim_max);

    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;
    options.advanced.security.resource_limits = ResourceLimits {
        max_open_files: Some(target_nofile),
        max_file_size: Some(target_fsize),
        max_cpu_time: Some(target_cpu),
        ..Default::default()
    };

    let mut spawned = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options)
        .spawn("{}", true)
        .unwrap();
    assert!(spawned.child.wait().unwrap().success());

    let limits_text = fs::read_to_string(&out).unwrap();
    assert_eq!(
        parse_proc_limit(&limits_text, "Max open files"),
        (target_nofile.to_string(), target_nofile.to_string())
    );
    assert_eq!(
        parse_proc_limit(&limits_text, "Max file size"),
        (target_fsize.to_string(), target_fsize.to_string())
    );
    assert_eq!(
        parse_proc_limit(&limits_text, "Max cpu time"),
        (target_cpu.to_string(), target_cpu.to_string())
    );

    let mut after_nofile = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let mut after_fsize = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let mut after_cpu = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut after_nofile), 0);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut after_fsize), 0);
        assert_eq!(libc::getrlimit(libc::RLIMIT_CPU, &mut after_cpu), 0);
    }
    assert_eq!(
        (after_nofile.rlim_cur, after_nofile.rlim_max),
        (parent_nofile.rlim_cur, parent_nofile.rlim_max)
    );
    assert_eq!(
        (after_fsize.rlim_cur, after_fsize.rlim_max),
        (parent_fsize.rlim_cur, parent_fsize.rlim_max)
    );
    assert_eq!(
        (after_cpu.rlim_cur, after_cpu.rlim_max),
        (parent_cpu.rlim_cur, parent_cpu.rlim_max)
    );
}

#[test]
fn detach_setsid_and_attached_setpgid_watchdog_and_fd_cleanup() {
    let (extra_rd, _extra_wr) = pipe_no_cloexec();
    let dup_fd = unsafe { libc::fcntl(extra_rd.as_raw_fd(), libc::F_DUPFD, 20) };
    assert!(dup_fd >= 20, "fcntl(F_DUPFD, 20) failed");
    let _extra_dup = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    let extra_fd = _extra_dup.as_raw_fd();
    assert!(extra_fd > 3);

    // 1. Detached: sid == pid, no watchdog FD 3, extra FD closed.
    {
        let env = TestEnv::new("no-fork-detach");
        let script_dir = tempfile::tempdir().unwrap();
        let stat_out = env.layout.logs_dir().join("stat.txt");
        let fds_out = env.layout.logs_dir().join("fds.txt");
        let binary = write_script(
            script_dir.path(),
            "detach.sh",
            &format!(
                "cat >/dev/null\ncat /proc/$$/stat > '{}'\nfds=\"\"\nfor fd in 3 {extra_fd}; do if [ -e \"/proc/self/fd/$fd\" ]; then fds=\"$fds $fd\"; fi; done\nprintf '%s\\n' $fds > '{}'",
                stat_out.display(),
                fds_out.display()
            ),
        );
        let mut options = BoxOptions::default();
        options.advanced.security.jailer_enabled = false;

        let mut spawned = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options)
            .spawn("{}", true)
            .unwrap();
        assert!(spawned.keepalive.is_none());
        assert!(spawned.child.wait().unwrap().success());

        let (pid, _pgid, sid) = parse_stat_pgid_sid(&fs::read_to_string(&stat_out).unwrap());
        assert_eq!(sid, pid as i32, "detached child must be session leader");

        let fds_raw = fs::read_to_string(&fds_out).unwrap();
        let fds: Vec<&str> = fds_raw.lines().map(str::trim).collect();
        assert!(!fds.contains(&"3"), "detached child must not have FD 3");
        assert!(
            !fds.contains(&extra_fd.to_string().as_str()),
            "extra non-CLOEXEC FD {extra_fd} must be closed"
        );
    }

    // 2. Attached: pgid == pid, FD 3 receives POLLHUP/EOF on drop(keepalive), extra FD closed.
    {
        let env = TestEnv::new("no-fork-attach");
        let script_dir = tempfile::tempdir().unwrap();
        let stat_out = env.layout.logs_dir().join("stat.txt");
        let fds_out = env.layout.logs_dir().join("fds.txt");
        let eof_out = env.layout.logs_dir().join("eof.txt");
        let binary = write_script(
            script_dir.path(),
            "attach.sh",
            &format!(
                "cat >/dev/null\ncat /proc/$$/stat > '{}'\nfds=\"\"\nfor fd in 3 {extra_fd}; do if [ -e \"/proc/self/fd/$fd\" ]; then fds=\"$fds $fd\"; fi; done\nprintf '%s\\n' $fds > '{}'\ncat <&3 >/dev/null\necho eof > '{}'",
                stat_out.display(),
                fds_out.display(),
                eof_out.display()
            ),
        );
        let mut options = BoxOptions::default();
        options.advanced.security.jailer_enabled = false;

        let mut spawned = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options)
            .spawn("{}", false)
            .unwrap();
        assert!(spawned.keepalive.is_some());

        let stat_text = wait_for_file(&stat_out, Duration::from_secs(5));
        let (pid, pgid, _sid) = parse_stat_pgid_sid(&stat_text);
        assert_eq!(
            pgid, pid as i32,
            "attached child must be process group leader"
        );
        assert!(
            spawned.child.try_wait().unwrap().is_none(),
            "child must stay blocked on watchdog FD 3 while keepalive is alive"
        );

        let fds_text = wait_for_file(&fds_out, Duration::from_secs(5));
        let fds: Vec<&str> = fds_text.lines().map(str::trim).collect();
        assert!(fds.contains(&"3"), "attached child must receive FD 3");
        assert!(
            !fds.contains(&extra_fd.to_string().as_str()),
            "extra non-CLOEXEC FD {extra_fd} must be closed"
        );

        drop(spawned.keepalive.take());
        assert!(spawned.child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(&eof_out).unwrap().trim(), "eof");
    }
}

fn ensure_clone3_fast_path_or_skip(test_name: &str) -> bool {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        eprintln!("skipping {test_name}: clone3 fast path unsupported on this architecture");
        return false;
    }
    // Side-effect-free kernel/seccomp probe: clone3(NULL, 0) fails with EINVAL when
    // allowed by kernel + seccomp, and with ENOSYS/EPERM when unavailable or blocked.
    const SYS_CLONE3: libc::c_long = 435;
    let ret = unsafe { libc::syscall(SYS_CLONE3, std::ptr::null::<u8>(), 0usize) };
    let errno = if ret < 0 {
        std::io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    if matches!(errno, Some(libc::ENOSYS | libc::EPERM)) {
        let require_clone3 = std::env::var_os("BOXLITE_REQUIRE_CLONE3")
            .is_some_and(|v| !v.is_empty() && v != "0")
            || std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0");
        assert!(
            !require_clone3,
            "{test_name} requires clone3 fast path (CI/BOXLITE_REQUIRE_CLONE3 set), \
             but clone3 probe returned errno {errno:?}"
        );
        eprintln!("skipping {test_name}: clone3 unavailable (errno {errno:?})");
        return false;
    }
    true
}

#[test]
fn cpu_quota_skip_distinguishes_disabled_jailer_from_write_failure() {
    let env = TestEnv::new("quota-disabled");
    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;
    for cpus in [None, Some(2.0)] {
        options.cpus = cpus;
        let spawner = ShimSpawner::new(Path::new("/unused"), &env.layout, &env.box_id, &options);
        let (result, log) = capture_spawn_log(|| spawner.apply_cpu_quota());
        result.unwrap();
        assert!(log.contains("CPU quota skipped"), "{log}");
        assert!(log.contains(r#"reason="jailer_disabled""#), "{log}");
        assert!(log.contains(r#"box_id="quota-disabled""#), "{log}");
        assert!(!log.contains("CPU quota written"), "{log}");
    }
}

#[test]
fn cpu_quota_fallback_never_reports_a_successful_join() {
    if !ensure_clone3_fast_path_or_skip("cpu_quota_fallback_never_reports_a_successful_join") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("not-a-cgroup")).unwrap();
    for (id, warning) in [
        ("missing-group", "open cgroup failed"),
        ("not-a-cgroup", "retried without cgroup"),
    ] {
        let env = TestEnv::new(id);
        let stderr = File::create(env.layout.stderr_file_path()).unwrap();
        let plan = LinuxSpawnPlan {
            cmd: Command::new("/bin/sh"),
            resource_limits: ResourceLimits::default(),
            pid_file_path: env.layout.pid_file_path(),
            preserved_fds: Vec::new(),
            detach: true,
            cgroup_dir: Some(root.path().join(id)),
            require_cgroup: false,
            native_landlock: false,
            landlock_ruleset_fd: None,
            clear_env: false,
            chdir_root: false,
            set_pdeathsig: false,
            new_session: false,
            unshare_ipc_uts: false,
            drop_caps: false,
        };
        let (result, log) = capture_spawn_log(|| spawn_no_fork(&plan, &stderr));
        let NoForkOutcome::Spawned { pid, stdin_write } = result.unwrap() else {
            panic!("expected clone3 to succeed without cgroup placement");
        };
        drop(stdin_write);
        assert_eq!(waitpid_exit(pid), 0);
        assert!(
            log.lines()
                .any(|line| line.contains(warning) && line.contains(&format!(r#"box_id="{id}""#))),
            "{log}"
        );
        assert!(!log.contains("Process joined cgroup"), "{log}");
    }
}

#[test]
fn require_cgroup_fails_closed_on_missing_or_invalid_cgroup() {
    if !ensure_clone3_fast_path_or_skip("require_cgroup_fails_closed_on_missing_or_invalid_cgroup")
    {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let not_a_cgroup = root.path().join("not-a-cgroup");
    fs::create_dir(&not_a_cgroup).unwrap();
    for (id, cgroup_dir) in [
        ("none-group", None),
        ("missing-group", Some(root.path().join("missing-group"))),
        ("not-a-cgroup", Some(not_a_cgroup)),
    ] {
        let env = TestEnv::new(id);
        let stderr = File::create(env.layout.stderr_file_path()).unwrap();
        let plan = LinuxSpawnPlan {
            cmd: Command::new("/bin/true"),
            resource_limits: ResourceLimits::default(),
            pid_file_path: env.layout.pid_file_path(),
            preserved_fds: Vec::new(),
            detach: true,
            cgroup_dir,
            require_cgroup: true,
            native_landlock: false,
            landlock_ruleset_fd: None,
            clear_env: false,
            chdir_root: false,
            set_pdeathsig: false,
            new_session: false,
            unshare_ipc_uts: false,
            drop_caps: false,
        };
        let (result, log) = capture_spawn_log(|| spawn_no_fork(&plan, &stderr));
        assert!(
            result.is_err(),
            "{id}: expected error when require_cgroup=true"
        );
        assert!(!log.contains("retried without cgroup"), "{log}");
        assert!(!log.contains("Process joined cgroup"), "{log}");
    }
}

#[test]
fn low_fd_collision_safe_remapping() {
    const SUBPROC_ENV: &str = "BOXLITE_TEST_LOW_FD_SUBPROC";
    const OUT_ENV: &str = "BOXLITE_TEST_LOW_FD_OUT";
    const STDERR_ENV: &str = "BOXLITE_TEST_LOW_FD_STDERR";
    const PID_FILE_ENV: &str = "BOXLITE_TEST_LOW_FD_PID_FILE";

    if std::env::var_os(SUBPROC_ENV).is_some() {
        let out = PathBuf::from(std::env::var_os(OUT_ENV).expect("missing OUT_ENV"));
        let stderr_path = PathBuf::from(std::env::var_os(STDERR_ENV).expect("missing STDERR_ENV"));
        let pid_file_path =
            PathBuf::from(std::env::var_os(PID_FILE_ENV).expect("missing PID_FILE_ENV"));

        let code = (|| -> i32 {
            unsafe {
                libc::close(0);
                libc::close(1);
                libc::close(2);
            }
            // Allocate pipe + stderr_file into low FDs (< 4) to force collision with 0/1/2/3.
            let mut pipe_fds = [0 as RawFd; 2];
            if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
                return 10;
            }
            let src_fd = pipe_fds[0];
            let mut wr = unsafe { File::from_raw_fd(pipe_fds[1]) };
            if wr.write_all(b"fd5-ok").is_err() {
                return 11;
            }
            drop(wr);

            let stderr_file = match File::create(&stderr_path) {
                Ok(f) => f,
                Err(_) => return 12,
            };
            if src_fd >= 4 {
                return 13;
            }

            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(format!(
                "in_val=$(cat); fd5_val=$(cat <&5); \
                 if [ -e /proc/self/fd/3 ] || [ -e /proc/self/fd/4 ]; then exit 21; fi; \
                 if test -c /proc/self/fd/1; then stdout_devnull=yes; else stdout_devnull=no; fi; \
                 echo \"err-ok\" >&2; \
                 echo \"in=$in_val;fd5=$fd5_val;stdout_devnull=$stdout_devnull\" > '{}'",
                out.display()
            ));

            let plan = LinuxSpawnPlan {
                cmd,
                resource_limits: ResourceLimits::default(),
                pid_file_path,
                preserved_fds: vec![(src_fd, 5)],
                detach: true,
                cgroup_dir: None,
                require_cgroup: false,
                native_landlock: false,
                landlock_ruleset_fd: None,
                clear_env: false,
                chdir_root: false,
                set_pdeathsig: false,
                new_session: false,
                unshare_ipc_uts: false,
                drop_caps: false,
            };

            let outcome = match spawn_no_fork(&plan, &stderr_file) {
                Ok(o) => o,
                Err(_) => return 14,
            };
            let NoForkOutcome::Spawned {
                pid,
                mut stdin_write,
            } = outcome
            else {
                return 15;
            };
            unsafe { libc::close(src_fd) };
            if stdin_write.write_all(b"stdin-ok").is_err() {
                return 16;
            }
            drop(stdin_write);

            let status = waitpid_exit(pid);
            if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
                return 17;
            }
            drop(stderr_file);
            0
        })();
        // Exit without flushing libc stdio buffers, since FDs 0/1/2 were closed and reused.
        unsafe { libc::_exit(code) };
    }

    if !ensure_clone3_fast_path_or_skip("low_fd_collision_safe_remapping") {
        return;
    }

    let env = TestEnv::new("no-fork-low-fd");
    let out = env.layout.logs_dir().join("remap.txt");
    let stderr_path = env.layout.stderr_file_path();
    let pid_file_path = env.layout.pid_file_path();

    let test_name = format!(
        "{}::low_fd_collision_safe_remapping",
        module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest)
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(&test_name)
        .arg("--test-threads=1")
        .env(SUBPROC_ENV, "1")
        .env(OUT_ENV, &out)
        .env(STDERR_ENV, &stderr_path)
        .env(PID_FILE_ENV, &pid_file_path)
        .stdin(Stdio::null())
        .output()
        .expect("re-exec test binary for low-FD collision test");
    assert!(
        output.status.success(),
        "low-FD helper exited with {:?}; stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(&out).unwrap().trim(),
        "in=stdin-ok;fd5=fd5-ok;stdout_devnull=yes"
    );
    assert_eq!(fs::read_to_string(&stderr_path).unwrap().trim(), "err-ok");
}

#[test]
fn sigpipe_reset_to_default_in_child() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let env = TestEnv::new("no-fork-sigpipe");
    let script_dir = tempfile::tempdir().unwrap();
    let out = env.layout.logs_dir().join("status.txt");
    let binary = write_script(
        script_dir.path(),
        "sigpipe.sh",
        &format!(
            "cat >/dev/null\ngrep '^SigIgn:' /proc/self/status > '{}'",
            out.display()
        ),
    );
    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;

    let mut spawned = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options)
        .spawn("{}", true)
        .unwrap();
    assert!(spawned.child.wait().unwrap().success());

    let line = fs::read_to_string(&out).unwrap();
    let hex = line
        .split_whitespace()
        .nth(1)
        .expect("SigIgn hex mask in /proc/self/status");
    let mask = u64::from_str_radix(hex, 16).unwrap();
    // SIGPIPE is signal 13 -> bit 12.
    assert_eq!(mask & (1u64 << 12), 0, "SIGPIPE must be SIG_DFL in child");
}

#[test]
fn relative_program_path_and_current_dir() {
    if !ensure_clone3_fast_path_or_skip("relative_program_path_and_current_dir") {
        return;
    }

    let env = TestEnv::new("no-fork-cwd");
    let target_dir = tempfile::tempdir().unwrap();
    let out = env.layout.logs_dir().join("pwd.txt");
    let stderr_file = File::create(env.layout.stderr_file_path()).unwrap();

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("cat >/dev/null\npwd > '{}'", out.display()))
        .current_dir(target_dir.path());

    let plan = LinuxSpawnPlan {
        cmd,
        resource_limits: ResourceLimits::default(),
        pid_file_path: env.layout.pid_file_path(),
        preserved_fds: Vec::new(),
        detach: true,
        cgroup_dir: None,
        require_cgroup: false,
        native_landlock: false,
        landlock_ruleset_fd: None,
        clear_env: false,
        chdir_root: false,
        set_pdeathsig: false,
        new_session: false,
        unshare_ipc_uts: false,
        drop_caps: false,
    };

    let NoForkOutcome::Spawned {
        pid,
        mut stdin_write,
    } = spawn_no_fork(&plan, &stderr_file).unwrap()
    else {
        panic!("expected NoForkOutcome::Spawned on Linux 5.7+");
    };
    stdin_write.write_all(b"ok").unwrap();
    drop(stdin_write);

    let status = waitpid_exit(pid);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    assert_eq!(
        PathBuf::from(fs::read_to_string(&out).unwrap().trim())
            .canonicalize()
            .unwrap(),
        target_dir.path().canonicalize().unwrap()
    );
}

#[test]
fn child_guard_reaps_child_on_stdin_epipe() {
    let env = TestEnv::new("no-fork-epipe");
    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;

    // 2 MiB exceeds Linux's pipe buffer even on 64 KiB page kernels (1 MiB), triggering EPIPE against /bin/true.
    let big_config = "a".repeat(2 * 1024 * 1024);
    let err = ShimSpawner::new(Path::new("/bin/true"), &env.layout, &env.box_id, &options)
        .spawn(&big_config, true)
        .err()
        .expect("spawn must fail with EPIPE when child exits before draining 2 MiB stdin");
    assert!(
        err.to_string()
            .contains("startup process exited while receiving configuration"),
        "unexpected error: {err}"
    );
    crate::util::assert_client_safe(&err.to_string(), &env.box_id);

    let pid_text = fs::read_to_string(env.layout.pid_file_path()).unwrap();
    let child_pid: u32 = pid_text.lines().next().unwrap().parse().unwrap();

    let mut status: i32 = 0;
    let ret = unsafe { libc::waitpid(child_pid as libc::pid_t, &mut status, libc::WNOHANG) };
    assert_eq!(
        ret, -1,
        "ChildGuard must have already reaped child {child_pid}"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD),
        "expected ECHILD proving zero zombies"
    );
}

#[test]
fn stdin_epipe_reports_child_exit_status_and_stderr() {
    let env = TestEnv::new("no-fork-epipe-diag");
    let script_dir = tempfile::tempdir().unwrap();
    let binary = write_script(
        script_dir.path(),
        "fail_fast.sh",
        "echo 'shim-fatal-marker' >&2\nexit 42",
    );

    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;

    let big_config = "a".repeat(2 * 1024 * 1024);
    let spawner = ShimSpawner::new(&binary, &env.layout, &env.box_id, &options);
    let err = spawner
        .spawn(&big_config, true)
        .err()
        .expect("spawn must fail with EPIPE when child exits before draining 2 MiB stdin");
    let msg = err.to_string();
    assert!(
        msg.contains("startup process exited while receiving configuration"),
        "missing startup failure message in error: {msg}"
    );
    crate::util::assert_client_safe(&msg, &env.box_id);
    assert!(
        !msg.contains("shim-fatal-marker"),
        "client error leaked operator-only stderr marker: {msg}"
    );

    let pid_text = fs::read_to_string(env.layout.pid_file_path()).unwrap();
    let child_pid: u32 = pid_text.lines().next().unwrap().parse().unwrap();

    let mut status: i32 = 0;
    let ret = unsafe { libc::waitpid(child_pid as libc::pid_t, &mut status, libc::WNOHANG) };
    assert_eq!(
        ret, -1,
        "ChildGuard must have already reaped child {child_pid}"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD),
        "expected ECHILD proving zero zombies"
    );

    // Verify HostDiagnostic operator output captures both child exit status and shim.stderr.
    let stderr_file = File::create(env.layout.stderr_file_path()).unwrap();
    let mut cmd = Command::new(&binary);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    let mut child = cmd.spawn().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(42));
    let mut guard = super::ChildGuard::new(super::SpawnedChild::Std(child));
    let epipe = std::io::Error::from_raw_os_error(libc::EPIPE);
    let diagnostic = spawner.diagnose_stdin_failure(&mut guard, &epipe);
    assert!(
        diagnostic
            .operator()
            .contains("Failed to write config to shim stdin"),
        "missing stdin write prefix in operator diagnostic: {}",
        diagnostic.operator()
    );
    assert!(
        diagnostic.operator().contains("exited with status 42"),
        "missing child exit status in operator diagnostic: {}",
        diagnostic.operator()
    );
    assert!(
        diagnostic.operator().contains("shim-fatal-marker"),
        "missing shim stderr in operator diagnostic: {}",
        diagnostic.operator()
    );
    assert!(
        diagnostic.operator().contains(&env.box_id),
        "missing box_id in operator diagnostic: {}",
        diagnostic.operator()
    );
    crate::util::assert_client_safe(&diagnostic.client, &env.box_id);
    assert!(
        !diagnostic.client.contains("shim-fatal-marker"),
        "client diagnostic leaked operator-only stderr marker: {}",
        diagnostic.client
    );
}

#[test]
fn public_jail_command_contract_preserved() {
    let env = TestEnv::new("no-fork-jail-cmd");
    let script_dir = tempfile::tempdir().unwrap();
    let out_limits = env.layout.logs_dir().join("limits.txt");
    let out_fds = env.layout.logs_dir().join("fds.txt");
    let out_stat = env.layout.logs_dir().join("stat.txt");
    let (extra_rd, _extra_wr) = pipe_no_cloexec();
    // Place above FD 20 to avoid dash's internal script FD (typically FD 10).
    let dup_fd = unsafe { libc::fcntl(extra_rd.as_raw_fd(), libc::F_DUPFD, 20) };
    assert!(dup_fd >= 20, "fcntl(F_DUPFD, 20) failed");
    let _extra_dup = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    let extra_fd = _extra_dup.as_raw_fd();

    let binary = write_script(
        script_dir.path(),
        "jail_cmd.sh",
        &format!(
            "cat /proc/self/limits > '{}'\nif [ -e \"/proc/self/fd/{extra_fd}\" ]; then echo open; else echo closed; fi > '{}'\ncat /proc/$$/stat > '{}'",
            out_limits.display(),
            out_fds.display(),
            out_stat.display()
        ),
    );

    let mut options = BoxOptions::default();
    options.advanced.security.jailer_enabled = false;
    options.advanced.security.resource_limits.max_cpu_time = Some(90);

    let jail = JailerBuilder::new()
        .with_box_id(&env.box_id)
        .with_layout(env.layout.clone())
        .with_security(options.advanced.security.clone())
        .with_detach(true)
        .build()
        .unwrap();
    jail.prepare().unwrap();

    let stderr_file = File::create(env.layout.stderr_file_path()).unwrap();
    let mut cmd = jail.command(&binary, &[]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));

    let mut child = cmd.spawn().unwrap();
    let child_pid = child.id();
    assert!(child.wait().unwrap().success());

    let pid_text = fs::read_to_string(env.layout.pid_file_path()).unwrap();
    let file_pid: u32 = pid_text.lines().next().unwrap().parse().unwrap();
    assert_eq!(file_pid, child_pid);

    assert_eq!(
        parse_proc_limit(&fs::read_to_string(&out_limits).unwrap(), "Max cpu time"),
        ("90".to_string(), "90".to_string())
    );
    assert_eq!(
        fs::read_to_string(&out_fds).unwrap().trim(),
        "closed",
        "extra non-CLOEXEC FD {extra_fd} must be closed"
    );

    let (pid, _pgid, sid) = parse_stat_pgid_sid(&fs::read_to_string(&out_stat).unwrap());
    assert_eq!(sid, pid as i32);
}

#[test]
#[ignore = "requires Linux writable cgroup v2 and bubblewrap"]
fn cgroup_atomic_zero_escape_with_bwrap_unshare_pid() {
    assert!(
        crate::jailer::bwrap::is_available(),
        "test requires bubblewrap"
    );
    let probe_id = BoxIDMint::mint();
    let probe_dir = require_writable_cgroup_dir(probe_id.as_str());
    let _ = fs::remove_dir(&probe_dir);
    // Keep the sleep symlink name for Nix's multicall coreutils binary.
    let sleep = fs::read_link("/run/current-system/sw/bin/sleep")
        .unwrap_or_else(|_| PathBuf::from("/bin/sleep"));
    let shell_dependencies = if sleep.starts_with("/nix/store") {
        vec![crate::jailer::PathAccess {
            path: PathBuf::from("/nix/store"),
            writable: false,
        }]
    } else {
        Vec::new()
    };

    for iter in 0..20 {
        let box_id = BoxIDMint::mint();
        let env = TestEnv::new(box_id.as_str());
        let cgroup_dir = crate::jailer::cgroup::cgroup_path(box_id.as_str());

        let script_dir = tempfile::tempdir().unwrap();
        let self_cg = env.layout.logs_dir().join("self_cgroup.txt");
        let child_cg = env.layout.logs_dir().join("grandchild_cgroup.txt");
        let binary = write_script(
            script_dir.path(),
            "probe.sh",
            &format!(
                "IFS= read -r group </proc/self/cgroup\n\
                 printf '%s\\n' \"$group\" > '{}'\n\
                 (IFS= read -r group </proc/self/cgroup; printf '%s\\n' \"$group\" > '{}'; exec '{sleep}' 30) &\n\
                 exec '{sleep}' 30",
                self_cg.display(),
                child_cg.display(),
                sleep = sleep.display(),
            ),
        );

        let mut options = BoxOptions::default();
        if iter == 0 {
            options.cpus = Some(1.5);
            // The one-second cumulative RLIMIT_CPU can kill a busy VM during boot.
            options.advanced.security.resource_limits.max_cpu_time = Some(1);
        }
        let (mut spawned, log) = capture_spawn_log(|| {
            ShimSpawner::new(&binary, &env.layout, box_id.as_str(), &options)
                .with_volume_access(shell_dependencies.clone())
                .spawn("{}", true)
                .unwrap()
        });

        let self_text = wait_for_file(&self_cg, Duration::from_secs(5));
        let child_text = wait_for_file(&child_cg, Duration::from_secs(5));
        assert!(
            self_text.contains(box_id.as_str()),
            "iter {iter}: inner process escaped cgroup: {self_text}"
        );
        assert!(
            child_text.contains(box_id.as_str()),
            "iter {iter}: grandchild escaped cgroup: {child_text}"
        );

        let procs_before = fs::read_to_string(cgroup_dir.join("cgroup.procs")).unwrap();
        assert!(
            !procs_before.trim().is_empty(),
            "iter {iter}: host cgroup.procs must contain process tree"
        );

        let id_field = format!(r#"box_id="{box_id}""#);
        let pid_field = format!("pid={}", spawned.child.id());
        assert!(
            log.lines()
                .any(|line| line.contains("Process joined cgroup")
                    && line.contains(&id_field)
                    && line.split_whitespace().any(|field| field == pid_field)),
            "{log}"
        );
        if iter == 0 && cgroup_dir.join("cpu.max").exists() {
            assert!(
                log.lines().any(|line| line.contains("CPU quota written")
                    && line.contains(&id_field)
                    && line.contains("quota_us=100000")
                    && line.contains("period_us=100000")),
                "{log}"
            );
            assert_eq!(
                fs::read_to_string(cgroup_dir.join("cpu.max"))
                    .unwrap()
                    .trim(),
                "100000 100000"
            );
        }

        assert!(crate::jailer::reap_box(&box_id));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let procs_after =
                fs::read_to_string(cgroup_dir.join("cgroup.procs")).unwrap_or_default();
            if procs_after.trim().is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "iter {iter}: cgroup.procs not empty after reap_box: {procs_after}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        spawned
            .child
            .wait()
            .expect("iter direct child must be reaped after reap_box");
        crate::jailer::cgroup::remove_dir_retrying_busy(&cgroup_dir).unwrap();
    }
}

#[test]
#[ignore = "requires Linux writable cgroup v2 and bubblewrap"]
fn cgroup_restart_after_reap_box_succeeds() {
    assert!(
        crate::jailer::bwrap::is_available(),
        "test requires bubblewrap"
    );
    let box_id = BoxIDMint::mint();
    let probe_dir = require_writable_cgroup_dir(box_id.as_str());
    let _ = fs::remove_dir(&probe_dir);

    let env = TestEnv::new(box_id.as_str());
    let cgroup_dir = crate::jailer::cgroup::cgroup_path(box_id.as_str());

    let script_dir = tempfile::tempdir().unwrap();
    let stdin_out = env.layout.logs_dir().join("stdin.txt");
    let cgroup_out = env.layout.logs_dir().join("self_cgroup.txt");
    let binary = write_script(
        script_dir.path(),
        "restart_probe.sh",
        &format!(
            "cat > '{}'\ncat /proc/self/cgroup > '{}'\nsleep 30",
            stdin_out.display(),
            cgroup_out.display()
        ),
    );

    let options = BoxOptions::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // First start: verify stdin is received and child runs inside the box cgroup.
    let mut spawned1 = rt
        .block_on(
            ShimSpawner::new(&binary, &env.layout, box_id.as_str(), &options)
                .spawn_async("{\"run\":1}", true),
        )
        .expect("initial spawn_async must succeed");

    let cg1 = wait_for_file(&cgroup_out, Duration::from_secs(5));
    assert!(
        cg1.contains(box_id.as_str()),
        "first run escaped cgroup: {cg1}"
    );
    assert_eq!(fs::read_to_string(&stdin_out).unwrap(), "{\"run\":1}");

    // Stop path: reap_box writes cgroup.kill=1 and leaves cgroup_dir on disk.
    use std::os::unix::fs::MetadataExt;
    let ino1 = fs::metadata(&cgroup_dir).unwrap().ino();
    assert!(
        crate::jailer::reap_box(&box_id),
        "reap_box must write cgroup.kill"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let procs = fs::read_to_string(cgroup_dir.join("cgroup.procs")).unwrap_or_default();
        if procs.trim().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cgroup.procs not empty after reap_box: {procs}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    spawned1
        .child
        .wait()
        .expect("first child must be reaped after reap_box");
    // Intentionally do NOT call fs::remove_dir(&cgroup_dir), matching production stop().

    let _ = fs::remove_file(&stdin_out);
    let _ = fs::remove_file(&cgroup_out);

    // Second start with the same box_id must succeed without kernel kill_seq SIGKILL.
    let mut spawned2 = rt
        .block_on(
            ShimSpawner::new(&binary, &env.layout, box_id.as_str(), &options)
                .spawn_async("{\"run\":2}", true),
        )
        .expect("restart_async after reap_box must succeed");

    let ino2 = fs::metadata(&cgroup_dir).unwrap().ino();
    assert_ne!(
        ino2, ino1,
        "restart must recreate cgroup directory with a fresh inode"
    );

    let cg2 = wait_for_file(&cgroup_out, Duration::from_secs(5));
    assert!(
        cg2.contains(box_id.as_str()),
        "second run escaped cgroup: {cg2}"
    );
    assert_eq!(fs::read_to_string(&stdin_out).unwrap(), "{\"run\":2}");

    crate::jailer::reap_box(&box_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let procs = fs::read_to_string(cgroup_dir.join("cgroup.procs")).unwrap_or_default();
        if procs.trim().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cgroup.procs not empty after second reap_box: {procs}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = spawned2.child.wait();
    let _ = fs::remove_dir(&cgroup_dir);
}

#[test]
#[ignore = "requires Linux writable cgroup v2 with pids controller"]
fn cgroup_pids_max_not_bypassed_on_eagain() {
    let box_id = BoxIDMint::mint();
    let cgroup_dir = require_writable_cgroup_dir(box_id.as_str());
    fs::write(cgroup_dir.join("pids.max"), "1").unwrap();

    let mut occupant = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(cgroup_dir.join("cgroup.procs"), occupant.id().to_string()).unwrap();

    let env = TestEnv::new(box_id.as_str());
    let marker = env.layout.logs_dir().join("should_not_exist");
    let stderr_file = File::create(env.layout.stderr_file_path()).unwrap();

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(format!("touch '{}'", marker.display()));
    let plan = LinuxSpawnPlan {
        cmd,
        resource_limits: ResourceLimits::default(),
        pid_file_path: env.layout.pid_file_path(),
        preserved_fds: Vec::new(),
        detach: true,
        cgroup_dir: Some(cgroup_dir.clone()),
        require_cgroup: false,
        native_landlock: false,
        landlock_ruleset_fd: None,
        clear_env: false,
        chdir_root: false,
        set_pdeathsig: false,
        new_session: false,
        unshare_ipc_uts: false,
        drop_caps: false,
    };

    let res = spawn_no_fork(&plan, &stderr_file);
    let _ = occupant.kill();
    let _ = occupant.wait();
    let _ = fs::remove_dir(&cgroup_dir);

    assert!(
        res.is_err(),
        "spawn_no_fork must fail on pids.max EAGAIN without stripping CLONE_INTO_CGROUP"
    );
    assert!(
        !marker.exists(),
        "marker file must not be created when pids.max is exhausted"
    );
}

struct OccupantGuard {
    child: Option<std::process::Child>,
    cgroup_dir: PathBuf,
}

impl OccupantGuard {
    fn spawn(cgroup_dir: PathBuf) -> Self {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let guard = Self {
            child: Some(child),
            cgroup_dir,
        };
        fs::write(
            guard.cgroup_dir.join("cgroup.procs"),
            guard.child.as_ref().unwrap().id().to_string(),
        )
        .unwrap();
        guard
    }

    fn release_occupant(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for OccupantGuard {
    fn drop(&mut self) {
        self.release_occupant();
        let _ = fs::remove_dir(&self.cgroup_dir);
    }
}

#[test]
#[ignore = "requires Linux writable cgroup v2 and bubblewrap"]
fn cgroup_persistent_ebusy_prevents_spawn() {
    assert!(
        crate::jailer::bwrap::is_available(),
        "test requires bubblewrap"
    );
    let box_id = BoxIDMint::mint();
    let cgroup_dir = require_writable_cgroup_dir(box_id.as_str());
    let _guard = OccupantGuard::spawn(cgroup_dir);

    let env = TestEnv::new(box_id.as_str());
    let script_dir = tempfile::tempdir().unwrap();
    let ran_marker = env.layout.logs_dir().join("ran_marker");
    let binary = write_script(
        script_dir.path(),
        "ebusy_probe.sh",
        &format!("touch '{}'", ran_marker.display()),
    );
    let options = BoxOptions::default();

    let spawner = ShimSpawner::new(&binary, &env.layout, box_id.as_str(), &options);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (spawn_res, timer_elapsed) = rt.block_on(async {
        let timer_start = Instant::now();
        tokio::join!(spawner.spawn_async("{}", true), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            timer_start.elapsed()
        })
    });

    assert!(
        timer_elapsed < Duration::from_millis(200),
        "spawn_async blocked single-worker Tokio runtime for {timer_elapsed:?}"
    );

    let err = match spawn_res {
        Ok(mut spawned) => {
            let _ = spawned.child.kill();
            let _ = spawned.child.wait();
            panic!("persistent EBUSY when replacing cgroup must abort spawn");
        }
        Err(err) => err,
    };
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("previous box environment could not be reset"),
        "unexpected error message: {err_msg}"
    );
    crate::util::assert_client_safe(&err_msg, box_id.as_str());
    assert!(
        !ran_marker.exists(),
        "shim script must not be spawned when cgroup replacement fails with EBUSY"
    );
}

#[test]
#[ignore = "requires Linux writable cgroup v2 and bubblewrap"]
fn cgroup_cancelled_spawn_async_stops_before_removal() {
    assert!(
        crate::jailer::bwrap::is_available(),
        "test requires bubblewrap"
    );
    let box_id = BoxIDMint::mint();
    let cgroup_dir = require_writable_cgroup_dir(box_id.as_str());
    let mut guard = OccupantGuard::spawn(cgroup_dir.clone());
    let ino_before = fs::metadata(&cgroup_dir).unwrap().ino();

    let env = TestEnv::new(box_id.as_str());
    let script_dir = tempfile::tempdir().unwrap();
    let binary = write_script(script_dir.path(), "cancel_probe.sh", "exit 0");
    let options = BoxOptions::default();

    let spawner = ShimSpawner::new(&binary, &env.layout, box_id.as_str(), &options);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let timed_out =
            tokio::time::timeout(Duration::from_millis(25), spawner.spawn_async("{}", true)).await;
        assert!(
            timed_out.is_err(),
            "spawn_async must time out while cgroup is EBUSY"
        );

        // Release the occupant so the cgroup becomes removable; if a background
        // retry were still running after cancellation, it would remove/recreate
        // the cgroup with a new inode and recreate box directories.
        guard.release_occupant();
        fs::remove_dir_all(env.layout.root()).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            fs::metadata(&cgroup_dir).unwrap().ino(),
            ino_before,
            "cancelled spawn_async must not replace cgroup after occupant exits"
        );
        assert!(
            !env.layout.root().exists(),
            "cancelled spawn_async must not recreate box root after removal"
        );
        assert!(
            !env.layout.sockets_dir().exists(),
            "cancelled spawn_async must not recreate sockets dir after removal"
        );
    });
}

#[test]
fn native_landlock_clone3_enforces_isolation_and_hygiene() {
    use crate::jailer::CompositeSandbox;
    use crate::jailer::sandbox::LinuxSandboxMode;

    if !ensure_clone3_fast_path_or_skip("native_landlock_clone3_enforces_isolation_and_hygiene") {
        return;
    }
    if !crate::jailer::landlock::is_native_landlock_supported() {
        eprintln!(
            "skipping native_landlock_clone3_enforces_isolation_and_hygiene: {}",
            crate::jailer::landlock::native_landlock_unavailable_reason()
        );
        return;
    }

    let box_id = BoxIDMint::mint();
    let env = TestEnv::new(box_id.as_str());
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), b"secret-outside-box").unwrap();

    // Create a host-side NON-O_CLOEXEC sentinel pipe that must be closed in the child.
    let (sentinel_r, sentinel_w) = pipe_no_cloexec();
    let sentinel_r_fd = sentinel_r.as_raw_fd();
    let sentinel_w_fd = sentinel_w.as_raw_fd();
    assert!(sentinel_r_fd >= 4 && sentinel_w_fd >= 4);
    let sentinel_target =
        fs::read_link(format!("/proc/self/fd/{sentinel_r_fd}")).expect("readlink sentinel");

    // Sync pipe preserved onto fd 3 to verify preserved-FD inheritance alongside
    // stdin_write (fd 0). The child replaces itself with `exec cat` (no shell
    // redirections) so dash cannot leave saved descriptors on fd 10/11 while the
    // parent inspects /proc/<pid>/*.
    let (sync_r, sync_w) = pipe_no_cloexec();
    let expected_fd3_target =
        fs::read_link(format!("/proc/self/fd/{}", sync_r.as_raw_fd())).unwrap();
    let out_file = env.layout.logs_dir().join("native_probe.txt");

    let sh_bin = if Path::new("/bin/sh").exists() {
        "/bin/sh"
    } else {
        "/usr/bin/sh"
    };
    let args = vec![
        "-c".to_string(),
        format!(
            "cwd=$(pwd)\n\
             if cat '{}' >/dev/null 2>&1; then outside=allowed; else outside=denied; fi\n\
             printf 'cwd=%s\\npath=%s\\nhome=%s\\ntmpdir=%s\\nld=%s\\nuser=%s\\noutside=%s\\n' \
               \"$cwd\" \"$PATH\" \"$HOME\" \"$TMPDIR\" \"$LD_LIBRARY_PATH\" \"${{USER:-}}\" \"$outside\" > '{}'\n\
             exec cat\n",
            outside.path().display(),
            out_file.display(),
        ),
    ];
    let jailer = JailerBuilder::new()
        .with_box_id(box_id.as_str())
        .with_layout(env.layout.clone())
        .with_preserved_fd(sync_r.as_raw_fd(), 3)
        .with_detach(false)
        .build_with(CompositeSandbox::with_linux_mode(
            LinuxSandboxMode::NativeLandlock,
        ))
        .unwrap();
    let plan = jailer
        .build_linux_spawn_plan(Path::new(sh_bin), &args, false)
        .unwrap()
        .expect("native Landlock must produce LinuxSpawnPlan");
    assert!(plan.native_landlock);
    assert!(plan.landlock_ruleset_fd.is_some());
    assert!(plan.clear_env);
    assert!(plan.chdir_root);
    assert!(plan.set_pdeathsig);
    assert!(plan.new_session);
    assert!(plan.unshare_ipc_uts);
    assert!(plan.drop_caps);

    let stderr_file = File::create(env.layout.stderr_file_path()).unwrap();
    let NoForkOutcome::Spawned { pid, stdin_write } =
        spawn_no_fork(&plan, &stderr_file).expect("native Landlock clone3 spawn must succeed")
    else {
        panic!("expected NoForkOutcome::Spawned on Linux 5.7+");
    };
    drop(plan);
    drop(sync_r);

    let report = wait_for_file(&out_file, Duration::from_secs(5));
    let comm_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if comm.trim() == "cat" {
            break;
        }
        assert!(
            Instant::now() < comm_deadline,
            "timed out waiting for exec cat in child {pid}; last comm={comm:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let status_text = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fd_entries: Vec<i32> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .collect();
    let leaked_sentinel_fds: Vec<(i32, PathBuf)> = fd_entries
        .iter()
        .filter_map(|&fd| {
            let target = fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
            (target == sentinel_target).then_some((fd, target))
        })
        .collect();
    let watchdog_fds: Vec<i32> = fd_entries
        .iter()
        .copied()
        .filter(|&fd| {
            fs::read_link(format!("/proc/{pid}/fd/{fd}"))
                .ok()
                .as_deref()
                == Some(expected_fd3_target.as_path())
        })
        .collect();
    let actual_fd3_target = fs::read_link(format!("/proc/{pid}/fd/3")).ok();

    // Verify at the kernel level while the child is still alive that it closed
    // the sentinel write end (non-blocking read returns EOF == 0).
    drop(sentinel_w);
    let sentinel_eof_res = read_nonblock_eof(&sentinel_r);

    // Release `exec cat` waiting on stdin (fd 0).
    drop(stdin_write);
    drop(sync_w);
    drop(sentinel_r);
    let exit_status = waitpid_exit(pid);
    assert!(
        libc::WIFEXITED(exit_status) && libc::WEXITSTATUS(exit_status) == 0,
        "native Landlock child failed: status={exit_status}, stderr={}",
        fs::read_to_string(env.layout.stderr_file_path()).unwrap_or_default()
    );

    // 1. Verify NoNewPrivs == 1 and CapEff == 0.
    let nnp = status_text
        .lines()
        .find_map(|l| l.strip_prefix("NoNewPrivs:"))
        .map(str::trim)
        .expect("NoNewPrivs in /proc/<pid>/status");
    assert_eq!(nnp, "1", "NoNewPrivs must be 1");
    let cap_eff = status_text
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .map(str::trim)
        .expect("CapEff in /proc/<pid>/status");
    assert_eq!(cap_eff, "0000000000000000", "CapEff must be zeroed");

    // 2. Verify setsid(): child is session leader (sid == pid) and pgroup leader (pgid == pid).
    let (parsed_pid, pgid, sid) = parse_stat_pgid_sid(&stat_text);
    assert_eq!(parsed_pid, pid);
    assert_eq!(sid, pid as i32, "native child must run in its own session");
    assert_eq!(pgid, pid as i32, "native child must be pgroup leader");

    // 3. Verify extra non-CLOEXEC host FDs are closed by pipe inode and EOF (not FD number,
    //    because uutils cat opens internal splice pipes on free low descriptors such as 4/5),
    //    and verify watchdog fd 3 is preserved.
    assert!(
        leaked_sentinel_fds.is_empty(),
        "non-CLOEXEC sentinel pipe ({sentinel_target:?}) leaked into native child: {leaked_sentinel_fds:?} (open fds: {fd_entries:?})"
    );
    assert_eq!(
        sentinel_eof_res.expect("non-blocking read on sentinel_r"),
        0,
        "child must have closed sentinel write end before exec (expected EOF)"
    );
    assert!(
        fd_entries.contains(&3),
        "watchdog fd 3 must be preserved in native child: {fd_entries:?}"
    );
    assert_eq!(
        actual_fd3_target.as_deref(),
        Some(expected_fd3_target.as_path()),
        "fd 3 in native child must refer to the watchdog pipe"
    );
    assert_eq!(
        watchdog_fds,
        vec![3],
        "watchdog pipe ({expected_fd3_target:?}) must appear exclusively on fd 3 (open fds: {fd_entries:?})"
    );

    // 4. Verify chdir("/"), minimal env, and Landlock blocking outside-box read.
    let mut kv = std::collections::HashMap::new();
    for line in report.lines() {
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k, v);
        }
    }
    assert_eq!(kv.get("cwd").copied(), Some("/"));
    assert_eq!(
        kv.get("path").copied(),
        Some("/usr/bin:/bin:/usr/sbin:/sbin")
    );
    assert_eq!(kv.get("home").copied(), Some("/root"));
    assert_eq!(kv.get("user").copied(), Some(""));
    assert_eq!(
        kv.get("tmpdir").copied(),
        Some(env.layout.tmp_dir().to_string_lossy().as_ref())
    );
    assert_eq!(
        kv.get("outside").copied(),
        Some("denied"),
        "Landlock must block reading files outside the allowlist"
    );
}

#[test]
fn native_landlock_command_pre_exec_enforces_isolation_and_reports_exec_error() {
    use crate::jailer::CompositeSandbox;
    use crate::jailer::sandbox::LinuxSandboxMode;

    if !crate::jailer::landlock::is_native_landlock_supported() {
        eprintln!(
            "skipping native_landlock_command_pre_exec_enforces_isolation_and_reports_exec_error: {}",
            crate::jailer::landlock::native_landlock_unavailable_reason()
        );
        return;
    }

    let ensure_fd_at_least = |fd: OwnedFd, min_fd: RawFd| -> OwnedFd {
        if fd.as_raw_fd() >= min_fd {
            fd
        } else {
            let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min_fd) };
            assert!(
                duped >= min_fd,
                "fcntl(F_DUPFD_CLOEXEC, {min_fd}) failed: {}",
                std::io::Error::last_os_error()
            );
            unsafe { OwnedFd::from_raw_fd(duped) }
        }
    };

    // (a) Exec-error channel must remain open through pre_exec so spawn() returns Err synchronously,
    //     even when preserving target fd 3, a higher target fd 7, and a target slot already
    //     occupied by an unrelated parent FIFO (must return NotFound, never ResourceBusy).
    let err_env = TestEnv::new("native-pre-exec-err");
    let (err_wd_r, err_wd_w) = pipe_no_cloexec();
    let (err_hi_r, err_hi_w) = pipe_no_cloexec();
    let (err_occ_r_raw, err_occ_w) = pipe_no_cloexec();
    let err_occ_r = ensure_fd_at_least(err_occ_r_raw, 8);
    let err_occ_fd = err_occ_r.as_raw_fd();
    assert_ne!(err_wd_r.as_raw_fd(), err_occ_fd);
    let err_jailer = JailerBuilder::new()
        .with_box_id(err_env.box_id.as_str())
        .with_layout(err_env.layout.clone())
        .with_preserved_fd(err_wd_r.as_raw_fd(), 3)
        .with_preserved_fd(err_hi_r.as_raw_fd(), 7)
        .with_preserved_fd(err_wd_r.as_raw_fd(), err_occ_fd)
        .with_detach(false)
        .build_with(CompositeSandbox::with_linux_mode(
            LinuxSandboxMode::NativeLandlock,
        ))
        .unwrap();
    // Place `missing_bin` in a dedicated read-only directory disjoint from
    // writable box directories (logs/sockets/tmp) so B3 overlap checks allow
    // building the command and execve reports ENOENT synchronously.
    let missing_dir = err_env._home.path().join("ro-bin");
    fs::create_dir_all(&missing_dir).unwrap();
    let missing_bin = missing_dir.join("nonexistent-shim-bin");
    let mut err_cmd = err_jailer
        .try_command_with_cgroup(&missing_bin, &[], false)
        .expect("try_command_with_cgroup must build command");
    let spawn_err = err_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect_err("Command::spawn() must synchronously report exec failure via error pipe");
    assert_eq!(spawn_err.kind(), std::io::ErrorKind::NotFound);
    drop((err_wd_r, err_wd_w, err_hi_r, err_hi_w, err_occ_r, err_occ_w));

    // (a2) If a `source == target` FD is closed between `try_command_with_cgroup`
    //      and `spawn()` and its slot is reused by Rust's exec-error channel,
    //      spawn() must still fail synchronously (NotFound or ResourceBusy).
    let (reused_r_raw, reused_w) = pipe_no_cloexec();
    let reused_r = ensure_fd_at_least(reused_r_raw, 4);
    let reused_fd = reused_r.as_raw_fd();
    let reuse_jailer = JailerBuilder::new()
        .with_box_id(err_env.box_id.as_str())
        .with_layout(err_env.layout.clone())
        .with_preserved_fd(reused_fd, reused_fd)
        .with_detach(false)
        .build_with(CompositeSandbox::with_linux_mode(
            LinuxSandboxMode::NativeLandlock,
        ))
        .unwrap();
    let mut reuse_cmd = reuse_jailer
        .try_command_with_cgroup(&missing_bin, &[], false)
        .expect("try_command_with_cgroup must build command");
    drop(reused_r);
    let reuse_err = reuse_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect_err("spawn() must fail synchronously even when orig_source is dropped early");
    assert!(
        matches!(
            reuse_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ResourceBusy
        ),
        "unexpected error kind for early-dropped source==target fd: {reuse_err:?}"
    );
    drop(reused_w);

    // (b) Full isolation + non-O_CLOEXEC sentinel closed + fd 3 preserved + source==target preserved.
    let box_id = BoxIDMint::mint();
    let env = TestEnv::new(box_id.as_str());
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), b"secret-outside-box").unwrap();

    let (sentinel_r, sentinel_w) = pipe_no_cloexec();
    let sentinel_r_fd = sentinel_r.as_raw_fd();
    let sentinel_target =
        fs::read_link(format!("/proc/self/fd/{sentinel_r_fd}")).expect("readlink sentinel");
    let (wd_r, wd_w) = pipe_no_cloexec();
    let expected_fd3_target = fs::read_link(format!("/proc/self/fd/{}", wd_r.as_raw_fd())).unwrap();
    let (same_r_raw, same_w) = pipe_no_cloexec();
    let same_r = ensure_fd_at_least(same_r_raw, 4);
    let same_fd = same_r.as_raw_fd();
    let expected_same_target = fs::read_link(format!("/proc/self/fd/{same_fd}")).unwrap();
    let (occ_r_raw, occ_w) = pipe_no_cloexec();
    let occ_r = ensure_fd_at_least(occ_r_raw, same_fd + 1);
    let occ_fd = occ_r.as_raw_fd();
    assert_ne!(wd_r.as_raw_fd(), occ_fd);

    let out_file = env.layout.logs_dir().join("native_pre_exec_probe.txt");
    let sh_bin = if Path::new("/bin/sh").exists() {
        "/bin/sh"
    } else {
        "/usr/bin/sh"
    };
    let args = vec![
        "-c".to_string(),
        format!(
            "cwd=$(pwd)\n\
             if cat '{}' >/dev/null 2>&1; then outside=allowed; else outside=denied; fi\n\
             printf 'cwd=%s\\noutside=%s\\n' \"$cwd\" \"$outside\" > '{}'\n\
             exec cat\n",
            outside.path().display(),
            out_file.display(),
        ),
    ];

    let jailer = JailerBuilder::new()
        .with_box_id(box_id.as_str())
        .with_layout(env.layout.clone())
        .with_preserved_fd(wd_r.as_raw_fd(), 3)
        .with_preserved_fd(same_fd, same_fd)
        .with_preserved_fd(wd_r.as_raw_fd(), occ_fd)
        .with_detach(false)
        .build_with(CompositeSandbox::with_linux_mode(
            LinuxSandboxMode::NativeLandlock,
        ))
        .unwrap();
    let mut cmd = jailer
        .try_command_with_cgroup(Path::new(sh_bin), &args, false)
        .expect("try_command_with_cgroup must succeed");
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("native Landlock Command::spawn() must succeed");
    let pid = child.id();

    let report = wait_for_file(&out_file, Duration::from_secs(5));
    let comm_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if comm.trim() == "cat" {
            break;
        }
        assert!(
            Instant::now() < comm_deadline,
            "timed out waiting for exec cat in child {pid}; last comm={comm:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let status_text = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fd_entries: Vec<i32> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .collect();
    let leaked_sentinel_fds: Vec<(i32, PathBuf)> = fd_entries
        .iter()
        .filter_map(|&fd| {
            let target = fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
            (target == sentinel_target).then_some((fd, target))
        })
        .collect();
    let actual_fd3_target = fs::read_link(format!("/proc/{pid}/fd/3")).ok();
    let actual_same_target = fs::read_link(format!("/proc/{pid}/fd/{same_fd}")).ok();
    let actual_occ_target = fs::read_link(format!("/proc/{pid}/fd/{occ_fd}")).ok();

    // Verify at the kernel level while the child is still alive that it closed
    // the sentinel write end (non-blocking read returns EOF == 0).
    drop(sentinel_w);
    let sentinel_eof_res = read_nonblock_eof(&sentinel_r);

    drop(child.stdin.take());
    drop((wd_r, wd_w, same_r, same_w, occ_r, occ_w, sentinel_r));
    assert!(child.wait().unwrap().success());

    let nnp = status_text
        .lines()
        .find_map(|l| l.strip_prefix("NoNewPrivs:"))
        .map(str::trim)
        .expect("NoNewPrivs in /proc/<pid>/status");
    assert_eq!(nnp, "1");
    let cap_eff = status_text
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .map(str::trim)
        .expect("CapEff in /proc/<pid>/status");
    assert_eq!(cap_eff, "0000000000000000");

    let (parsed_pid, pgid, sid) = parse_stat_pgid_sid(&stat_text);
    assert_eq!(parsed_pid, pid);
    assert_eq!(sid, pid as i32);
    assert_eq!(pgid, pid as i32);

    assert!(
        leaked_sentinel_fds.is_empty(),
        "non-CLOEXEC sentinel pipe ({sentinel_target:?}) leaked: {leaked_sentinel_fds:?} (open fds: {fd_entries:?})"
    );
    assert_eq!(
        sentinel_eof_res.expect("non-blocking read on sentinel_r"),
        0,
        "child must have closed sentinel write end before exec (expected EOF)"
    );
    assert_eq!(
        actual_fd3_target.as_deref(),
        Some(expected_fd3_target.as_path())
    );
    assert_eq!(
        actual_same_target.as_deref(),
        Some(expected_same_target.as_path()),
        "source == target preserved fd {same_fd} must survive CLOSE_RANGE_CLOEXEC"
    );
    assert_eq!(
        actual_occ_target.as_deref(),
        Some(expected_fd3_target.as_path()),
        "pre-existing parent FIFO target fd {occ_fd} must be safely replaced by watchdog pipe"
    );
    assert!(
        report.lines().any(|line| line == "cwd=/")
            && report.lines().any(|line| line == "outside=denied"),
        "unexpected probe report: {report:?}"
    );
}

fn read_nonblock_eof(read_fd: &OwnedFd) -> std::io::Result<isize> {
    let fd = read_fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = [0u8; 1];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return if n < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(n)
        };
    }
}
