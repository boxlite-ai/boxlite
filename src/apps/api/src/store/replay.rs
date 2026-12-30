use super::*;
use crate::ApiError;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use cp_contracts::dispatch::CommandOutput;
use tokio::sync::oneshot;

const STORAGE: ApiError = ApiError::new(503, "idempotency_storage_unavailable");
const CORRUPT: ApiError = ApiError::new(503, "idempotency_outcome_unknown");
const MAX_BODY: usize = 783_360;

#[derive(Clone)]
pub(crate) struct Claim {
    cache: Cache,
    key: String,
    token: String,
}

pub(crate) enum Decision {
    Submit(Claim),
    Replay {
        status: u16,
        body: Bytes,
        bytes: usize,
        box_id: String,
    },
}

impl Claim {
    pub async fn acquire(
        cache: Cache,
        digest: &str,
        hash: String,
        target: String,
    ) -> ResultOf<Decision> {
        let claim = Self {
            key: cache.key(Key::Execution(digest))?,
            cache,
            token: uuid::Uuid::new_v4().to_string(),
        };
        let (tx, rx) = oneshot::channel();
        let (accept, ack) = oneshot::channel();
        // Cancellation can race a write on another Valkey connection. Only
        // the task observing a confirmed write may compensate that write.
        tokio::spawn(async move {
            let result = claim.run::<redis::Value>("claim", &hash, &target).await;
            if let Ok(redis::Value::BulkString(kind)) = &result
                && matches!(kind.as_slice(), b"new" | b"retry")
            {
                let _ = tx.send(Ok(Decision::Submit(claim.clone())));
                if ack.await.is_err() {
                    claim
                        .update(
                            if kind == b"new" {
                                "release"
                            } else {
                                "retryable"
                            },
                            "",
                        )
                        .await;
                }
            } else {
                let _ = tx.send(result.and_then(|reply| replay(reply, target)));
            }
        });
        let decision = rx.await.map_err(|_| STORAGE)??;
        if matches!(decision, Decision::Submit(_)) {
            accept.send(()).map_err(|_| STORAGE)?;
        }
        Ok(decision)
    }

    async fn run<T: FromRedisValue>(&self, action: &str, data: &str, target: &str) -> ResultOf<T> {
        self.cache
            .eval(
                include_str!("replay.lua"),
                std::slice::from_ref(&self.key),
                &[action, &self.token, data, target],
            )
            .await
            .map_err(|_| STORAGE)
    }

    pub async fn update(&self, action: &str, value: &str) {
        if !matches!(
            self.run::<String>(action, value, "").await.as_deref(),
            Ok("ok")
        ) {
            tracing::warn!(action, "exec replay update unconfirmed");
        }
    }

    pub async fn heartbeat(&self) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tick.tick().await;
            self.update("heartbeat", "").await;
        }
    }

    pub async fn complete(&self, output: &CommandOutput) {
        if let Some(response) = capture(output) {
            self.update("complete", &response).await;
        } else {
            self.update("unknown", "").await;
        }
    }
    pub async fn success(&self, status: u16, body: &[u8]) {
        self.update("complete", &record(status, body)).await;
    }
}

fn replay(reply: redis::Value, target: String) -> ResultOf<Decision> {
    // A scalar result reuses the ID already verified by the claim script.
    // A changed or missing lookup needs the ID stored with the original claim.
    let (box_id, record) = match reply {
        pair @ redis::Value::Array(_) => <(String, String)>::from_owned_redis_value(pair),
        value => String::from_owned_redis_value(value).map(|record| (target, record)),
    }
    .map_err(|_| STORAGE)?;
    let (status, body, bytes) = decode(&record)?;
    Ok(Decision::Replay {
        status,
        body,
        bytes,
        box_id,
    })
}

