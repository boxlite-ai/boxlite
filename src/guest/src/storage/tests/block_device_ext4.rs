use super::*;
use nix::errno::Errno;

#[test]
fn ext4_mount_options_covers_filesystem_flags_and_writeback() {
    let rw = MsFlags::MS_NOATIME | MsFlags::MS_NODIRATIME;
    let ro = rw | MsFlags::MS_RDONLY;
    let expected = Some("commit=60,data=writeback");

    for fs in [Filesystem::Ext4, Filesystem::Unspecified] {
        assert_eq!(ext4_mount_options(fs, rw, true), expected);
        assert_eq!(ext4_mount_options(fs, rw, false), None);
        assert_eq!(ext4_mount_options(fs, ro, true), None);
        assert_eq!(ext4_mount_options(fs, ro, false), None);
    }
}

#[test]
fn mount_with_einval_fallback_succeeds_without_retry() {
    let mut calls = Vec::new();
    let res = mount_with_einval_fallback(Some("data=writeback"), |opts| {
        calls.push(opts.map(str::to_owned));
        Ok(())
    });
    assert_eq!(res, Ok(()));
    assert_eq!(calls, vec![Some("data=writeback".to_string())]);
}

#[test]
fn mount_with_einval_fallback_retries_with_none_on_einval() {
    let mut calls = Vec::new();
    let res = mount_with_einval_fallback(Some("data=writeback"), |opts| {
        calls.push(opts.map(str::to_owned));
        if opts.is_some() {
            Err(Errno::EINVAL)
        } else {
            Ok(())
        }
    });
    assert_eq!(res, Ok(()));
    assert_eq!(calls, vec![Some("data=writeback".to_string()), None]);
}

#[test]
fn mount_with_einval_fallback_does_not_retry_without_options_or_other_errors() {
    let mut none_calls = 0;
    let res = mount_with_einval_fallback(None, |_| {
        none_calls += 1;
        Err(Errno::EINVAL)
    });
    assert_eq!(res, Err(Errno::EINVAL));
    assert_eq!(none_calls, 1);

    let mut eperm_calls = 0;
    let res = mount_with_einval_fallback(Some("data=writeback"), |_| {
        eperm_calls += 1;
        Err(Errno::EPERM)
    });
    assert_eq!(res, Err(Errno::EPERM));
    assert_eq!(eperm_calls, 1);
}

#[test]
fn mount_returns_storage_error_when_device_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let missing_dev = dir.path().join("nonexistent-vda");
    let mount_point = dir.path().join("mnt");

    let err = BlockDeviceMount::mount(&missing_dev, &mount_point, Filesystem::Ext4, false, false)
        .unwrap_err();
    assert!(matches!(
        err,
        boxlite_shared::errors::BoxliteError::Storage(ref msg)
            if msg.contains("Block device not found")
    ));
}
