use super::*;
use std::fs;
use tempfile::TempDir;

fn test_cache_key(binary_name: &str, runtime_dir: Option<&str>) -> BinaryCacheKey {
    BinaryCacheKey {
        binary_name: binary_name.to_owned(),
        runtime_dir: runtime_dir.map(str::to_owned),
        #[cfg(target_os = "macos")]
        dyld_library_path: None,
        #[cfg(target_os = "macos")]
        dyld_fallback_library_path: None,
        #[cfg(target_os = "linux")]
        ld_library_path: None,
    }
}

#[test]
fn cache_hit_resolves_only_once() {
    let cache = BinaryPathCache::default();
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("boxlite-shim");
    fs::write(&bin, "shim").unwrap();

    let key = test_cache_key("boxlite-shim", Some("/rt"));
    let mut calls = 0;
    let first = cache
        .get_or_resolve_with(key.clone(), || {
            calls += 1;
            Ok(bin.clone())
        })
        .unwrap();
    let second = cache
        .get_or_resolve_with(key, || {
            calls += 1;
            Ok(dir.path().join("other"))
        })
        .unwrap();

    assert_eq!(first, bin);
    assert_eq!(second, bin);
    assert_eq!(calls, 1);
}

#[test]
fn cache_invalidates_when_cached_file_is_removed() {
    let cache = BinaryPathCache::default();
    let dir = TempDir::new().unwrap();
    let bin1 = dir.path().join("shim-1");
    let bin2 = dir.path().join("shim-2");
    fs::write(&bin1, "v1").unwrap();
    fs::write(&bin2, "v2").unwrap();

    let key = test_cache_key("boxlite-shim", Some("/rt"));
    let first = cache
        .get_or_resolve_with(key.clone(), || Ok(bin1.clone()))
        .unwrap();
    assert_eq!(first, bin1);

    fs::remove_file(&bin1).unwrap();
    let second = cache.get_or_resolve_with(key, || Ok(bin2.clone())).unwrap();
    assert_eq!(second, bin2);
}

#[test]
fn cache_removes_stale_entry_on_error_and_does_not_cache_errors() {
    let cache = BinaryPathCache::default();
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("boxlite-shim");
    fs::write(&bin, "shim").unwrap();

    let key = test_cache_key("boxlite-shim", Some("/rt"));
    assert_eq!(
        cache
            .get_or_resolve_with(key.clone(), || Ok(bin.clone()))
            .unwrap(),
        bin
    );

    fs::remove_file(&bin).unwrap();
    let err = cache
        .get_or_resolve_with(key.clone(), || Err(BoxliteError::Engine("missing".into())))
        .unwrap_err();
    assert!(err.to_string().contains("missing"));
    assert!(cache.entries.read().get(&key).is_none());

    fs::write(&bin, "shim-recreated").unwrap();
    let resolved = cache.get_or_resolve_with(key, || Ok(bin.clone())).unwrap();
    assert_eq!(resolved, bin);
}

#[test]
fn cache_isolates_different_env_keys() {
    let cache = BinaryPathCache::default();
    let dir1 = TempDir::new().unwrap();
    let dir2 = TempDir::new().unwrap();
    let bin1 = dir1.path().join("boxlite-shim");
    let bin2 = dir2.path().join("boxlite-shim");
    fs::write(&bin1, "1").unwrap();
    fs::write(&bin2, "2").unwrap();

    let key1 = test_cache_key("boxlite-shim", Some("/rt-a"));
    let key2 = test_cache_key("boxlite-shim", Some("/rt-b"));

    assert_eq!(
        cache
            .get_or_resolve_with(key1.clone(), || Ok(bin1.clone()))
            .unwrap(),
        bin1
    );
    assert_eq!(
        cache
            .get_or_resolve_with(key2.clone(), || Ok(bin2.clone()))
            .unwrap(),
        bin2
    );
    assert_eq!(
        cache
            .get_or_resolve_with(key1, || unreachable!("key1 cached"))
            .unwrap(),
        bin1
    );
    assert_eq!(
        cache
            .get_or_resolve_with(key2, || unreachable!("key2 cached"))
            .unwrap(),
        bin2
    );
}
