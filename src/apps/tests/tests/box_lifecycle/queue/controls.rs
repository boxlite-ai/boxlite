//! Counterexamples use the same checker, isolated grant and real transition
//! frames. Mutations below are confined to each test's own Redis keys.
use super::*;

type Command = Vec<Vec<u8>>;

fn rejected<T>(result: Test<T>, reason: &str) -> Test {
    match result {
        Err(error) if error.to_string() == reason => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(format!("missed {reason}").into()),
    }
}

fn command(args: &[Vec<u8>]) -> redis::Cmd {
    let mut cmd = redis::cmd(std::str::from_utf8(&args[0]).unwrap());
    cmd.arg(&args[1..]);
    cmd
}

async fn first_reply(case: &Case<'_>, frame: &Command) -> Test {
    let listener = TcpListener::bind(support::LOCAL).await?;
    let addr = listener.local_addr()?;
    let (finish, drain) = oneshot::channel();
    let (mark, proof) = proxy::receipt();
    let (entered, ticket) = oneshot::channel();
    let mut first = Some((entered, mark));
    let inspect = async |ticket, args: &[Vec<u8>]| {
        require(args == frame, "unexpected retry payload")?;
        let Some((entered, mark)) = first.take() else {
            return Ok(None);
        };
        entered.send(ticket).map_err(|_| "lost first ticket")?;
        Ok(Some(mark))
    };
    let mut proxy = Box::pin(proxy::serve(listener, inspect, drain));
    let mut db = case.rig.redis.clone();
    let checks = async {
        let mut client = TcpStream::connect(addr).await?;
        let packed = command(frame).get_packed_command();
        let mut decoder = Default::default();
        db.hset::<_, _, _, ()>(&case.quota, "frozen", 1).await?;
        for expected in ["quota_refresh", "expired"] {
            client.write_all(&packed).await?;
            let value = redis::parse_redis_value_async(&mut decoder, &mut client).await?;
            require(
                matches!(value, redis::Value::BulkString(v) if v == expected.as_bytes()),
                "wrong control result",
            )?;
            if expected == "quota_refresh" {
                db.hdel::<_, _, ()>(&case.quota, "frozen").await?;
            }
        }
        rejected(
            proof.verify(ticket.await?, b"expired").await,
            "unexpected first script result",
        )?;
        Test::Ok(client)
    };
    let client = during(&mut proxy, checks).await?;
    finish.send(()).map_err(|_| "lost control drain")?;
    proxy.await?;
    drop(client);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn first_script_result_cannot_be_replaced_by_a_retry() -> Test {
    with_case(Delay::Admission, async |case| {
        let mut frames = vec![];
        case.run(|args| frames.push(args.to_vec())).await?;
        until(case.end, "first result controls", async {
            let [frame] = frames.as_slice() else {
                return Err("expected one admission".into());
            };
            let original = Write::from_command(case, frame, None)?.ok_or("missed admission")?;
            for index in 0..frame.len() {
                let mut bad = frame.clone();
                bad[index].push(b'x');
                require(
                    Write::from_command(case, &bad, None).is_err(),
                    "accepted malformed target",
                )?;
            }
            let mut other = frame.clone();
            let mut data = original.data.clone();
            data["phase"] = json!("Cancelling");
            other[15] = serde_json::to_vec(&data)?;
            require(
                Write::from_command(case, &other, None)?.is_none(),
                "selected another phase",
            )?;
            other[3] = Key::Operation(SLICE, &case.first.operation_id)
                .name(&case.rig.cfg.environment)?
                .into();
            other[14] = case.first.operation_id.as_bytes().to_vec();
            data = original.data.clone();
            data["id"] = json!(case.first.operation_id);
            other[15] = serde_json::to_vec(&data)?;
            require(
                Write::from_command(case, &other, None)?.is_none(),
                "selected another operation",
            )?;
            first_reply(case, frame).await?;
            let mut db = case.rig.redis.clone();
            db.del::<_, ()>(&case.limit).await?;
            let value = command(frame).query_async::<String>(&mut db).await?;
            require(value == "missing_grant", "expected missing grant")?;
            rejected(
                proxy::outcome(redis::Value::BulkString(value.into_bytes()), b"expired"),
                "unexpected first script result",
            )?;
            grant(case.rig, SLICE, 0).await?;
            let mut late = frame.clone();
            late[19] = b"1".to_vec();
            late[21] = b"live".to_vec();
            let value = command(&late).query_async::<String>(&mut db).await?;
            require(
                value == "conflict" && Write::from_command(case, &late, None).is_err(),
                "accepted a whole-request timeout",
            )?;
            rejected(
                case.await_peer(Instant::now() + Duration::from_millis(50))
                    .await,
                "peer did not finish",
            )?;
            case.absent(&original).await
        })
        .await
    })
    .await
}

async fn corrupt_samples(case: &Case<'_>, waiting: &Write) -> Test {
    let mut db = case.rig.redis.clone();
    let owner = &case.first.box_id;
    let key = format!("{}:used", case.quota);
    db.hset::<_, _, _, ()>(&key, owner, &case.id).await?;
    rejected(case.done(waiting).await, "unexpected ownership")?;
    db.hdel::<_, _, ()>(&key, owner).await?;
    db.hset::<_, _, _, ()>(&key, &waiting.projection.box_id, &case.first.operation_id)
        .await?;
    rejected(case.done(waiting).await, "unexpected ownership")?;
    db.hdel::<_, _, ()>(&key, &waiting.projection.box_id)
        .await?;
    db.hset::<_, _, _, ()>(&key, owner, &case.first.operation_id)
        .await?;
    db.zadd::<_, _, _, ()>(&case.checks, &key, -2).await?;
    rejected(case.done(waiting).await, "receipt index")?;
    db.zadd::<_, _, _, ()>(&case.checks, &key, -1).await?;
    let cancelling = format!("{}:0:{}", case.id, waiting.projection.op_rev + 1);
    db.zadd::<_, _, _, ()>(&case.checks, &cancelling, waiting.due)
        .await?;
    rejected(case.done(waiting).await, "stale cancellation index")?;
    db.zrem::<_, _, ()>(&case.checks, &cancelling).await?;
    db.hincr::<_, _, _, ()>(&case.quota, "revision", 1).await?;
    rejected(case.done(waiting).await, "unexpected quota revision")?;
    db.hincr::<_, _, _, ()>(&case.quota, "revision", -1).await?;
    let fields: Fields = db.hgetall(&case.record).await?;
    let mut data: Value = serde_json::from_str(&fields["data"])?;
    data["id"] = json!(case.first.operation_id);
    db.hset::<_, _, _, ()>(&case.record, "data", data.to_string())
        .await?;
    rejected(
        case.done(waiting).await,
        "operation projection or saved result",
    )?;
    db.hset::<_, _, _, ()>(&case.record, "data", &fields["data"])
        .await?;
    db.hset::<_, _, _, ()>(&case.record, "rev", waiting.projection.op_rev)
        .await?;
    rejected(
        case.done(waiting).await,
        "operation projection or saved result",
    )?;
    db.hset::<_, _, _, ()>(&case.record, "rev", &fields["rev"])
        .await?;
    case.done(waiting).await?;
    Ok(())
}

async fn extra_hold(case: &Case<'_>, waiting: &Write, binding: &Command) -> Test {
    let mut db = case.rig.redis.clone();
    let mut args = binding.clone();
    let mut rev = waiting.projection.op_rev + 2;
    let mut data: Value = serde_json::from_slice(&args[15])?;
    let mut view = CreateOperation::read(&serde_json::from_slice(&args[23])?)?;
    for (charge, phase, projected) in [
        ("hold", "Binding", "bound"),
        ("keep", "Dispatched", "authorized"),
        ("return", "Done", "done"),
    ] {
        args[12] = rev.to_string().into_bytes();
        rev += 1;
        view.op_rev = rev;
        view.phase = projected.into();
        data["phase"] = json!(phase);
        data["rev"] = json!(rev);
        if charge == "return" {
            data["quota_hold_id"] = Value::Null;
            view.quota_hold_id = None;
            args[17] = b"done".to_vec();
        }
        args[15] = serde_json::to_vec(&data)?;
        args[21] = b"any".to_vec();
        args[22] = format!("{}:1:{rev}", case.id).into_bytes();
        args[23] = serde_json::to_vec(&view.fields()?)?;
        args[24] = charge.as_bytes().to_vec();
        require(
            command(&args).query_async::<String>(&mut db).await? == "saved",
            "control transition failed",
        )?;
        let held: Fields = db.hgetall(format!("{}:held", case.quota)).await?;
        if charge != "return" {
            require(
                held.get(&view.box_id) == Some(&case.id),
                "hold not preserved",
            )?;
            rejected(case.done(waiting).await, "unexpected hold")?;
        }
    }
    let quota = case.controls(false).await?.0;
    require(
        quota["held"] == "0" && quota["revision"] == (case.revision + 4).to_string(),
        "expected exactly two extra quota changes",
    )?;
    require(
        case.rig.ledger().await?["holds"] == "0",
        "host control changed",
    )?;
    assert_no_submission(case.rig, &case.id)?;
    rejected(case.done(waiting).await, "unexpected quota revision")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_returned_hold_cannot_hide_an_extra_quota_change() -> Test {
    with_case(Delay::Promotion, async |case| {
        let mut frames = vec![];
        case.run(|args| frames.push(args.to_vec())).await?;
        until(case.end, "quota controls", async {
            let [first, promotion] = frames.as_slice() else {
                return Err("expected two writes".into());
            };
            let waiting = Write::from_command(case, first, None)?.ok_or("missing first write")?;
            let intent =
                Write::from_command(case, promotion, Some(&waiting))?.ok_or("missing promotion")?;
            let attempt = intent.attempt_key()?.name(&case.rig.cfg.environment)?;
            let mut db = case.rig.redis.clone();
            db.hset::<_, _, _, ()>(&attempt, "state", "closed").await?;
            rejected(case.unbound(&intent).await, "unexpected host attempt")?;
            db.del::<_, ()>(&attempt).await?;
            case.unbound(&intent).await?;
            corrupt_samples(case, &waiting).await?;
            extra_hold(case, &waiting, promotion).await
        })
        .await
    })
    .await
}
