//! Additive C ABI for guarded Cloud proxy management.

use std::{ffi::CString, os::raw::c_char, ptr, sync::Arc};

use boxlite::{
    BoxliteError, BoxliteResult, ManagedCreateAdmission, ProxyCredential, ProxyCredentialChange,
    ProxyMutation, ProxyMutationState,
};

use crate::{
    CBoxHandle, CBoxNetworkHandle, CBoxliteError, CBoxliteOptions, CBoxliteRuntime,
    box_handle::BoxHandle,
    error::{BoxliteErrorCode, error_to_code, null_pointer_error, write_error},
    util::{c_str_to_string, ensure_runtime_live},
};

#[allow(clippy::enum_variant_names, reason = "C enumerators share a namespace")]
#[repr(C)]
pub enum CProxyMutationState {
    ProxyRejected = 0,
    ProxyAccepted = 1,
    ProxyUnknown = 2,
}

/// Outcome of a single registry or binding write.
#[repr(C)]
pub struct CProxyMutation {
    pub state: CProxyMutationState,
    pub http_status: u16,
    /// NUL-terminated UUID on confirmed creation, empty otherwise. No free required.
    pub registration_id: [c_char; 37],
}

impl From<ProxyMutation> for CProxyMutation {
    fn from(result: ProxyMutation) -> Self {
        let state = match result.state {
            ProxyMutationState::Rejected => CProxyMutationState::ProxyRejected,
            ProxyMutationState::Accepted => CProxyMutationState::ProxyAccepted,
            ProxyMutationState::Unknown => CProxyMutationState::ProxyUnknown,
        };
        let mut registration_id = [0; 37];
        if let Some(id) = result.registration_id {
            for (slot, byte) in registration_id[..36].iter_mut().zip(id.bytes()) {
                *slot = byte as c_char;
            }
        }
        Self {
            state,
            http_status: result.http_status.unwrap_or(0),
            registration_id,
        }
    }
}

#[allow(clippy::enum_variant_names, reason = "C enumerators share a namespace")]
#[repr(C)]
pub enum CManagedCreateAdmission {
    ManagedCreateRejected = 0,
    ManagedCreateAdmitted = 1,
    ManagedCreateUnknown = 2,
}

/// Admission evidence on a failed create. Free box_id with boxlite_free_string.
#[repr(C)]
pub struct CManagedCreateOutcome {
    pub admission: CManagedCreateAdmission,
    pub http_status: u16,
    pub box_id: *mut c_char,
}

fn owned_string(value: Option<&str>) -> *mut c_char {
    value
        .and_then(|value| CString::new(value).ok())
        .map_or(ptr::null_mut(), CString::into_raw)
}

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

/// Read a public registry item, or list when name is NULL. Free *out_json with boxlite_free_string.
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
    out: *mut CProxyMutation,
    mutate: impl FnOnce(&CBoxliteRuntime, boxlite::OutboundProxyHandle) -> BoxliteResult<ProxyMutation>,
) -> BoxliteResult<()> {
    let out = unsafe { out.as_mut() }.ok_or_else(|| null_pointer_error("out"))?;
    *out = CProxyMutation {
        state: CProxyMutationState::ProxyRejected,
        http_status: 0,
        registration_id: [0; 37],
    };
    let runtime = unsafe { runtime.as_ref() }.ok_or_else(|| null_pointer_error("runtime"))?;
    ensure_runtime_live(&runtime.liveness, "modify outbound proxies")?;
    *out = mutate(runtime, runtime.runtime.outbound_proxies()?)?.into();
    Ok(())
}

/// Register an endpoint. Username and password must both be NULL or both be set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_create(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    url: *const c_char,
    username: *const c_char,
    password: *const c_char,
    out: *mut CProxyMutation,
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_update(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    registration_id: *const c_char,
    url: *const c_char,
    username: *const c_char,
    password: *const c_char,
    clear_credential: u8,
    out: *mut CProxyMutation,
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_outbound_proxy_delete(
    runtime: *mut CBoxliteRuntime,
    name: *const c_char,
    registration_id: *const c_char,
    out: *mut CProxyMutation,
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

/// Bind by name; NULL requests unbind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_set_managed_proxy(
    network: *mut CBoxNetworkHandle,
    name: *const c_char,
    out: *mut CProxyMutation,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| unsafe {
        let out = out.as_mut().ok_or_else(|| null_pointer_error("out"))?;
        *out = CProxyMutation {
            state: CProxyMutationState::ProxyRejected,
            http_status: 0,
            registration_id: [0; 37],
        };
        let network = network
            .as_ref()
            .ok_or_else(|| null_pointer_error("network"))?;
        ensure_runtime_live(&network.liveness, "use a managed proxy")?;
        let name = optional_string(name)?;
        *out = network
            .tokio_rt
            .block_on(network.handle.set_managed_proxy(name.as_deref()))?
            .into();
        Ok(())
    })();
    complete(result, out_error)
}

/// Read public binding status. Free *out_json with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_network_managed_proxy_status(
    network: *mut CBoxNetworkHandle,
    out_json: *mut *mut c_char,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| unsafe {
        let out_json = out_json
            .as_mut()
            .ok_or_else(|| null_pointer_error("out_json"))?;
        *out_json = ptr::null_mut();
        let network = network
            .as_ref()
            .ok_or_else(|| null_pointer_error("network"))?;
        ensure_runtime_live(&network.liveness, "use a managed proxy")?;
        *out_json = json_string(
            &network
                .tokio_rt
                .block_on(network.handle.managed_proxy_status())?,
        )?;
        Ok(())
    })();
    complete(result, out_error)
}

