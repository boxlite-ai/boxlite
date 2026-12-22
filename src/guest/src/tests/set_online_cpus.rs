// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! `set_online_cpus_at` against fake sysfs trees: its time bound and its
//! mapping of failures to gRPC codes.

use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

use tonic::Status;

use super::{set_online_cpus_at, SetOnlineCpusError, SET_ONLINE_CPUS_TIMEOUT};

/// A fake sysfs CPU directory with CPUs 0-1, where writing CPU 1's
/// `online` file blocks like onlining a CPU the host has not granted.
fn blocking_cpu_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("present"), "0-1\n").unwrap();
    std::fs::create_dir(root.path().join("cpu1")).unwrap();
    // Opening a FIFO for writing blocks until a reader opens it.
    nix::unistd::mkfifo(
        &root.path().join("cpu1/online"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    root
}

#[test]
fn set_online_cpus_gives_up_on_a_blocked_write() {
    let root = blocking_cpu_root();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let resize = Arc::new(Semaphore::new(1));
    let started = std::time::Instant::now();
    // Count 1 reads CPU 1's state to offline it; that open never returns.
    let error = runtime
        .block_on(set_online_cpus_at(
            Arc::clone(&resize),
            root.path().into(),
            1,
            Duration::from_millis(100),
        ))
        .unwrap_err();
    assert!(
        matches!(error, SetOnlineCpusError::TimedOut(_)),
        "{error:?}"
    );
    assert_eq!(Status::from(error).code(), tonic::Code::DeadlineExceeded);
    assert!(started.elapsed() < Duration::from_secs(5));
    let busy = runtime
        .block_on(set_online_cpus_at(
            Arc::clone(&resize),
            root.path().into(),
            2,
            Duration::from_millis(100),
        ))
        .unwrap_err();
    assert_eq!(Status::from(busy).code(), tonic::Code::Unavailable);
    // Release the blocked read with an invalid byte so it exits before a
    // second visit to the fake online file.
    let online = root.path().join("cpu1/online");
    let writer = std::thread::spawn({
        let online = online.clone();
        move || std::fs::write(online, [0xff]).unwrap()
    });
    let completed = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), resize.clone().acquire_owned()).await
    });
    drop(completed.expect("the blocking read never ended").unwrap());
    writer.join().unwrap();
    std::fs::remove_file(&online).unwrap();
    std::fs::write(online, "0\n").unwrap();
    let online = runtime
        .block_on(set_online_cpus_at(
            resize,
            root.path().into(),
            1,
            SET_ONLINE_CPUS_TIMEOUT,
        ))
        .unwrap();
    assert_eq!(online, [0]);
}

#[tokio::test]
async fn set_online_cpus_maps_a_bad_count_to_invalid_argument() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("present"), "0\n").unwrap();
    let error = set_online_cpus_at(
        Arc::new(Semaphore::new(1)),
        root.path().into(),
        2,
        SET_ONLINE_CPUS_TIMEOUT,
    )
    .await
    .unwrap_err();
    assert_eq!(Status::from(error).code(), tonic::Code::InvalidArgument);
    let online = set_online_cpus_at(
        Arc::new(Semaphore::new(1)),
        root.path().into(),
        1,
        SET_ONLINE_CPUS_TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(online, [0]);
}

#[tokio::test]
async fn cpu_retry_rejects_delayed_topology_and_quota_writes() {
    use super::GuestServer;
    use crate::layout::GuestLayout;
    use boxlite_shared::{CpuResourcesRequest, Guest};
    use std::sync::atomic::Ordering::Relaxed;
    use tonic::Request;

    let root = tempfile::tempdir().unwrap();
    let server = GuestServer::new(GuestLayout::with_base(root.path()));
    // There is no container here. Even a failed observation invalidates
    // writes that have yet to reach the service.
    let observe = || server.cpu_resources(Request::new(CpuResourcesRequest::default()));
    let _ = observe().await;
    let revision = server.cpu_revision.load(Relaxed);
    assert_ne!(revision, 0);
    let _ = observe().await;
    for (online_count, quota_us) in [(Some(2), None), (None, Some(200000))] {
        let err = server
            .cpu_resources(Request::new(CpuResourcesRequest {
                revision,
                online_count,
                quota_us,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Aborted);
    }
}
