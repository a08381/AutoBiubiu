use super::*;

#[test]
fn ipc_contract_matches_rust_actions_and_payload_examples() {
    let actions: HashSet<_> = crate::ipc::ENGINE_ACTIONS
        .iter()
        .chain(crate::ipc::SERVICE_ACTIONS)
        .copied()
        .collect();
    let contract = ipc_contract().as_object().unwrap();
    assert_eq!(
        actions.len(),
        crate::ipc::ENGINE_ACTIONS.len() + crate::ipc::SERVICE_ACTIONS.len()
    );
    assert_eq!(actions, contract.keys().map(String::as_str).collect());
    for (action, schema) in contract {
        assert!(
            contract_valid(&schema["valid"], schema),
            "valid payload rejected for {action}"
        );
        assert!(
            !contract_valid(&schema["invalid"], schema),
            "invalid payload accepted for {action}"
        );
    }
}

#[test]
fn completion_message_reports_only_confirmed_membership_extension() {
    let started_at = 1_000_000;
    let before = started_at + 10 * 86_400_000;
    for (delta, expected, text) in [
        (49 * 3_600_000, 49 * 3600, "2 天 1 小时"),
        (3_599_999, 3600, "1 小时"),
        (1_800_000, 1800, "30 分钟"),
        (5_400_000, 5400, "1 小时 30 分钟"),
        (-1_000, 0, "0 小时"),
    ] {
        let seconds = membership_earned_seconds(before, before + delta);
        assert_eq!(seconds, expected);
        assert_eq!(membership_duration(seconds), text);
    }
}

#[test]
fn legacy_membership_logs_import_without_inventing_acceleration_time() {
    let events = [
            json!({"time":1_767_000_000_000_i64,"message":"活动完成！你本次运行共获得 2 天 1 小时会员时长"}).to_string(),
            json!({"time":1_767_000_000_100_i64,"message":"开始加速 测试游戏"}).to_string(),
            json!({"time":1_767_000_000_200_i64,"message":"活动完成！你本次运行共获得 0 小时会员时长"}).to_string(),
        ]
        .join("\n");
    assert_eq!(
        json!(import_legacy_membership_history(
            events.as_bytes(),
            &restore_run(
                json!({"results":[{"time":1_767_000_000_300_i64,"prizeName":"全平台会员99小时"}]})
            )
            .unwrap()
            .results,
            &[],
        )),
        json!([
            {"time":1_767_000_000_000_i64,"membershipSeconds":49 * 3600,"accelerationSeconds":null},
            {"time":1_767_000_000_200_i64,"membershipSeconds":0,"accelerationSeconds":null}
        ])
    );
}

#[test]
fn legacy_membership_prizes_are_used_when_completion_summaries_are_missing() {
    let results = restore_run(json!({"results":[
        {"time":1_767_000_000_000_i64,"prizeName":"全平台会员3小时"},
        {"time":1_767_000_000_100_i64,"prizeName":"3小时全平台会员"},
        {"time":1_767_000_000_200_i64,"prizeName":"游戏道具1小时"},
        {"time":1_767_000_000_300_i64,"prizeName":"会员权益"},
        {"time":1_767_000_000_400_i64,"prizeName":"全平台会员3小时","detail":{"grantStatus":0}}
    ]}))
    .unwrap()
    .results;
    assert_eq!(
        json!(import_legacy_membership_history(b"", &results, &[])),
        json!([
            {"time":1_767_000_000_000_i64,"membershipSeconds":10_800,"accelerationSeconds":null},
            {"time":1_767_000_000_100_i64,"membershipSeconds":10_800,"accelerationSeconds":null}
        ])
    );
}

#[test]
fn typed_prize_totals_deduplicate_ids_and_require_confirmed_grants() {
    let run = restore_run(json!({"results":[
        {"inventoryDetailId":42,"prizeName":"全平台会员3小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":"42","prizeName":"全平台会员9小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":42.0,"prizeName":"全平台会员99小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":"00042","prizeName":"全平台会员30分钟","detail":{"grantStatus":1}},
        {"inventoryDetailId":43,"prizeName":"会员1小时","detail":{"grantStatus":0}},
        {"inventoryDetailId":44,"prizeName":"游戏道具1小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":null,"prizeName":"会员1小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":"","prizeName":"会员1小时","detail":{"grantStatus":1}},
        {"inventoryDetailId":45,"prizeName":"会员1小时","detail":{"grantStatus":"1"}},
        {"prizeName":"会员1小时","detail":{"grantStatus":1}},
        {"activityId":"anniversary","prizeName":"会员1天1小时"},
        {"activityId":"anniversary","prizeName":"会员9223372036854775807天"}
    ]}))
    .unwrap();
    assert_eq!(confirmed_prize_seconds(&run.results), 10800 + 1800 + 90000);
}

