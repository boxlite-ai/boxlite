use super::*;
use crate::runtime::{RuntimeHandle, RuntimeLiveness};
use std::ffi::CString;

#[test]
fn c_agent_identity_returns_owned_strings_and_rejects_null_pointers() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap(),
    );
    let mut agent = CAgent {
        core: boxlite::agents::Agent::for_test(),
        runtime,
        queue: Arc::new(EventQueue::new()),
    };
    let _free_lock = crate::FREE_STR_LOCK.lock().unwrap();

    unsafe {
        let mut id = ptr::null_mut();
        let mut implementation = ptr::null_mut();
        assert_eq!(
            boxlite_internal_agent_id(&mut agent, &mut id, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        assert_eq!(
            boxlite_agent_implementation(&mut agent, &mut implementation, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        assert_eq!(
            boxlite_agent_implementation(&mut agent, ptr::null_mut(), ptr::null_mut()),
            BoxliteErrorCode::InvalidArgument
        );
        drop(agent);
        assert!(!id.is_null());
        assert!(!implementation.is_null());
        assert_eq!(CStr::from_ptr(id).to_str().unwrap(), "agent-1");
        assert_eq!(CStr::from_ptr(implementation).to_str().unwrap(), "test");
        crate::boxlite_free_string(id);
        crate::boxlite_free_string(implementation);

        let mut out = ptr::dangling_mut();
        let mut error = CBoxliteError {
            code: BoxliteErrorCode::Ok,
            message: ptr::null_mut(),
        };
        assert_eq!(
            boxlite_internal_agent_id(ptr::null_mut(), &mut out, &mut error),
            BoxliteErrorCode::InvalidArgument
        );
        assert!(out.is_null());
        assert_eq!(error.code, BoxliteErrorCode::InvalidArgument);
        crate::boxlite_error_free(&mut error);
    }
}

#[test]
fn c_agent_identity_clears_output_when_identity_contains_nul() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap(),
    );
    let mut agent = CAgent {
        core: boxlite::agents::Agent::for_test(),
        runtime,
        queue: Arc::new(EventQueue::new()),
    };
    let mut out = ptr::dangling_mut();
    let mut error = CBoxliteError {
        code: BoxliteErrorCode::Ok,
        message: ptr::null_mut(),
    };
    unsafe {
        assert_eq!(
            identity_string(&mut agent, &mut out, &mut error, |_| "agent\0suffix"),
            BoxliteErrorCode::Internal
        );
        assert!(out.is_null());
        assert_eq!(error.code, BoxliteErrorCode::Internal);
        assert!(!error.message.is_null());
        let message = CStr::from_ptr(error.message).to_string_lossy().into_owned();
        crate::boxlite_error_free(&mut error);
        assert!(message.contains("agent identity contains NUL"));
    }
}

#[derive(Default)]
struct Seen {
    done: bool,
    agent: *mut CAgent,
    turn: *mut CAgentTurn,
    json: Option<serde_json::Value>,
    error: Option<(BoxliteErrorCode, String)>,
    error_callbacks: usize,
}

unsafe extern "C" fn error_cb(error: *const CBoxliteError, data: *mut c_void) {
    let seen = &mut *(data as *mut Seen);
    assert!(!error.is_null());
    seen.error = Some((
        (*error).code,
        CStr::from_ptr((*error).message).to_str().unwrap().into(),
    ));
    seen.error_callbacks += 1;
    seen.done = true;
}

unsafe extern "C" fn error_json_cb(
    json: *const c_char,
    error: *const CBoxliteError,
    data: *mut c_void,
) {
    assert!(json.is_null());
    error_cb(error, data);
}

unsafe extern "C" fn agent_cb(agent: *mut CAgent, error: *const CBoxliteError, data: *mut c_void) {
    assert!(error.is_null());
    let seen = &mut *(data as *mut Seen);
    seen.agent = agent;
    seen.done = true;
}
unsafe extern "C" fn turn_cb(
    turn: *mut CAgentTurn,
    error: *const CBoxliteError,
    data: *mut c_void,
) {
    assert!(error.is_null());
    let seen = &mut *(data as *mut Seen);
    seen.turn = turn;
    seen.done = true;
}
unsafe extern "C" fn json_cb(json: *const c_char, error: *const CBoxliteError, data: *mut c_void) {
    assert!(error.is_null());
    let seen = &mut *(data as *mut Seen);
    seen.json = Some(serde_json::from_slice(CStr::from_ptr(json).to_bytes()).unwrap());
    seen.done = true;
}
unsafe fn drain(runtime: *mut RuntimeHandle, seen: &mut Seen) {
    for _ in 0..100 {
        if seen.done {
            return;
        }
        assert!(crate::boxlite_runtime_drain(runtime, 100, ptr::null_mut()) >= 0);
    }
    panic!("callback not delivered");
}
unsafe fn read_getter(
    handle: *mut CAgent,
    getter: unsafe extern "C" fn(
        *mut CAgent,
        *mut *mut c_char,
        *mut CBoxliteError,
    ) -> BoxliteErrorCode,
) -> serde_json::Value {
    let mut json = ptr::null_mut();
    assert_eq!(
        getter(handle, &mut json, ptr::null_mut()),
        BoxliteErrorCode::Ok
    );
    let parsed = serde_json::from_slice(CStr::from_ptr(json).to_bytes()).unwrap();
    crate::boxlite_free_string(json);
    parsed
}
// A current-thread executor lets the test release before the first poll or
// after the result has been queued, without racing a background worker.
unsafe fn check_wait_release_order(turn: *mut CAgentTurn, runtime: *mut RuntimeHandle) {
    let executor = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut local = CAgentTurn {
        core: (*turn).core.clone(),
        queue: (*turn).queue.clone(),
        runtime: executor.clone(),
    };
    for cancel_first in [true, false] {
        let mut seen = Seen::default();
        let data = &mut seen as *mut Seen as *mut c_void;
        let mut handle = ptr::dangling_mut();
        let cb: CAgentJsonCb = if cancel_first {
            Some(error_json_cb)
        } else {
            Some(json_cb)
        };
        assert_eq!(
            boxlite_agent_turn_wait_cancellable(
                ptr::null_mut(),
                ptr::null(),
                cb,
                data,
                &mut handle,
                ptr::null_mut()
            ),
            BoxliteErrorCode::InvalidArgument
        );
        assert!(handle.is_null());
        assert_eq!(
            boxlite_agent_turn_wait_cancellable(
                &mut local,
                ptr::null(),
                cb,
                data,
                &mut handle,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        assert!(!handle.is_null());
        if cancel_first {
            boxlite_agent_wait_free(handle);
        }
        executor.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while local.queue.inner.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
        if !cancel_first {
            boxlite_agent_wait_free(handle);
        }
        assert!(!seen.done);
        assert_eq!(crate::boxlite_runtime_drain(runtime, 0, ptr::null_mut()), 1);
        assert!(seen.done);
        if cancel_first {
            assert_eq!(seen.error.unwrap().0, BoxliteErrorCode::Stopped);
        } else {
            assert_eq!(seen.json.unwrap()["text"], "hello");
        }
        assert_eq!(crate::boxlite_runtime_drain(runtime, 0, ptr::null_mut()), 0);
    }
}

#[test]
fn c_calls_and_getters_reach_core_through_drain() {
    unsafe {
        let home = std::env::temp_dir().join(format!("boxlite-c-agents-{}", std::process::id()));
        let runtime = boxlite::BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.clone(),
            ..Default::default()
        })
        .unwrap();
        let tokio_rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let sandbox = tokio_rt
            .block_on(runtime.create(
                boxlite::BoxOptions {
                    rootfs: boxlite::RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                None,
            ))
            .unwrap();
        let queue = Arc::new(EventQueue::new());
        let runtime_ptr = Box::into_raw(Box::new(RuntimeHandle {
            runtime,
            tokio_rt: tokio_rt.clone(),
            queue: queue.clone(),
            liveness: Arc::new(RuntimeLiveness::new()),
        }));
        let agents = Box::into_raw(Box::new(CAgents {
            core: sandbox.agents().with_test_backend(),
            runtime: tokio_rt,
            queue,
        }));
        let mut seen = Seen::default();
        let data = &mut seen as *mut Seen as *mut c_void;
        let name = CString::new("test").unwrap();
        assert_eq!(
            boxlite_agents_create(
                agents,
                name.as_ptr(),
                ptr::null(),
                Some(agent_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        assert!(!seen.done);
        drain(runtime_ptr, &mut seen);
        let agent = seen.agent;
        assert!(!agent.is_null());
        seen.done = false;
        let agent_id = CString::new("agent-1").unwrap();
        assert_eq!(
            boxlite_agents_get(
                agents,
                agent_id.as_ptr(),
                Some(agent_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        assert!(!seen.done);
        drain(runtime_ptr, &mut seen);
        assert!(!seen.agent.is_null());
        assert_ne!(seen.agent, agent);
        assert_eq!(
            read_getter(seen.agent, boxlite_agent_state)["id"],
            "agent-1"
        );
        boxlite_agent_free(seen.agent);
        seen.done = false;
        let request_id = CString::new("request-1").unwrap();
        let malformed = CString::new("{invalid").unwrap();
        assert_eq!(
            boxlite_agent_respond(
                agent,
                request_id.as_ptr(),
                malformed.as_ptr(),
                ptr::null(),
                Some(turn_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::InvalidArgument
        );
        assert_eq!(
            crate::boxlite_runtime_drain(runtime_ptr, 0, ptr::null_mut()),
            0
        );
        assert!(!seen.done);
        assert_eq!(read_getter(agent, boxlite_agent_state)["id"], "agent-1");
        assert_eq!(
            read_getter(agent, boxlite_agent_config)["tools"],
            serde_json::json!([])
        );
        assert_eq!(
            read_getter(agent, boxlite_agent_capabilities)["operations"],
            serde_json::json!(["agent.send"])
        );
        seen.done = false;
        let text = CString::new("hello").unwrap();
        #[repr(C)]
        struct RawSendOptions {
            mode: std::ffi::c_int,
            data_json: *const c_char,
            idempotency_key: *const c_char,
            model: *const c_char,
            reasoning: *const c_char,
        }
        for mode in [-1, 2] {
            let invalid_options = RawSendOptions {
                mode,
                data_json: ptr::null(),
                idempotency_key: ptr::null(),
                model: ptr::null(),
                reasoning: ptr::null(),
            };
            assert_eq!(
                boxlite_agent_send(
                    agent,
                    text.as_ptr(),
                    (&invalid_options as *const RawSendOptions).cast(),
                    Some(turn_cb),
                    data,
                    ptr::null_mut()
                ),
                BoxliteErrorCode::InvalidArgument
            );
            assert_eq!(
                crate::boxlite_runtime_drain(runtime_ptr, 0, ptr::null_mut()),
                0
            );
            assert!(!seen.done);
        }
        let (model, reasoning) = (c"fake/model", c"high");
        let reject_options = CAgentSendOptions {
            mode: 1,
            data_json: ptr::null(),
            idempotency_key: ptr::null(),
            model: model.as_ptr(),
            reasoning: reasoning.as_ptr(),
        };
        assert_eq!(
            boxlite_agent_send(
                agent,
                text.as_ptr(),
                &reject_options,
                Some(turn_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        boxlite_agent_turn_free(seen.turn);
        seen.done = false;
        assert_eq!(
            boxlite_agent_send(
                agent,
                text.as_ptr(),
                ptr::null(),
                Some(turn_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        let turn = seen.turn;
        assert!(!turn.is_null());
        let mut state = ptr::null_mut();
        assert_eq!(
            boxlite_agent_turn_state(turn, &mut state, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        let state_json: serde_json::Value =
            serde_json::from_slice(CStr::from_ptr(state).to_bytes()).unwrap();
        assert_eq!(state_json["id"], "turn-1");
        crate::boxlite_free_string(state);
        seen.done = false;
        assert_eq!(
            boxlite_agent_turn_wait(turn, ptr::null(), Some(json_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        assert_eq!(seen.json.take().unwrap()["text"], "hello");
        seen.done = false;
        check_wait_release_order(turn, runtime_ptr);
        let turn_id = CString::new("turn-1").unwrap();
        assert_eq!(
            boxlite_agent_get_turn(
                agent,
                turn_id.as_ptr(),
                Some(turn_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        boxlite_agent_turn_free(seen.turn);
        seen.done = false;
        assert_eq!(
            boxlite_agent_requests(agent, Some(json_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        assert_eq!(seen.json.take().unwrap()[0]["id"], "request-1");
        seen.done = false;
        assert_eq!(
            boxlite_agent_get_state(agent, Some(json_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        assert_eq!(seen.json.take().unwrap()["active_turn_id"], "turn-1");
        seen.done = false;
        assert_eq!(
            boxlite_agent_models(agent, Some(json_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        assert_eq!(seen.json.take().unwrap()["models"][0]["id"], "fake/model");
        seen.done = false;
        let page_token = CString::new("token").unwrap();
        let paging = CAgentPageOptions {
            page_size: 7,
            page_token: page_token.as_ptr(),
        };
        assert_eq!(
            boxlite_agent_items(agent, &paging, Some(json_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        let page = seen.json.take().unwrap();
        assert_eq!(page["items"][1]["text"], "token");
        assert_eq!(page["next_page_token"], "after-7");
        seen.done = false;
        let request_id = CString::new("request-1").unwrap();
        let response = CString::new(r#"{"type":"answer","text":"yes"}"#).unwrap();
        assert_eq!(
            boxlite_agent_respond(
                agent,
                request_id.as_ptr(),
                response.as_ptr(),
                ptr::null(),
                Some(turn_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        drain(runtime_ptr, &mut seen);
        boxlite_agent_turn_free(seen.turn);
        let key = CString::new("control-1").unwrap();
        let control = CAgentControlOptions {
            idempotency_key: key.as_ptr(),
        };
        seen.done = false;
        assert_eq!(
            boxlite_agent_turn_steer(
                turn,
                text.as_ptr(),
                &control,
                Some(error_json_cb),
                data,
                ptr::null_mut()
            ),
            BoxliteErrorCode::Ok
        );
        assert!(!seen.done);
        drain(runtime_ptr, &mut seen);
        let (code, message) = seen.error.take().unwrap();
        assert_eq!(code, BoxliteErrorCode::Unsupported);
        assert!(message.contains("turn.steer"));
        assert_eq!(seen.error_callbacks, 1);
        seen.done = false;
        assert_eq!(
            boxlite_agent_turn_interrupt(turn, &control, Some(error_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        assert!(!seen.done);
        drain(runtime_ptr, &mut seen);
        let (code, message) = seen.error.take().unwrap();
        assert_eq!(code, BoxliteErrorCode::Unsupported);
        assert!(message.contains("turn.interrupt"));
        assert_eq!(seen.error_callbacks, 2);
        seen.done = false;
        assert_eq!(
            boxlite_agent_close(agent, &control, Some(error_cb), data, ptr::null_mut()),
            BoxliteErrorCode::Ok
        );
        assert!(!seen.done);
        drain(runtime_ptr, &mut seen);
        let (code, message) = seen.error.take().unwrap();
        assert_eq!(code, BoxliteErrorCode::Unsupported);
        assert!(message.contains("agent.close"));
        assert_eq!(seen.error_callbacks, 3);
        assert_eq!(
            crate::boxlite_runtime_drain(runtime_ptr, 0, ptr::null_mut()),
            0
        );
        assert_eq!(seen.error_callbacks, 3);
        boxlite_agent_turn_free(turn);
        boxlite_agent_free(agent);
        boxlite_agents_free(agents);
        crate::boxlite_runtime_free(runtime_ptr);
        let _ = std::fs::remove_dir_all(home);
    }
}

mod subscriptions;

mod opencode_vm;
