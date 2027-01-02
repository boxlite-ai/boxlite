//! Additive C ABI for guarded Cloud proxy management.

use std::{ffi::CString, os::raw::c_char, ptr};

use boxlite::{BoxliteError, BoxliteResult, ProxyCredential, ProxyCredentialChange, ProxyMutation};

use crate::{
    CBoxliteError, CBoxliteRuntime,
    error::{BoxliteErrorCode, error_to_code, null_pointer_error, write_error},
    util::{c_str_to_string, ensure_runtime_live},
};

fn complete(result: BoxliteResult<()>, out_error: *mut CBoxliteError) -> BoxliteErrorCode {
    match result {
        Ok(()) => BoxliteErrorCode::Ok,
        Err(error) => {
            let code = error_to_code(&error);
            unsafe { write_error(out_error, error) };
            code
        }
    }
}

unsafe fn optional_string(value: *const c_char) -> BoxliteResult<Option<String>> {
    (!value.is_null())
        .then(|| unsafe { c_str_to_string(value) })
        .transpose()
}

unsafe fn credential(
    username: *const c_char,
    password: *const c_char,
) -> BoxliteResult<Option<ProxyCredential>> {
    if username.is_null() && password.is_null() {
        return Ok(None);
    }
    if username.is_null() || password.is_null() {
        return Err(BoxliteError::InvalidArgument(
            "proxy username and password must be supplied together".into(),
        ));
    }
    let username = unsafe { c_str_to_string(username) }?;
    let password = unsafe { c_str_to_string(password) }?;
    ProxyCredential::new(username, password).map(Some)
}

fn json_string(value: &impl serde::Serialize) -> BoxliteResult<*mut c_char> {
    let json = serde_json::to_vec(value)
        .map_err(|_| BoxliteError::Internal("serialize public proxy response".into()))?;
    CString::new(json)
        .map(CString::into_raw)
        .map_err(|_| BoxliteError::Internal("invalid public proxy response".into()))
}

/// Read a public registry item, or list when name is NULL.
/// Free returned JSON with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_read(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| unsafe {
        let out_json = out_json
            .as_mut()
            .ok_or_else(|| null_pointer_error("out_json"))?;
        *out_json = ptr::null_mut();
        let runtime = runtime
            .as_ref()
            .ok_or_else(|| null_pointer_error("runtime"))?;
        ensure_runtime_live(&runtime.liveness, "read outbound proxies")?;
        let registry = runtime.runtime.outbound_proxies()?;
        *out_json = match optional_string(name)? {
            Some(name) => json_string(&runtime.tokio_rt.block_on(registry.get(&name))?)?,
            None => json_string(&runtime.tokio_rt.block_on(registry.list())?)?,
        };
        Ok(())
    })();
    complete(result, out_error)
}

unsafe fn mutate_registry(
    runtime: *mut CBoxliteRuntime,
    out: *mut *mut c_char,
    mutate: impl FnOnce(&CBoxliteRuntime, boxlite::OutboundProxyHandle) -> BoxliteResult<ProxyMutation>,
) -> BoxliteResult<()> {
    let out = unsafe { out.as_mut() }.ok_or_else(|| null_pointer_error("out"))?;
    *out = ptr::null_mut();
    let runtime = unsafe { runtime.as_ref() }.ok_or_else(|| null_pointer_error("runtime"))?;
    ensure_runtime_live(&runtime.liveness, "modify outbound proxies")?;
    *out = json_string(&mutate(runtime, runtime.runtime.outbound_proxies()?)?)?;
    Ok(())
}

/// Register an endpoint. Username and password must both be NULL or both be set.
/// Free returned JSON with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_create(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    url: *const c_char,
    username: *const c_char,
    password: *const c_char,
    out: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = unsafe {
        mutate_registry(runtime, out, |runtime, registry| {
            let name = c_str_to_string(name)?;
            let url = c_str_to_string(url)?;
            let credential = credential(username, password)?;
            runtime
                .tokio_rt
                .block_on(registry.create(&name, &url, credential.as_ref()))
        })
    };
    complete(result, out_error)
}