#[tokio::test]
async fn backfills_only_granted_rewards_for_unrecorded_rounds_once() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let reward = |time: i64, id: i64, status: i64| {
        json!({"time":time,"inventoryDetailId":id,
            "prizeName":"全平台会员3小时","detail":{"grantStatus":status}})
    };
    let history = json!([{"time":5,"membershipSeconds":10800,"accelerationSeconds":null},
            {"time":35,"membershipSeconds":7200,"accelerationSeconds":60.5}]);
    let pending = json!({"kind":"draw-reconcile","activityId":"a"});
    let results = json!([
        reward(5, 1, 1),
        reward(8, 7, 1),
        reward(11, 5, 1),
        reward(12, 1, 1),
        reward(13, 2, 1),
        reward(14, 2, 1),
        reward(15, 3, 0),
        reward(24, 4, 1),
        reward(33, 5, 1),
        reward(42, 6, 1)
    ]);
    storage
        .write(
            "run.json",
            &json!({"durationHistory":history,"pending":pending,"results":results}),
        )
        .await
        .unwrap();
    for (time, level, message) in [
        (1, "info", "开始执行 1 组游戏任务"),
        (6, "error", STOPPED),
        (7, "info", "开始执行 1 组游戏任务"),
        (9, "info", "本轮执行结束，请查看任务与奖品记录"),
        (10, "info", "开始执行 2 组游戏任务"),
        (16, "info", "应用更新（当前版本）：没有更新的正式版本"),
        (17, "error", STOPPED),
        (20, "info", "开始执行 3 组游戏任务"),
        (26, "error", "活动详情缺少 activeInfo"),
        (30, "info", "开始执行 1 组游戏任务"),
        (36, "info", "活动完成！你本次运行共获得 2 小时会员时长"),
        (40, "info", "开始执行 1 组游戏任务"),
    ] {
        storage
            .log(&json!({"time":time,"level":level,"message":message}))
            .await
            .unwrap();
    }
    let log_path = storage.dir().join("events.jsonl");
    let mut events = std::fs::read(&log_path).unwrap();
    events.extend_from_slice(b"{\"message\":\"\xe4");
    std::fs::write(&log_path, &events).unwrap();
    for _ in 0..2 {
        let engine = fixture(&Mock::new(3, 0), storage.clone()).await;
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["pending"], pending);
        assert_eq!(run["results"], results);
        assert_eq!(
            run["durationHistory"],
            json!([history[0],
                {"time":8,"membershipSeconds":10800,"accelerationSeconds":null},
                {"time":13,"membershipSeconds":10800,"accelerationSeconds":null},
                {"time":24,"membershipSeconds":10800,"accelerationSeconds":null},history[1]])
        );
    }
    assert_eq!(std::fs::read(log_path).unwrap(), events);
}

#[tokio::test]
async fn archive_keeps_order_and_counts_only_this_runs_prizes() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(3, 0);
    mock.data.lock().unwrap().membership = json!({});
    let results: Vec<_> = (0..512).map(|id| json!({"legacy":id})).collect();
    let durations = vec![json!({"time":1,"membershipSeconds":2}); 512];
    storage
        .write(
            "run.json",
            &json!({"results":results,"durationHistory":durations,"rewardHistoryReconciled":true}),
        )
        .await
        .unwrap();
    let engine = fixture(&mock, storage.clone()).await;
    let start = engine.begin_run(None, "归档测试").await.unwrap();
    engine.log("普通运行日志", "info").await.unwrap();
    assert!(storage.read("run.json", Value::Null).await.unwrap()["logs"]
        .as_array()
        .unwrap()
        .is_empty());
    engine
        .change(|r| {
            r.results.push(
                serde_json::from_value(json!({"activityId":"anniversary","prizeName":"会员1小时"}))
                    .unwrap(),
            )
        })
        .await
        .unwrap();
    engine
        .finish_run(Some(start), Ok((true, "完成".into())))
        .await
        .unwrap();
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["results"].as_array().unwrap().len(), 256);
    assert_eq!(saved["durationHistory"].as_array().unwrap().len(), 256);
    let mut archive = storage.read("run-history.json", Value::Null).await.unwrap();
    archive["results"]
        .as_array_mut()
        .unwrap()
        .push(json!({"legacy":999}));
    storage.write("run-history.json", &archive).await.unwrap();
    let restored = fixture(&mock, storage).await;
    let run = &restored.snapshot().await["run"];
    assert_eq!(run["results"].as_array().unwrap()[..512], results);
    assert_eq!(run["durationHistory"][512]["membershipSeconds"], 3600);
    assert_eq!(run["results"], engine.snapshot().await["run"]["results"]);
    let stale = RunStart {
        time: now_ms(),
        expires_at: None,
        result_count: usize::MAX,
    };
    restored
        .finish_run(Some(stale), Ok((true, "完成".into())))
        .await
        .unwrap();
    assert_eq!(
        restored.snapshot().await["run"]["durationHistory"][513]["membershipSeconds"],
        0
    );
}

