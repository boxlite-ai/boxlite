//! A single owner issues the real HTTP request. The independent observer
//! checks the original shard while that owner's first EVAL is still paused.
use super::*;
use cp_contracts::{
    redis::{Fields, HashRecord},
    scheduling::CreateOperation,
};
use frames::Write;
use futures::{FutureExt, future::FusedFuture};
use proxy::{Receipt, Ticket};
use sha2::{Digest, Sha256};
use state::Snapshot;
use std::panic::AssertUnwindSafe;
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout_at},
};

#[path = "controls.rs"]
mod controls;
#[path = "frames.rs"]
mod frames;
#[path = "proxy.rs"]
mod proxy;
#[path = "state.rs"]
mod state;

const SLICE: &str = "07";

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

fn require(ok: bool, reason: &'static str) -> Test {
    if !ok {
        return Err(reason.into());
    }
    Ok(())
}

fn combine(result: Test, cleanup: Test) -> Test {
    match (result, cleanup) {
        (Err(first), Err(second)) => Err(format!("{first} (cleanup: {second})").into()),
        (Err(e), _) | (_, Err(e)) => Err(e),
        _ => Ok(()),
    }
}

async fn guarded<T>(work: impl Future<Output = Test<T>>) -> Test<T> {
    AssertUnwindSafe(work)
        .catch_unwind()
        .await
        .map_err(|_| "queue test task panicked")?
}

async fn until<T>(
    end: Instant,
    stage: &'static str,
    work: impl Future<Output = Test<T>>,
) -> Test<T> {
    timeout_at(end, guarded(work)).await.map_err(|_| stage)?
}

async fn body(request: reqwest::RequestBuilder, expected: u16) -> Test<Vec<u8>> {
    let reply = request.send().await.map_err(|_| "HTTP request failed")?;
    let status = reply.status().as_u16();
    let bytes = reply.bytes().await.map_err(|_| "incomplete response")?;
    require(status == expected, "unexpected HTTP status")?;
    Ok(bytes.to_vec())
}

async fn during<T>(
    proxy: impl Future<Output = Test>,
    work: impl Future<Output = Test<T>>,
) -> Test<T> {
    tokio::select! {
        biased;
        result = proxy => {
            result?;
            Err("queue proxy exited early".into())
        },
        result = work => result,
    }
}

// A failed proxy must still let the bounded HTTP and API shutdown finish.
async fn stop_owner(
    proxy: impl Future<Output = Test>,
    shutdown: impl Future<Output = Test>,
) -> Test {
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        result = proxy => combine(result.and(Err("proxy exited before shutdown".into())), shutdown.await),
        result = &mut shutdown => result,
    }
}

struct Case<'a> {
    rig: &'a Rig,
    end: Instant,
    delay: Delay,
    first: CreateOperation,
    key: String,
    id: String,
    pod: Uuid,
    record: String,
    checks: String,
    quota: String,
    limit: String,
    revision: u64,
    expires: u64,
}