/// PATCH the registration returned by GET. To keep a login, omit both
/// credential fields. To replace it, supply both fields and the intended URL.
/// Free returned JSON with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_update(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    registration_id: *const c_char,
    url: *const c_char,
    username: *const c_char,
    password: *const c_char,
    clear_credential: u8,
    out: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = unsafe {
        mutate_registry(runtime, out, |runtime, registry| {
            let name = c_str_to_string(name)?;
            let id = c_str_to_string(registration_id)?;
            let url = optional_string(url)?;
            if clear_credential > 1 {
                return Err(BoxliteError::InvalidArgument(
                    "clear_credential must be 0 or 1".into(),
                ));
            }
            let change = ProxyCredentialChange::from_options(
                credential(username, password)?,
                clear_credential == 1,
            )?;
            runtime
                .tokio_rt
                .block_on(registry.update(&name, &id, url.as_deref(), change))
        })
    };
    complete(result, out_error)
}

/// Retry a delete with the original registration ID, even if the name is reused.
/// Free returned JSON with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_delete(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    registration_id: *const c_char,
    out: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = unsafe {
        mutate_registry(runtime, out, |runtime, registry| {
            let name = c_str_to_string(name)?;
            let id = c_str_to_string(registration_id)?;
            runtime.tokio_rt.block_on(registry.remove(&name, &id))
        })
    };
    complete(result, out_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite::ProxyMutationState;
    use std::sync::Arc;
    extern "C" fn created(_: *mut crate::CBoxHandle, _: *mut CBoxliteError, _: *mut c_void) {}
    use crate::event_queue::EventQueue;
    use crate::runtime::{RuntimeLiveness, create_tokio_runtime};
    use std::ffi::c_void;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    extern "C" fn shutdown_completed(_: *mut CBoxliteError, _: *mut c_void) {}

    #[test]
    fn managed_outbound_selection_copies_inputs_and_rejects_invalid_overrides() {
        unsafe {
            let mut opts = ptr::null_mut();
            assert_eq!(
                crate::boxlite_options_new(c"alpine".as_ptr(), &mut opts, ptr::null_mut()),
                BoxliteErrorCode::Ok
            );
            for (name, udp) in [
                (c"".as_ptr(), ptr::null()),
                (c"\xff".as_ptr(), ptr::null()),
                (ptr::null(), c"blocked".as_ptr()),
                (c"office".as_ptr(), c"other".as_ptr()),
            ] {
                assert_eq!(
                    crate::boxlite_options_set_outbound_proxy(opts, name, udp),
                    BoxliteErrorCode::InvalidArgument
                );
                assert!(matches!(&(*opts).proxy, Some(Err(_))));
            }
            let mut name = *b"office\0";
            assert_eq!(
                crate::boxlite_options_set_outbound_proxy(
                    opts,
                    name.as_ptr().cast(),
                    c"proxy".as_ptr()
                ),
                BoxliteErrorCode::Ok
            );
            name.fill(0);
            let selection = (*opts).proxy.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(selection.name.as_deref(), Some("office"));
            assert_eq!(selection.udp, Some(boxlite::OutboundUdpMode::Proxy));
            crate::boxlite_options_set_checkpoint(opts, c"saved".as_ptr());
            assert!((*opts).validate_checkpoint().is_err());
            crate::boxlite_options_free(opts);
        }
    }

    #[test]
    fn managed_outbound_creation_copies_the_entire_registration_id() {
        let id = c"4071a5f8-fa8d-436e-a628-2f69c0ef491a";
        let result = json_string(&ProxyMutation {
            state: ProxyMutationState::Accepted,
            http_status: Some(201),
            registration_id: Some(id.to_str().unwrap().to_owned()),
        })
        .unwrap();
        let json = unsafe { CString::from_raw(result) };
        let receipt: serde_json::Value = serde_json::from_slice(json.as_bytes()).unwrap();
        assert_eq!(receipt["registration_id"], id.to_str().unwrap());
    }

    #[test]
    fn c_managed_outbound_requires_paired_credentials() {
        let mut runtime = CBoxliteRuntime {
            runtime: boxlite::BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
                "https://127.0.0.1:1",
            ))
            .unwrap(),
            tokio_rt: create_tokio_runtime().unwrap(),
            liveness: Arc::new(RuntimeLiveness::new()),
            queue: Arc::new(EventQueue::new()),
        };
        let mut outcome = ptr::null_mut();
        let name = c"office".as_ptr();
        let url = c"https://proxy.example".as_ptr();
        let id = c"4071a5f8-fa8d-436e-a628-2f69c0ef491a".as_ptr();
        let user = c"test".as_ptr();
        let pass = c"fixture".as_ptr();
        unsafe {
            assert!(credential(ptr::null(), ptr::null()).unwrap().is_none());
            assert!(credential(user, pass).unwrap().is_some());
            for (u, p) in [(ptr::null(), pass), (user, ptr::null())] {
                let create = boxlite_outbound_proxy_create(
                    &mut runtime,
                    name,
                    url,
                    u,
                    p,
                    &mut outcome,
                    ptr::null_mut(),
                );
                let update = boxlite_outbound_proxy_update(
                    &mut runtime,
                    name,
                    id,
                    url,
                    u,
                    p,
                    0,
                    &mut outcome,
                    ptr::null_mut(),
                );
                assert_eq!([create, update], [BoxliteErrorCode::InvalidArgument; 2]);
            }
        }
    }

    #[test]
    fn c_managed_outbound_fails_after_runtime_shutdown_without_dispatch() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("https://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let tokio_rt = create_tokio_runtime().unwrap();
        let listener = {
            let _guard = tokio_rt.enter();
            tokio::net::TcpListener::from_std(listener).unwrap()
        };
        let accepted = Arc::new(AtomicUsize::new(0));
        let observed = accepted.clone();
        let observer = tokio_rt.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                observed.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });
        let mut runtime = CBoxliteRuntime {
            runtime: boxlite::BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(origin))
                .unwrap(),
            tokio_rt,
            liveness: Arc::new(RuntimeLiveness::new()),
            queue: Arc::new(EventQueue::new()),
        };
        let mut options = ptr::null_mut();
        let mut json = ptr::null_mut();
        let mut outcome = ptr::null_mut();

        let name = c"build-egress".as_ptr();
        let registration = c"4071a5f8-fa8d-436e-a628-2f69c0ef491a".as_ptr();
        let endpoint = c"https://proxy.example".as_ptr();
        let statuses = unsafe {
            assert_eq!(
                crate::boxlite_options_new(
                    c"alpine:latest".as_ptr(),
                    &mut options,
                    ptr::null_mut()
                ),
                BoxliteErrorCode::Ok
            );
            assert_eq!(
                crate::boxlite_runtime_shutdown(
                    &mut runtime,
                    0,
                    Some(shutdown_completed),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                BoxliteErrorCode::Ok
            );
            for proxy in [ptr::null(), name] {
                assert_eq!(
                    crate::boxlite_options_set_outbound_proxy(options, proxy, ptr::null()),
                    BoxliteErrorCode::Ok
                );
                assert_eq!(
                    crate::boxlite_create_box(
                        &mut runtime,
                        options,
                        Some(created),
                        ptr::null_mut(),
                        ptr::null_mut()
                    ),
                    BoxliteErrorCode::Stopped
                );
            }
            let statuses = [
                boxlite_outbound_proxy_read(&mut runtime, name, &mut json, ptr::null_mut()),
                boxlite_outbound_proxy_create(
                    &mut runtime,
                    name,
                    endpoint,
                    ptr::null(),
                    ptr::null(),
                    &mut outcome,
                    ptr::null_mut(),
                ),
                boxlite_outbound_proxy_update(
                    &mut runtime,
                    name,
                    registration,
                    endpoint,
                    ptr::null(),
                    ptr::null(),
                    0,
                    &mut outcome,
                    ptr::null_mut(),
                ),
                boxlite_outbound_proxy_delete(
                    &mut runtime,
                    name,
                    registration,
                    &mut outcome,
                    ptr::null_mut(),
                ),
            ];
            crate::boxlite_options_free(options);
            statuses
        };
        observer.abort();
        assert_eq!(statuses, [BoxliteErrorCode::Stopped; 4]);
        assert_eq!(accepted.load(Ordering::Relaxed), 0);
        assert!(json.is_null());
        assert!(outcome.is_null());
    }
}