#[tokio::test]
async fn persists_empty_legacy_history_reconciliation() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(3, 0);
    Engine::new(Box::new(MockService(mock)), storage.clone(), 0)
        .await
        .unwrap();
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["rewardHistoryReconciled"], true);
}

#[tokio::test]
async fn legacy_pending_records_keep_their_fields_and_block_both_queues() {
    for kind in [
        "claim",
        "draw",
        "anniversary",
        "claim-reconcile",
        "draw-reconcile",
    ] {
        for task_id in [json!(1), json!("001")] {
            for sparse in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let storage = Storage::new(root.path().to_owned()).unwrap();
                let mock = Mock::new(2, 0);
                let pending = if sparse {
                    json!({"kind":kind})
                } else {
                    json!({"kind":kind,"activityId":"a","taskId":task_id,"startedAt":123,
                            "beforeTickets":2,"inventoryDetailId":task_id,"legacyField":"保留旧字段"})
                };
                storage
                    .write("run.json", &json!({"status":"running","pending":pending}))
                    .await
                    .unwrap();
                let engine = Engine::new(Box::new(MockService(mock.clone())), storage.clone(), 0)
                    .await
                    .unwrap();
                assert_eq!(engine.snapshot().await["run"]["pending"], pending);
                assert_eq!(
                    storage.read("run.json", Value::Null).await.unwrap()["pending"],
                    pending
                );
                for (action, payload) in [
                    ("start", json!({"ids":["a"],"autoClickTasks":false})),
                    ("anniversary-start", json!({"draw":true})),
                ] {
                    assert!(engine
                        .dispatch(action, payload)
                        .await
                        .unwrap_err()
                        .contains("待核对"));
                }
                assert!(mock.events().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn invalid_pending_records_fail_at_restore_without_overwriting_evidence() {
    for pending in [
        json!(false),
        json!({}),
        json!({"kind":"unknown"}),
        json!({"kind":"claim","taskId":true}),
        json!({"kind":"draw","beforeTickets":-1}),
        json!({"kind":"anniversary","startedAt":"invalid"}),
        json!({"kind":"draw-reconcile","inventoryDetailId":{"id":1}}),
    ] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage
            .write("run.json", &json!({"pending":pending}))
            .await
            .unwrap();
        let path = root.path().join("run.json");
        let saved = std::fs::read(&path).unwrap();
        let mock = Mock::new(2, 0);
        let error = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .err()
            .unwrap();
        assert!(error.contains("pending"), "{error}");
        assert_eq!(std::fs::read(path).unwrap(), saved);
        assert!(mock.events().is_empty());
    }
}

#[tokio::test]
async fn invalid_run_control_fields_fail_before_service_requests_or_file_changes() {
    for saved in [
        json!({"status":"unknown"}),
        json!({"elapsed":-0.5}),
        json!({"elapsed":"10"}),
        json!({"acceleratedSecondsTotal":-1}),
        json!({"autoClickTasks":"false"}),
        json!({"anniversary":1}),
        json!({"selectedIds":["a",1]}),
        json!({"startedAt":1.5}),
        json!({"logs":{}}),
    ] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage.write("run.json", &saved).await.unwrap();
        let path = root.path().join("run.json");
        let original = std::fs::read(&path).unwrap();
        let mock = Mock::new(2, 0);
        assert!(Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .is_err());
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(mock.events().is_empty());
    }
}

#[tokio::test]
async fn invalid_nested_run_records_keep_the_original_file_and_pending() {
    for record in [
        json!({"logs":[false]}),
        json!({"logs":[{"time":true,"message":"旧日志"}]}),
        json!({"logs":[{"level":1}]}),
        json!({"logs":[{"message":{}}]}),
        json!({"results":[[]]}),
        json!({"results":[{"time":false}]}),
        json!({"results":[{"activityId":1}]}),
        json!({"results":[{"activityName":[]}]}),
        json!({"results":[{"inventoryDetailId":true}]}),
        json!({"results":[{"inventoryDetailId":{"id":42}}]}),
        json!({"results":[{"beforeTickets":-1}]}),
        json!({"results":[{"beforeTickets":1.5}]}),
        json!({"results":[{"prizeName":42}]}),
        json!({"durationHistory":[{"time":"1","membershipSeconds":0}]}),
        json!({"durationHistory":[{"time":1,"membershipSeconds":null}]}),
        json!({"durationHistory":[{"time":1,"membershipSeconds":-0.5}]}),
        json!({"durationHistory":[{"time":1,"membershipSeconds":"3600"}]}),
        json!({"durationHistory":[{"time":1,"membershipSeconds":0,"accelerationSeconds":-1}]}),
        json!({"durationHistory":[{"time":1,"membershipSeconds":0,"accelerationSeconds":"1"}]}),
    ] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mut saved = record;
        saved["pending"] = json!({"kind":"draw-reconcile","inventoryDetailId":"00042"});
        storage.write("run.json", &saved).await.unwrap();
        let path = root.path().join("run.json");
        let original = std::fs::read(&path).unwrap();
        let mock = Mock::new(2, 0);
        let error = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .err()
            .unwrap();
        assert!(error.contains("运行记录"), "{error}");
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(mock.events().is_empty());
    }
}

#[test]
fn execution_dates_match_planner_numeric_string_semantics() {
    let now = now_ms();
    for string_dates in [false, true] {
        let date = |time: i64| {
            if string_dates {
                json!(time.to_string())
            } else {
                json!(time)
            }
        };
        assert!(check_activity(
            &json!({"startTime":date(now - 60_000),"endTime":date(now + 60_000)})
        )
        .is_ok());
        assert!(check_activity(
            &json!({"startTime":date(now + 60_000),"endTime":date(now + 120_000)})
        )
        .is_err());
        assert!(check_activity(&json!({"endTime":date(now - 60_000)})).is_err());
    }
    assert!(check_activity(&json!({})).is_ok());
    assert!(check_activity(&json!({"endTime":null})).is_err());
    assert!(check_activity(&json!({"endTime":"invalid date"})).is_ok());
    assert!(check_activity(&json!({"isOver":true})).is_err());
}

#[test]
fn restores_saved_state_and_marks_interrupted_runs() {
    let saved = json!({
        "status":"running", "day":"2026-11-08", "pending":null,
        "ownedGameId":42, "logs":[], "results":[], "message":"执行中",
        "durationHistory":[{"time":1,"membershipSeconds":3600,"accelerationSeconds":12.5}],
        "acceleratedSecondsTotal":12.5
    });
    let restored = restore_run(saved).unwrap();
    assert_eq!(restored.status, RunStatus::Interrupted);
    assert_eq!(
        restored.duration_history[0].membership_seconds.as_i64(),
        Some(3600)
    );
    assert_eq!(restored.accelerated_seconds_total, 12.5);
    assert_eq!(restored.owned_game_id, Some(42));
    assert_eq!(
        restore_run(json!({"ownedGameId":"42"}))
            .unwrap()
            .owned_game_id,
        Some(42)
    );
    assert!(restore_run(json!({"ownedGameId":42.5})).is_err());
    assert_eq!(
        restored.message,
        "上次运行中断；重新运行会核对服务器状态，并从零保守计时。"
    );

    let stopped = restore_run(json!({"status":"stopping","logs":[],"results":[]})).unwrap();
    assert_eq!(stopped.status, RunStatus::Interrupted);
    let completed = restore_run(json!({"status":"completed","logs":[],"results":[]})).unwrap();
    assert_eq!(completed.status, RunStatus::Completed);
    assert!(restore_run(json!({"logs":[],"results":[],"durationHistory":null})).is_err());
    assert!(restore_run(json!({"logs":[],"results":[],"durationHistory":[{"time":1}]})).is_err());
}

#[test]
fn claim_requires_claimed_status_or_a_verified_increase() {
    let previous = json!({"finishCount":1});
    let confirmed = json!({"status":2,"finishCount":1});
    assert!(claim_confirmed(Some(&confirmed), &previous, 1, 2));
    assert!(!claim_confirmed(Some(&confirmed), &previous, 1, 1));
    assert!(!claim_confirmed(Some(&confirmed), &previous, 2, 1));
    assert!(!claim_confirmed(Some(&confirmed), &json!({}), 0, 0));
    assert!(claim_confirmed(
        Some(&json!({"status":2,"finishCount":2})),
        &previous,
        0,
        0
    ));
    assert!(claim_confirmed(Some(&json!({"status":3})), &previous, 0, 0));
    assert!(!claim_confirmed(
        Some(&json!({"status":2})),
        &json!({}),
        0,
        0
    ));
    assert!(!claim_confirmed(None, &previous, 0, 1));
}