fn capture(output: &CommandOutput) -> Option<String> {
    if output.stdout.len() + output.stderr.len() > MAX_BODY {
        return None;
    }
    struct Buffer(Vec<u8>);
    impl std::io::Write for Buffer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.0.len() + data.len() > MAX_BODY {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut buf = Buffer(Vec::new());
    serde_json::to_writer(&mut buf, output).ok()?;
    let record = record(200, &buf.0);
    (record.len() <= 1 << 20).then_some(record)
}

fn record(status: u16, body: &[u8]) -> String {
    serde_json::json!({"status":status,"contentType":"application/json","body":STANDARD.encode(body)}).to_string()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record<'a> {
    status: u16,
    content_type: &'a str,
    body: &'a str,
}

fn decode(reply: &str) -> ResultOf<(u16, Bytes, usize)> {
    Err(match reply {
        "unavailable" => STORAGE,
        "mismatch" => ApiError::new(409, "idempotency_request_mismatch"),
        "busy" => ApiError::new(409, "idempotency_in_progress"),
        "changed" => lifecycle::access::STATE,
        "gone" => crate::NOT_FOUND,
        "unknown" => ApiError::new(422, "idempotency_outcome_unknown"),
        record if record.starts_with('{') && record.len() <= 1 << 20 => {
            let value: Record<'_> = serde_json::from_str(record).map_err(|_| CORRUPT)?;
            if value.status == 204
                && value.body.is_empty()
                && value.content_type == "application/json"
            {
                return Ok((204, Bytes::new(), 0));
            }
            if !matches!(value.status, 200 | 201) || value.content_type != "application/json" {
                return Err(CORRUPT);
            }
            let bytes = STANDARD.decode(value.body).map_err(|_| CORRUPT)?;
            if bytes.len() > MAX_BODY {
                return Err(CORRUPT);
            }
            // Validate the cached payload before returning it as a successful
            // command. Keep its original JSON spelling on the wire.
            if value.status == 201 {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Started<'a> {
                    execution_id: &'a str,
                }
                let started: Started<'_> = serde_json::from_slice(&bytes).map_err(|_| CORRUPT)?;
                let id = started.execution_id;
                if id.is_empty()
                    || id.len() > 128
                    || !id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                {
                    return Err(CORRUPT);
                }
                return Ok((201, bytes.into(), 0));
            }
            let out: CommandOutput = serde_json::from_slice(&bytes).map_err(|_| CORRUPT)?;
            return Ok((200, bytes.into(), out.stdout.len() + out.stderr.len()));
        }
        _ => CORRUPT,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn replay_preserves_async_status_and_rejects_malformed_handles() {
        let body = br#"{"execution_id":"a-b_1"}"#;
        let (status, bytes, output) = decode(&record(201, body)).unwrap();
        assert_eq!((status, bytes.as_ref(), output), (201, body.as_slice(), 0));
        assert_eq!(decode(&record(204, b"")).unwrap(), (204, Bytes::new(), 0));
        for (status, body) in [
            (200, r#"{"execution_id":"id"}"#),
            (201, r#"{"execution_id":""}"#),
            (201, r#"{"execution_id":"../x"}"#),
            (201, r#"{"execution_id":"id","stdout":"secret"}"#),
            (204, "{}"),
        ] {
            assert_eq!(
                decode(&record(status, body.as_bytes())).unwrap_err().code,
                CORRUPT.code
            );
        }
    }

    #[test]
    fn exec_capture_counts_the_encoded_body_and_rejects_corruption() {
        let mut out = CommandOutput {
            stdout: "a\0".into(),
            stderr: "é\n".into(),
            exit_code: -15,
            ..Default::default()
        };
        let len = serde_json::to_vec(&out).unwrap().len();
        out.stdout.push_str(&"x".repeat(MAX_BODY - len));
        let record = capture(&out).unwrap();
        let (200, bytes, count) = decode(&record).unwrap() else {
            panic!()
        };
        assert_eq!(bytes.len(), MAX_BODY);
        assert_eq!(count, out.stdout.len() + out.stderr.len());
        assert_eq!(
            serde_json::from_slice::<CommandOutput>(&bytes).unwrap(),
            out
        );
        out.stdout.push('x');
        assert!(capture(&out).is_none());
        for bad in ["", "null", "{}", r#"{"exit_code":0,"stdout":3}"#] {
            let value = serde_json::json!({"status":200,"contentType":"application/json","body":STANDARD.encode(bad)});
            let err = decode(&value.to_string()).unwrap_err();
            assert_eq!((err.status, err.code), (503, "idempotency_outcome_unknown"));
        }
    }

    async fn isolated_cache() -> Result<Cache, Box<dyn std::error::Error>> {
        use uuid::Uuid;
        let url = std::env::var("CP_VALKEY_URL")?;
        assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
        let db = Arc::new(Valkey::connect(&url, &Default::default()).await?);
        Ok(Cache::new(
            db,
            Uuid::new_v4().simple().to_string(),
            "local".into(),
            1,
        )?)
    }

    #[tokio::test]
    #[ignore = "requires isolated Envoy"]
    async fn exec_claim_refuses_unverified_storage_before_writing()
    -> Result<(), Box<dyn std::error::Error>> {
        let cache = isolated_cache().await?;
        let key = cache.key(Key::Execution("test"))?;
        // Substitute only the node's INFO response. Mutating a shared test
        // primary's eviction policy would affect other concurrent tests.
        let script = concat!(
            "local call = redis.call
             local redis = {call = function(cmd, ...)
                 if cmd == 'INFO' then return ARGV[5] end
                 return call(cmd, ...)
             end}\n",
            include_str!("replay.lua")
        );
        for memory in [
            "# Memory\r\nmaxmemory_policy:volatile-lru\r\n",
            "# Memory\r\n",
            "# Memory\r\nmaxmemory_policy:noeviction-other\r\n",
        ] {
            let reply: String = cache
                .eval(
                    script,
                    std::slice::from_ref(&key),
                    &["claim", "owner", "input", "box", memory],
                )
                .await?;
            assert_eq!(reply, "unavailable");
            assert_eq!(
                decode(&reply).unwrap_err().code,
                "idempotency_storage_unavailable"
            );
            assert_eq!(cache.read::<i64>(redis::cmd("EXISTS").arg(&key)).await?, 0);
        }
        cache.db.close().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires isolated Envoy"]
    async fn exec_claim_cancellation_expiry_and_late_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        let cache = isolated_cache().await?;
        let target = "abcd12345678";
        let acquire = || Claim::acquire(cache.clone(), "test", "input".into(), target.into());
        let Decision::Submit(first) = acquire().await? else {
            panic!()
        };
        let ttl = || async { cache.read::<i64>(redis::cmd("PTTL").arg(&first.key)).await };
        assert!((86_390_000..=86_400_000).contains(&ttl().await?));
        let edit = |script| cache.eval::<i64>(script, std::slice::from_ref(&first.key), &[]);
        edit("return redis.call('PEXPIRE',KEYS[1],60000)").await?;
        first.update("retryable", "").await;

        // The independent claim task hasn't polled yet. It must observe its
        // write before compensating for the abandoned receiver.
        let mut cancelled = Box::pin(acquire());
        assert!(futures::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let fields = cache
                    .read::<Vec<String>>(
                        redis::cmd("HMGET")
                            .arg(&first.key)
                            .arg("state")
                            .arg("owner"),
                    )
                    .await
                    .unwrap();
                if fields[0] == "retryable" && fields[1] != first.token {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let Decision::Submit(second) = acquire().await? else {
            panic!()
        };
        assert_eq!(first.run::<String>("release", "", "").await?, "lost");
        assert_eq!(first.run::<String>("complete", "wrong", "").await?, "lost");
        assert_eq!(
            acquire().await.err().unwrap().code,
            "idempotency_in_progress"
        );
        edit("return redis.call('HSET',KEYS[1],'heartbeat',0)").await?;
        assert_eq!(acquire().await.err().unwrap().status, 422);
        second
            .complete(&CommandOutput {
                stdout: "late".into(),
                ..Default::default()
            })
            .await;
        let Decision::Replay {
            status: 200,
            body,
            bytes: 4,
            box_id,
        } = acquire().await?
        else {
            panic!()
        };
        assert_eq!(box_id, target);
        assert_eq!(
            serde_json::from_slice::<CommandOutput>(&body)?.stdout,
            "late"
        );
        assert!((1..=60000).contains(&ttl().await?));
        // Never pass a damaged target from the replay record to the audit log.
        edit("return redis.call('HSET',KEYS[1],'target','private/data')").await?;
        let err = acquire().await.err().unwrap();
        assert_eq!((err.status, err.code), (503, CORRUPT.code));
        edit("return redis.call('HSET',KEYS[1],'target','abcd12345678','response','new')").await?;
        let err = acquire().await.err().unwrap();
        assert_eq!((err.status, err.code), (503, CORRUPT.code));
        // A reply that cannot be read as UTF-8 is a storage error.
        edit("return redis.call('HSET',KEYS[1],'response','{'..string.char(255))").await?;
        let err = acquire().await.err().unwrap();
        assert_eq!((err.status, err.code), (503, STORAGE.code));
        edit("return redis.call('PEXPIRE',KEYS[1],0)").await?;
        let Decision::Submit(new) = acquire().await? else {
            panic!()
        };
        assert_ne!(new.token, second.token);
        new.update("release", "").await;
        cache.db.close().await?;
        Ok(())
    }
}
