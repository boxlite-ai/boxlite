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

#[test]
fn cache_key_from_lookup_reads_runtime_and_platform_library_env_vars() {
    let mut seen_vars = Vec::new();
    let key = BinaryCacheKey::from_lookup("boxlite-shim", |name| {
        seen_vars.push(name.to_owned());
        match name {
            "BOXLITE_RUNTIME_DIR" => Some("/custom/runtime".to_owned()),
            #[cfg(target_os = "macos")]
            "DYLD_LIBRARY_PATH" => Some("/dyld/primary".to_owned()),
            #[cfg(target_os = "macos")]
            "DYLD_FALLBACK_LIBRARY_PATH" => Some("/dyld/fallback".to_owned()),
            #[cfg(target_os = "linux")]
            "LD_LIBRARY_PATH" => Some("/ld/library".to_owned()),
            _ => None,
        }
    });

    assert_eq!(key.binary_name, "boxlite-shim");
    assert_eq!(key.runtime_dir.as_deref(), Some("/custom/runtime"));

    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            seen_vars,
            vec![
                "BOXLITE_RUNTIME_DIR",
                "DYLD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
        );
        assert_eq!(key.dyld_library_path.as_deref(), Some("/dyld/primary"));
        assert_eq!(
            key.dyld_fallback_library_path.as_deref(),
            Some("/dyld/fallback")
        );
    }

    #[cfg(target_os = "linux")]
    {
        assert_eq!(seen_vars, vec!["BOXLITE_RUNTIME_DIR", "LD_LIBRARY_PATH"]);
        assert_eq!(key.ld_library_path.as_deref(), Some("/ld/library"));
    }
}

#[test]
fn cache_with_finder_from_cache_key_respects_search_order_and_caches_hit() {
    let cache = BinaryPathCache::default();
    let dir1 = TempDir::new().unwrap();
    let dir2 = TempDir::new().unwrap();
    let bin1 = dir1.path().join("boxlite-shim");
    let bin2 = dir2.path().join("boxlite-shim");
    fs::write(&bin1, "first").unwrap();
    fs::write(&bin2, "second").unwrap();

    let runtime_dirs = format!("{}:{}", dir1.path().display(), dir2.path().display());
    let key = BinaryCacheKey::from_lookup("boxlite-shim", |name| match name {
        "BOXLITE_RUNTIME_DIR" => Some(runtime_dirs.clone()),
        _ => None,
    });

    let mut resolve_calls = 0;
    let first = cache
        .get_or_resolve_with(key.clone(), || {
            resolve_calls += 1;
            RuntimeBinaryFinder::from_cache_key(&key).find("boxlite-shim")
        })
        .unwrap();
    assert_eq!(first, bin1);
    assert_eq!(resolve_calls, 1);

    let second = cache
        .get_or_resolve_with(key.clone(), || {
            resolve_calls += 1;
            RuntimeBinaryFinder::from_cache_key(&key).find("boxlite-shim")
        })
        .unwrap();
    assert_eq!(second, bin1);
    assert_eq!(resolve_calls, 1);

    fs::remove_file(&bin1).unwrap();
    let third = cache
        .get_or_resolve_with(key.clone(), || {
            resolve_calls += 1;
            RuntimeBinaryFinder::from_cache_key(&key).find("boxlite-shim")
        })
        .unwrap();
    assert_eq!(third, bin2);
    assert_eq!(resolve_calls, 2);
}

#[test]
fn cache_error_does_not_remove_concurrently_inserted_newer_entry() {
    let cache = BinaryPathCache::default();
    let dir = TempDir::new().unwrap();
    let stale_bin = dir.path().join("stale-shim");
    let newer_bin = dir.path().join("newer-shim");
    fs::write(&stale_bin, "stale").unwrap();
    fs::write(&newer_bin, "newer").unwrap();

    let key = test_cache_key("boxlite-shim", Some("/rt"));
    assert_eq!(
        cache
            .get_or_resolve_with(key.clone(), || Ok(stale_bin.clone()))
            .unwrap(),
        stale_bin
    );

    fs::remove_file(&stale_bin).unwrap();
    let err = cache
        .get_or_resolve_with(key.clone(), || {
            // Simulate another thread resolving and caching a newer valid entry
            // before this failed resolver returns.
            cache.entries.write().insert(key.clone(), newer_bin.clone());
            Err(BoxliteError::Engine("stale lookup failed".into()))
        })
        .unwrap_err();
    assert!(err.to_string().contains("stale lookup failed"));
    assert_eq!(cache.entries.read().get(&key), Some(&newer_bin));

    let cached = cache
        .get_or_resolve_with(key, || unreachable!("newer entry should remain cached"))
        .unwrap();
    assert_eq!(cached, newer_bin);
}