impl<'a> Case<'a> {
    async fn setup(rig: &'a Rig, delay: Delay, end: Instant) -> Test<Self> {
        let (seed, key, id) = native::waiter_keys(rig, SLICE).await?;
        let org = &rig.inventory.org;
        let first_id = operation_id(org, "owner", Some(&seed))?;
        require(
            seed != key
                && first_id != id
                && operation_slice(&first_id) == SLICE
                && operation_slice(&id) == SLICE,
            "expected two distinct operations on one slice",
        )?;
        for slice in queue_slices() {
            let q = rig.fields(Key::Quota(&slice, org)).await?;
            require(
                q["quota_version"] == "9" && q["granted"] == if slice == SLICE { "2" } else { "0" },
                "initial grant distribution",
            )?;
        }
        let expires = rig.fields(Key::Entitlements(org)).await?["expires_at_ms"].parse()?;
        let create = rig
            .post("")
            .header("Idempotency-Key", seed)
            .json(&json!({"image":"alpine"}));
        let data: Value = serde_json::from_slice(&body(create, 201).await?)?;
        let first = CreateOperation::read(&rig.fields(Key::Operation(SLICE, &first_id)).await?)?;
        let hash = format!(
            "v2:{:x}",
            Sha256::digest(br#"["POST",{},{},{"image":"alpine"}]"#)
        );
        require(
            first.operation_id == first_id
                && first.box_id == data["box_id"]
                && first.org_id == *org
                && first.request_hash == hash
                && first.slice_id == SLICE
                && matches!(first.phase.as_str(), "confirming" | "done")
                && first.quota_hold_id.is_none(),
            "first Create identity or settlement",
        )?;
        let revision = rig.fields(Key::Quota(SLICE, org)).await?["revision"].parse()?;
        let env = &rig.cfg.environment;
        let case = Self {
            rig,
            end,
            delay,
            first,
            key,
            pod: Uuid::new_v4(),
            record: Key::Operation(SLICE, &id).name(env)?,
            checks: format!("{}:checks", Key::Queue(SLICE, "sched").name(env)?),
            quota: Key::Quota(SLICE, org).name(env)?,
            limit: grant(rig, SLICE, 0).await?,
            revision,
            expires,
            id,
        };
        require(case.pod != rig.pod_uid, "expected a second Pod")?;
        case.sample(Snapshot::Baseline).await?;
        Ok(case)
    }

    async fn request(&self, addr: std::net::SocketAddr) -> Test<Vec<u8>> {
        let request = self
            .rig
            .client
            .post(format!("http://{addr}/v1/boxes"))
            .bearer_auth("owner")
            .header("Idempotency-Key", &self.key)
            .json(&json!({"image":"alpine"}));
        let body = body(request, 503).await?;
        require(
            serde_json::from_slice::<Value>(&body)?["code"] == "no_capacity",
            "unexpected HTTP outcome",
        )?;
        Ok(body)
    }

    async fn pause(
        &self,
        frame: &Write,
        ticket: Ticket,
        paused: oneshot::Sender<(Ticket, Write)>,
        resume: oneshot::Receiver<Ticket>,
    ) -> Test {
        let mut db = self.rig.redis.clone();
        let shard = shard_time(&mut db, &self.record).await?;
        let local = now();
        require(
            local < frame.due && shard < frame.due,
            "missed the live queue window",
        )?;
        sleep(Duration::from_millis(frame.due - local)).await;
        wait_for_shard_deadline(&mut db, &self.record, frame.due).await?;
        require(now() >= frame.due, "request clock precedes expiry")?;
        paused
            .send((ticket, frame.clone()))
            .map_err(|_| "pause observer dropped")?;
        require(resume.await? == ticket, "wrong resume ticket")?;
        self.controls(self.delay == Delay::Promotion).await?;
        let shard = shard_time(&mut db, &self.record).await?;
        let local = now();
        require(
            local.min(shard) >= frame.due && local.max(shard) < frame.deadline.min(self.expires),
            "outside the execution reserve",
        )
    }
}

struct Signals {
    admitted: oneshot::Receiver<(Ticket, Write)>,
    saved: Receipt,
    paused: oneshot::Receiver<(Ticket, Write)>,
    resume: oneshot::Sender<Ticket>,
    target: Receipt,
}

impl Case<'_> {
    async fn admission(
        &self,
        signal: oneshot::Receiver<(Ticket, Write)>,
        saved: Receipt,
    ) -> Test<(Ticket, Write)> {
        let (ticket, waiting) = signal.await.map_err(|_| "lost admission notice")?;
        saved.verify(ticket, b"saved").await?;
        self.sample(Snapshot::Waiting(&waiting)).await?;
        Ok((ticket, waiting))
    }