/// Blocking Cloud create with explicit selection. A NULL proxy omits the binding.
/// Pass NULL for default UDP routing or "proxy" / "blocked" with a registration.
/// Options remain caller-owned. Free a returned box ID with boxlite_free_string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn boxlite_create_box_with_managed_proxy(
    runtime: *mut CBoxliteRuntime,
    options: *const CBoxliteOptions,
    proxy: *const c_char,
    udp: *const c_char,
    out_box: *mut *mut CBoxHandle,
    out: *mut CManagedCreateOutcome,
    out_error: *mut CBoxliteError,
) -> BoxliteErrorCode {
    let result = (|| unsafe {
        if let Some(handle) = out_box.as_mut() {
            *handle = ptr::null_mut();
        }
        if let Some(outcome) = out.as_mut() {
            *outcome = CManagedCreateOutcome {
                admission: CManagedCreateAdmission::ManagedCreateRejected,
                http_status: 0,
                box_id: ptr::null_mut(),
            };
        }
        let out_box = out_box
            .as_mut()
            .ok_or_else(|| null_pointer_error("out_box"))?;
        let out = out.as_mut().ok_or_else(|| null_pointer_error("out"))?;
        let runtime = runtime
            .as_ref()
            .ok_or_else(|| null_pointer_error("runtime"))?;
        ensure_runtime_live(&runtime.liveness, "create a Box with a managed proxy")?;
        let options = options
            .as_ref()
            .ok_or_else(|| null_pointer_error("options"))?;
        options.validate_checkpoint()?;
        let proxy = optional_string(proxy)?;
        let udp = optional_string(udp)?
            .as_deref()
            .map(str::parse)
            .transpose()?;
        match runtime
            .tokio_rt
            .block_on(runtime.runtime.create_with_proxy_preference(
                options.options.clone(),
                options.name.clone(),
                proxy.as_deref(),
                udp,
            )) {
            Ok(handle) => {
                out.admission = CManagedCreateAdmission::ManagedCreateAdmitted;
                *out_box = Box::into_raw(Box::new(BoxHandle {
                    box_id: handle.id().clone(),
                    handle: Arc::new(handle),
                    tokio_rt: runtime.tokio_rt.clone(),
                    queue: runtime.queue.clone(),
                    liveness: Arc::clone(&runtime.liveness),
                }));
                Ok(())
            }
            Err(error) => {
                out.admission = match error.admission {
                    ManagedCreateAdmission::Rejected => {
                        CManagedCreateAdmission::ManagedCreateRejected
                    }
                    ManagedCreateAdmission::Admitted => {
                        CManagedCreateAdmission::ManagedCreateAdmitted
                    }
                    ManagedCreateAdmission::Unknown => {
                        CManagedCreateAdmission::ManagedCreateUnknown
                    }
                };
                out.http_status = error.http_status.unwrap_or(0);
                out.box_id = owned_string(error.box_id.as_ref().map(|id| id.as_str()));
                Err(error.source)
            }
        }
    })();
    complete(result, out_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_queue::EventQueue;
    use crate::runtime::{RuntimeLiveness, create_tokio_runtime};
    use std::ffi::c_void;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    extern "C" fn shutdown_completed(_: *mut CBoxliteError, _: *mut c_void) {}

    #[test]
    fn managed_outbound_creation_copies_the_entire_registration_id() {
        let id = c"4071a5f8-fa8d-436e-a628-2f69c0ef491a";
        let result = CProxyMutation::from(ProxyMutation {
            state: ProxyMutationState::Accepted,
            http_status: Some(201),
            registration_id: Some(id.to_str().unwrap().to_owned()),
        });
        let bytes = result.registration_id.map(|byte| byte.to_ne_bytes()[0]);
        assert_eq!(bytes.as_slice(), id.to_bytes_with_nul());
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
        let mut outcome = CProxyMutation {
            state: CProxyMutationState::ProxyAccepted,
            http_status: 200,
            registration_id: [1; 37],
        };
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
        let mut outcome = CProxyMutation {
            state: CProxyMutationState::ProxyAccepted,
            http_status: 200,
            registration_id: [1; 37],
        };
        let mut creation = CManagedCreateOutcome {
            admission: CManagedCreateAdmission::ManagedCreateAdmitted,
            http_status: 201,
            box_id: ptr::null_mut(),
        };
        let mut handle = ptr::null_mut();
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
                boxlite_create_box_with_managed_proxy(
                    &mut runtime,
                    options,
                    name,
                    ptr::null(),
                    &mut handle,
                    &mut creation,
                    ptr::null_mut(),
                ),
            ];
            crate::boxlite_options_free(options);
            statuses
        };
        observer.abort();
        assert_eq!(statuses, [BoxliteErrorCode::Stopped; 5]);
        assert_eq!(accepted.load(Ordering::Relaxed), 0);
        assert!(json.is_null());
        assert!(matches!(outcome.state, CProxyMutationState::ProxyRejected));
        assert_eq!(outcome.http_status, 0);
        assert_eq!(outcome.registration_id, [0; 37]);
        assert!(matches!(
            creation.admission,
            CManagedCreateAdmission::ManagedCreateRejected
        ));
        assert_eq!(creation.http_status, 0);
        assert!(creation.box_id.is_null());
        assert!(handle.is_null());
    }
}
