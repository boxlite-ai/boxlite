use super::*;
use cp_contracts::dispatch::{ConfirmResultResponse, ConfirmResultsResponse, RunnerResponse};
use cp_rpc::Server;
use std::sync::Mutex;

#[derive(Clone, Copy)]
enum Mode {
    Normal,
    Large,
    Old,
    WrongProcess,
    Truncated,
    Error,
}

async fn wave(n: usize, frame: usize, mode: Mode) -> (Vec<bool>, Vec<usize>) {
    let cfg = Config {
        frame_bytes: frame,
        ..Config::default()
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let server = Server::dispatch(([127, 0, 0, 1], 0).into(), cfg.clone(), move || {
        let log = log.clone();
        move |request: RunnerRequest| {
            let log = log.clone();
            async move {
                let reply = match request.msg.unwrap() {
                    Request::ConfirmResult(item) => {
                        assert_eq!(item.runner_process_id, "process");
                        log.lock().unwrap().push(1);
                        Reply::ConfirmResult(ConfirmResultResponse {
                            outcome: ConfirmOutcome::Confirmed as i32,
                        })
                    }
                    Request::ConfirmResults(batch) => {
                        assert!(batch.encoded_len() <= MAX_CONFIRM_BYTES);
                        assert!(batch.items.iter().all(|i| i.runner_process_id == "process"));
                        let count = batch.items.len();
                        log.lock().unwrap().push(count);
                        let mut response = ConfirmResultsResponse {
                            runner_process_id: "process".into(),
                            outcomes: vec![ConfirmOutcome::Confirmed as i32; count],
                        };
                        match mode {
                            Mode::Old => Reply::Error("unknown runner method".into()),
                            Mode::Error => Reply::Error("journal transaction failed".into()),
                            Mode::WrongProcess => {
                                response.runner_process_id = "other".into();
                                Reply::ConfirmResults(response)
                            }
                            Mode::Truncated => {
                                response.outcomes.pop();
                                Reply::ConfirmResults(response)
                            }
                            Mode::Normal | Mode::Large => {
                                for (i, item) in batch.items.iter().enumerate() {
                                    if item.operation_id == "op-1" {
                                        response.outcomes[i] =
                                            ConfirmOutcome::VersionMismatch as i32;
                                    }
                                }
                                Reply::ConfirmResults(response)
                            }
                        }
                    }
                    _ => panic!(),
                };
                Ok(RunnerResponse { msg: Some(reply) })
            }
        }
    })
    .await
    .unwrap();

    let client = Arc::new(Client::new(server.addr(), cfg.clone()).unwrap());
    let weak = Arc::downgrade(&client);
    let (tx, rx) = mpsc::channel(n);
    let submit = async move {
        futures::future::join_all((0..n).map(|i| {
            let item = ConfirmResultRequest {
                runner_process_id: "process".into(),
                org_id: if matches!(mode, Mode::Large) {
                    "a".repeat(255)
                } else {
                    "org".into()
                },
                operation_id: format!("op-{i}"),
                result_version: 1,
                attempt_no: 1,
            };
            confirm(&tx, &weak, item)
        }))
        .await
    };
    // Queue this wave on its first poll before the receiver starts draining.
    let (answers, ()) = tokio::join!(biased; submit, run(client, rx, cfg));
    server.shutdown().await.unwrap();
    let sizes = calls.lock().unwrap().clone();
    (answers.into_iter().map(|x| x.is_ok()).collect(), sizes)
}

#[tokio::test]
async fn results_are_positional_and_batches_are_bounded() {
    for n in [32, 64, 128, 130] {
        let (answers, sizes) = wave(n, 8192, Mode::Normal).await;
        assert_eq!(answers, (0..n).map(|i| i != 1).collect::<Vec<_>>());
        assert_eq!(sizes, if n == 130 { vec![128, 2] } else { vec![n] });
    }
    for (n, frame, mode) in [(32, 512, Mode::Normal), (128, 65536, Mode::Large)] {
        let (answers, sizes) = wave(n, frame, mode).await;
        assert_eq!(answers, (0..n).map(|i| i != 1).collect::<Vec<_>>());
        assert!(sizes.len() > 1);
        assert_eq!(sizes.iter().sum::<usize>(), n);
    }
}

#[tokio::test]
async fn only_explicit_legacy_responses_allow_unary_fallback() {
    assert_eq!(wave(1, 1024, Mode::Normal).await, (vec![true], vec![1]));
    assert_eq!(
        wave(3, 1024, Mode::Old).await,
        (vec![true; 3], vec![3, 1, 1, 1])
    );
    for mode in [Mode::WrongProcess, Mode::Truncated, Mode::Error] {
        assert_eq!(wave(3, 1024, mode).await, (vec![false; 3], vec![3]));
    }
}