    async fn await_peer(&self, end: Instant) -> Test {
        until(end, "peer did not finish", async {
            let mut db = self.rig.redis.clone();
            while db.pttl::<_, i64>(&self.record).await? <= 0 {
                sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        })
        .await
    }

    async fn exercise(&self, addr: std::net::SocketAddr, signals: Signals) -> Test {
        let Signals {
            admitted,
            saved,
            paused,
            resume,
            target,
        } = signals;
        let before_resume = async {
            let waiting = if self.delay == Delay::Admission {
                None
            } else {
                let entry = timeout_at(
                    Instant::now() + Duration::from_secs(2),
                    self.admission(admitted, saved),
                )
                .await
                .map_err(|_| "admission timeout")??;
                body(self.rig.post(&format!("/{}/stop", self.first.box_id)), 200).await?;
                if self.delay == Delay::Promotion {
                    self.rig.api.shutdown().await;
                }
                Some(entry)
            };
            // Observing the peer's expiry shares the original three-second pause budget.
            let pause_end = self.end.min(Instant::now() + Duration::from_secs(3));
            let (ticket, frame) = timeout_at(pause_end, paused)
                .await
                .map_err(|_| "pause timeout")?
                .map_err(|_| "lost pause notice")?;
            let mut prior = None;
            if let Some((saved_ticket, write)) = &waiting {
                require(*saved_ticket != ticket, "promotion reused admission ticket")?;
                if self.delay == Delay::Promotion {
                    self.sample(Snapshot::Waiting(write)).await?;
                    native::assert_expired_waiter(
                        self.rig,
                        &self.id,
                        &self.pod.to_string(),
                        write.due,
                    )
                    .await?;
                } else {
                    self.await_peer(pause_end).await?;
                    prior = Some(self.done(write).await?);
                }
                self.unbound(&frame).await?;
            } else {
                self.absent(&frame).await?;
            }
            resume.send(ticket).map_err(|_| "proxy dropped resume")?;
            Test::Ok((ticket, frame, waiting, prior))
        };
        let mut http = Box::pin(self.request(addr));
        let (ticket, frame, waiting, prior) = tokio::select! {
            biased;
            result = &mut http => {
                result?;
                return Err("HTTP completed before resume".into());
            },
            result = before_resume => result?,
        };
        let code: &[u8] = if self.delay == Delay::PeerExpired {
            b"conflict"
        } else {
            b"expired"
        };
        let ((), body) = tokio::try_join!(target.verify(ticket, code), http)?;
        if let Some((_, waiting)) = waiting {
            let terminal = self.done(&waiting).await?;
            self.unbound(&frame).await?;
            if let Some(saved) = prior {
                saved.unchanged(&terminal)?;
            }
            require(
                self.request(addr).await? == body,
                "different replay response",
            )?;
            terminal.unchanged(&self.done(&waiting).await?)?;
            self.unbound(&frame).await?;
        } else {
            self.absent(&frame).await?;
        }
        Ok(())
    }

    async fn run(&self, mut capture: impl FnMut(&[Vec<u8>])) -> Test {
        let listener = timeout_at(self.end, TcpListener::bind(support::LOCAL)).await??;
        let url = format!("redis://{}", listener.local_addr()?);
        let (entered, admitted) = oneshot::channel();
        let (save, saved) = proxy::receipt();
        let (pause, paused) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        let (mark, target) = proxy::receipt();
        let (finished, drain) = oneshot::channel();
        let mut initial = Some((entered, save));
        let mut hold = Some((pause, resumed, mark));
        let mut previous = None;
        let inspect = async |ticket: Ticket, args: &[Vec<u8>]| {
            if hold.is_none() {
                return Ok(None);
            }
            let Some(write) = Write::from_command(self, args, previous.as_ref())? else {
                return Ok(None);
            };
            capture(args);
            if self.delay != Delay::Admission
                && let Some((entered, save)) = initial.take()
            {
                entered
                    .send((ticket, write.clone()))
                    .map_err(|_| "lost admission observer")?;
                previous = Some(write);
                return Ok(Some(save));
            }
            let (pause, resumed, mark) = hold.take().ok_or("duplicate pause")?;
            self.pause(&write, ticket, pause, resumed).await?;
            Ok(Some(mark))
        };
        let signals = Signals {
            admitted,
            saved,
            paused,
            resume,
            target,
        };
        let mut proxy = Box::pin(guarded(proxy::serve(listener, inspect, drain)).fuse());
        let start = api_via_pod(self.rig, &url, self.pod);
        let (cache, api, http) = during(
            &mut proxy,
            until(self.end, "owner connection timeout", start),
        )
        .await?;
        let result = during(
            &mut proxy,
            until(
                self.end,
                "request or receipt timeout",
                self.exercise(http.addr(), signals),
            ),
        )
        .await;
        let end = if result.is_ok() {
            self.end
        } else {
            Instant::now() + Duration::from_secs(2)
        };
        let shutdown = until(end, "API shutdown timeout", async {
            let stopped = http.shutdown().await;
            api.shutdown().await;
            stopped?;
            Ok(())
        });
        let stopped = stop_owner(&mut proxy, shutdown).await;
        let drained = if proxy.is_terminated() {
            Ok(())
        } else {
            let notified = finished.send(()).map_err(|_| "proxy missed drain".into());
            combine(until(end, "proxy drain timeout", proxy).await, notified)
        };
        let closed = until(end, "cache close timeout", async {
            Ok(cache.close().await?)
        })
        .await;
        combine(combine(result, stopped), combine(drained, closed))
    }
}

pub(super) async fn exercise(delay: Delay) -> Test {
    with_case(delay, async |case| case.run(|_| {}).await).await
}

async fn with_case(delay: Delay, work: impl AsyncFnOnce(&Case<'_>) -> Test) -> Test {
    let end = Instant::now() + Duration::from_secs(20);
    let mut rig = timeout_at(
        end,
        Rig::start(
            Resources {
                cpu_milli: 1500,
                mem_mib: 1536,
                disk_bytes: 8 << 30,
            },
            Duration::from_secs(6),
        ),
    )
    .await??;
    rig.cfg.execution_reserve = Duration::from_millis(4850);
    let result = guarded(async {
        let case = until(end, "fixture setup timeout", Case::setup(&rig, delay, end)).await?;
        work(&case).await
    })
    .await;
    let end = if result.is_ok() {
        end
    } else {
        Instant::now() + Duration::from_secs(2)
    };
    let closed = until(end, "Rig shutdown timeout", rig.shutdown()).await;
    combine(result, closed)
}
