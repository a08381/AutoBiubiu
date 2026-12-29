use super::*;

#[tokio::test]
async fn draw_limit_warns_about_remaining_tickets() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 51);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let activity = mock.data.lock().unwrap().activity.clone();
    engine.draw_tickets("a", activity).await.unwrap();
    let run = &engine.snapshot().await["run"];
    assert_eq!(run["results"].as_array().unwrap().len(), 50);
    let warning = run["logs"].as_array().unwrap().last().unwrap();
    assert_eq!(warning["level"], "warn");
    assert!(warning["message"].as_str().unwrap().contains("仍有 1 次"));
    assert!(run["pending"].is_null());
}

#[tokio::test]
async fn delayed_prize_detail_preserves_the_draw_on_success_and_failure() {
    for success in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 1);
        {
            let mut data = mock.data.lock().unwrap();
            data.membership = json!({"expiresAt":now_ms() - 600_000});
            data.renew_on_draw = Some(now_ms() + 3_600_000);
            data.prize_detail = Some(if success {
                Ok(json!({"awardName":"会员1小时", "grantStatus":1}))
            } else {
                Err("详情暂不可用".to_owned())
            });
        }
        let engine = fixture(&mock, storage.clone()).await;
        engine
            .change(|run| run.started_at = Some(now_ms() - 300_000))
            .await
            .unwrap();
        let start = Instant::now();
        assert!(execute(&engine).await);
        assert!(start.elapsed() >= Duration::from_millis(1200));
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(
            saved["durationHistory"][0]["membershipSeconds"],
            if success { 3600 } else { 0 }
        );
        assert!(saved["pending"].is_null());
        assert_eq!(saved["results"].as_array().unwrap().len(), 1);
        let record = &saved["results"][0];
        assert_eq!(record["inventoryDetailId"], "0042");
        assert_eq!(
            record["prizeName"],
            if success {
                "会员1小时"
            } else {
                "测试奖品"
            }
        );
        assert_eq!(record["detail"]["grantStatus"] == 1, success);
        assert_eq!(mock.events().iter().filter(|e| *e == "prize").count(), 1);
    }
}

#[tokio::test]
async fn stopping_before_send_removes_only_the_unsent_marker() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(2, 0);
    let engine = fixture(&mock, storage.clone()).await;
    engine.busy.store(true, Ordering::SeqCst);
    let client = engine.service.lock().await;
    let claim = {
        let engine = engine.clone();
        tokio::spawn(async move {
            engine
                .mutation(Mutation::Claim {
                    activity_id: "a",
                    task_id: OperationId::Number(1.into()),
                })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while engine.run.lock().await.pending.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    engine.dispatch("stop", json!({})).await.unwrap();
    drop(client);
    assert_eq!(claim.await.unwrap().unwrap_err(), STOPPED);
    assert!(mock.events().is_empty());
    assert!(engine.run.lock().await.pending.is_none());
    assert!(storage.read("run.json", Value::Null).await.unwrap()["pending"].is_null());
}

#[tokio::test]
async fn queue_claims_ready_task_draws_and_publishes_connection() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(2, 0);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    assert!(execute(&engine).await);
    let snapshot = engine.snapshot().await;
    assert_eq!(snapshot["authenticated"], true);
    assert_eq!(snapshot["run"]["status"], "completed");
    assert!(snapshot["run"]["pending"].is_null());
    assert_eq!(snapshot["run"]["results"][0]["prizeName"], "测试奖品");
    assert_eq!(mock.events().iter().filter(|e| *e == "claim").count(), 1);
    assert_eq!(mock.events().iter().filter(|e| *e == "draw").count(), 1);
    assert!(!mock.events().iter().any(|e| e == "start"));
}

#[tokio::test]
async fn claim_pending_requires_a_saved_request_and_survives_timeout_and_restart() {
    for task_id in [json!(1), json!("001"), json!(9_007_199_254_740_993_u64)] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(2, 0);
        mock.data.lock().unwrap().claim_error = Some(ApiError {
            message: "模拟领取超时".to_owned(),
            definitive: false,
        });
        {
            let mut data = mock.data.lock().unwrap();
            data.activity["tasks"][0]["id"] = task_id.clone();
            let mapping = data.mappings["a:1"].take();
            data.mappings[format!("a:{}", crate::domain::value_id(&task_id))] = mapping;
        }
        let engine = fixture(&mock, storage.clone()).await;
        let path = root.path().join("run.json");
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();
        assert!(engine
            .mutation(Mutation::Claim {
                activity_id: "a",
                task_id: serde_json::from_value(task_id.clone()).unwrap(),
            })
            .await
            .is_err());
        assert!(engine.log("写入失败", "error").await.is_err());
        assert!(mock.events().is_empty());
        assert_eq!(
            engine.snapshot().await["run"],
            serde_json::from_slice::<Value>(&saved).unwrap()
        );
        std::fs::write(path, saved).unwrap();
        assert!(!execute(&engine).await);
        assert_eq!(engine.snapshot().await["run"]["pending"]["kind"], "claim");
        assert_eq!(
            storage.read("run.json", Value::Null).await.unwrap()["pending"]["kind"],
            "claim"
        );
        let pending = storage.read("run.json", Value::Null).await.unwrap()["pending"].clone();
        assert_eq!(pending["activityId"], "a");
        assert_eq!(pending["taskId"], task_id);
        assert!(pending["startedAt"].as_i64().is_some());
        assert_eq!(
            mock.data.lock().unwrap().claims,
            [("a".to_owned(), task_id)]
        );
        let restored = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .unwrap();
        assert_eq!(restored.snapshot().await["run"]["pending"], pending);
        assert!(restored
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .is_err());
        assert!(!mock.events().iter().any(|e| e == "draw"));
    }
}

#[tokio::test]
async fn successful_claim_with_failed_refresh_is_still_pending() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(2, 0);
    mock.data.lock().unwrap().refresh_after_claim_fails = true;
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    execute(&engine).await;
    let run = &engine.snapshot().await["run"];
    assert_eq!(run["pending"]["kind"], "claim");
    assert!(run["message"].as_str().unwrap().contains("测试任务"));
    assert_eq!(mock.events().iter().filter(|e| *e == "claim").count(), 1);
    assert!(!mock.events().iter().any(|e| e == "draw"));
}

#[tokio::test]
async fn unchanged_tickets_keeps_draw_result_and_blocks_repeat() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 1);
    mock.data.lock().unwrap().unchanged_tickets = true;
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let engine = fixture(&mock, storage.clone()).await;
    execute(&engine).await;
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["pending"]["kind"], "draw-reconcile");
    assert_eq!(saved["results"].as_array().unwrap().len(), 1);
    assert_eq!(saved["results"][0]["result"]["rightsName"], "测试奖品");
    let restored = fixture(&mock, storage).await;
    assert_eq!(
        restored.snapshot().await["run"]["pending"],
        saved["pending"]
    );
    assert_eq!(
        restored.snapshot().await["run"]["results"],
        saved["results"]
    );
    assert!(restored
        .dispatch(
            crate::ipc::START,
            json!({"ids":["a"],"autoClickTasks":false}),
        )
        .await
        .is_err());
    assert_eq!(mock.events().iter().filter(|e| *e == "draw").count(), 1);
}

#[tokio::test]
async fn draw_timeout_keeps_the_saved_request_and_blocks_resubmission() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(3, 1);
    mock.data.lock().unwrap().draw_error = Some(ApiError::unknown("模拟抽奖超时"));
    let engine = fixture(&mock, storage.clone()).await;
    assert!(!execute(&engine).await);
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["pending"]["kind"], "draw");
    assert_eq!(saved["pending"]["activityId"], "a");
    assert_eq!(saved["pending"]["activityName"], "测试活动");
    assert_eq!(saved["pending"]["beforeTickets"], 1);
    assert!(saved["pending"]["startedAt"].as_i64().is_some());
    assert!(saved["results"].as_array().unwrap().is_empty());
    let restored = fixture(&mock, storage).await;
    assert_eq!(
        restored.snapshot().await["run"]["pending"],
        saved["pending"]
    );
    assert!(restored
        .dispatch("start", json!({"ids":["a"],"autoClickTasks":false}))
        .await
        .unwrap_err()
        .contains("待核对"));
    assert_eq!(
        mock.events()
            .iter()
            .filter(|event| *event == "draw")
            .count(),
        1
    );
}

#[tokio::test]
async fn interrupted_acceleration_finishes_the_claim_before_cleanup() {
    for user_stop in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(1, 0);
        mock.hold_claim.store(true, Ordering::SeqCst);
        let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let test_engine = Arc::get_mut(&mut engine).unwrap();
        test_engine.tick = Duration::from_millis(25);
        test_engine.buffer = 0.0;
        engine.busy.store(true, Ordering::SeqCst);
        let worker = tokio::spawn({
            let engine = engine.clone();
            async move { execute(&engine).await }
        });
        tokio::time::timeout(Duration::from_secs(3), mock.claim_entered.notified())
            .await
            .unwrap();
        if user_stop {
            engine.stop().await.unwrap();
        } else {
            mock.data.lock().unwrap().acceleration["gameId"] = json!(43);
            tokio::time::timeout(Duration::from_secs(1), mock.switched_game.notified())
                .await
                .unwrap();
        }
        assert_eq!(engine.cancelled.load(Ordering::SeqCst), user_stop);
        assert!(!worker.is_finished());
        mock.claim_release.notify_one();
        assert!(!worker.await.unwrap());
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["status"], if user_stop { "stopped" } else { "error" });
        assert!(run["pending"].is_null() && run["ownedGameId"].is_null());
        assert!(!mock.events().iter().any(|e| e == "draw"));
    }
}

#[tokio::test]
async fn acceleration_time_keeps_accumulating_during_a_slow_claim() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    mock.hold_claim.store(true, Ordering::SeqCst);
    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let test_engine = Arc::get_mut(&mut engine).unwrap();
    test_engine.tick = Duration::from_secs(1);
    test_engine.buffer = 0.0;
    let worker = tokio::spawn({
        let engine = engine.clone();
        async move {
            tokio::time::timeout(
                Duration::from_secs(35),
                engine.run_worker(Queue::Activities(vec!["a".to_owned()])),
            )
            .await
            .unwrap()
        }
    });
    tokio::time::timeout(Duration::from_secs(5), mock.claim_entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15_100)).await;
    mock.claim_release.notify_one();
    assert!(worker.await.unwrap());
    assert!(
        engine.snapshot().await["run"]["acceleratedSecondsTotal"]
            .as_f64()
            .unwrap()
            > 15.0
    );
}

#[tokio::test]
async fn stopping_waits_for_claim_but_never_starts_a_draw() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(2, 0);
    mock.hold_claim.store(true, Ordering::SeqCst);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    engine.busy.store(true, Ordering::SeqCst);
    let task = {
        let engine = engine.clone();
        tokio::spawn(async move { execute(&engine).await })
    };
    tokio::time::timeout(Duration::from_secs(3), mock.claim_entered.notified())
        .await
        .unwrap();
    engine.stop().await.unwrap();
    assert!(!task.is_finished());
    mock.claim_release.notify_one();
    assert!(!task.await.unwrap());
    assert_eq!(engine.snapshot().await["run"]["status"], "stopped");
    let run = &engine.snapshot().await["run"];
    assert_eq!(
        run["logs"].as_array().unwrap().last().unwrap()["level"],
        "info"
    );
    assert!(run["durationHistory"].as_array().unwrap().is_empty());
    assert!(!mock.events().iter().any(|e| e == "draw"));
}

#[tokio::test]
async fn stopped_run_saves_verified_time_and_counts_its_membership_only_once() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 1);
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mut engine = fixture(&mock, storage.clone()).await;
    {
        let mut data = mock.data.lock().unwrap();
        data.membership["expiresAt"] = json!(now_ms() + 2 * 86_400_000);
        data.renew_on_draw = Some(data.membership["expiresAt"].as_i64().unwrap() + 3 * 3_600_000);
    }
    Arc::get_mut(&mut engine).unwrap().tick = Duration::from_millis(20);
    engine.busy.store(true, Ordering::SeqCst);
    let worker = tokio::spawn({
        let engine = engine.clone();
        async move { execute(&engine).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while engine.snapshot().await["run"]["elapsed"].as_f64().unwrap() == 0.0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    engine.stop().await.unwrap();
    assert!(!worker.await.unwrap());
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["status"], "stopped");
    assert!(saved["ownedGameId"].is_null());
    assert_eq!(saved["durationHistory"][0]["membershipSeconds"], 10800);
    assert_eq!(
        saved["durationHistory"][0]["accelerationSeconds"],
        saved["acceleratedSecondsTotal"]
    );
    let last = saved["logs"].as_array().unwrap().last().unwrap();
    assert_eq!(last["level"], "info");
    assert!(last["message"].as_str().unwrap().contains("本轮已核验加速"));
    let restored = fixture(&mock, storage).await;
    assert_eq!(
        restored.snapshot().await["run"]["durationHistory"],
        saved["durationHistory"]
    );
}

#[tokio::test]
async fn failed_round_keeps_pending_and_only_uses_new_confirmed_prizes_when_offline() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    mock.data.lock().unwrap().membership = crate::membership::unavailable();
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let yesterday = now_ms() - 86_400_000;
    engine
        .change(|run| {
            run.started_at = Some(yesterday);
            run.results = restore_run(
                json!({"results":[{"activityId":"anniversary","prizeName":"全平台会员12小时"}]}),
            )
            .unwrap()
            .results;
        })
        .await
        .unwrap();
    let start = engine.begin_run(None, "正在执行").await.unwrap();
    mock.data.lock().unwrap().membership = json!({"expiresAt":now_ms() + 86_400_000});
    engine
        .change(|run| {
            run.pending = Some(json!({"kind":"draw-reconcile"}));
            run.accelerated_seconds_total = 101.25;
            run.results.extend(restore_run(json!({"results":[
                {"inventoryDetailId":42,"prizeName":"全平台会员3小时","detail":{"grantStatus":1}},
                {"inventoryDetailId":"42","prizeName":"全平台会员3小时","detail":{"grantStatus":1}},
                {"inventoryDetailId":43,"prizeName":"全平台会员1小时","detail":{"grantStatus":0}}
            ]})).unwrap().results);
        })
        .await
        .unwrap();
    assert!(!engine
        .finish_run(Some(start), Err("活动核对失败".to_owned()))
        .await
        .unwrap());
    let run = &engine.snapshot().await["run"];
    assert_eq!(run["status"], "error");
    assert_eq!(run["pending"]["kind"], "draw-reconcile");
    assert_eq!(
        run["durationHistory"],
        json!([{"time":yesterday,"membershipSeconds":10800,"accelerationSeconds":101.25}])
    );
    assert_eq!(mock.events(), ["membership", "membership"]);
}

#[tokio::test]
async fn shutdown_only_follows_a_successful_queue_and_cancel_runs_once() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for successful in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        mock.data.lock().unwrap().refresh_after_claim_fails = !successful;
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        engine
            .port
            .store(port.local_addr().unwrap().port(), Ordering::SeqCst);
        engine
            .dispatch(
                "app-settings",
                json!({"shutdownAfterCompletion":true,"closeBehavior":"background"}),
            )
            .await
            .unwrap();
        engine
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .unwrap();
        engine.worker.lock().await.take().unwrap().await.unwrap();
        if !successful {
            assert!(engine.pending_shutdown().is_none());
            assert!(engine.shutdown_commands.lock().unwrap().is_empty());
            continue;
        }
        assert!(engine.pending_shutdown().unwrap() > now_ms());
        for action in ["start", "anniversary-start"] {
            assert_eq!(
                engine
                    .dispatch(
                        action,
                        if action == crate::ipc::START {
                            json!({"ids":["a"],"autoClickTasks":false})
                        } else {
                            json!({"draw":false})
                        },
                    )
                    .await
                    .unwrap_err(),
                "请先取消自动关机，再启动任务"
            );
        }
        engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
        engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
        assert!(engine.pending_shutdown().is_none());
        assert_eq!(
            *engine.shutdown_commands.lock().unwrap(),
            [&["/s", "/t", "30"][..], &["/a"][..]]
        );
    }
}

#[tokio::test]
async fn expired_shutdown_clears_on_poll_and_cancellation_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let engine = fixture(
        &Mock::new(3, 0),
        Storage::new(root.path().to_owned()).unwrap(),
    )
    .await;
    let deadline = now_ms() + 30_000;
    *engine.shutdown_at.lock().unwrap() = Some(deadline);
    assert_eq!(engine.snapshot().await["shutdownAt"], deadline);
    *engine.shutdown_at.lock().unwrap() = Some(now_ms() - 1);
    assert!(engine.snapshot().await["shutdownAt"].is_null());
    assert!(engine.shutdown_at.lock().unwrap().is_none());
    engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
}

#[tokio::test]
async fn worker_panic_releases_busy_and_preserves_unconfirmed_claim() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(2, 0);
    mock.panic_on_claim.store(true, Ordering::SeqCst);
    let engine = fixture(&mock, storage.clone()).await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    engine
        .port
        .store(port.local_addr().unwrap().port(), Ordering::SeqCst);
    let payload = json!({"ids":["a"],"autoClickTasks":false});
    engine.dispatch("start", payload.clone()).await.unwrap();
    engine.worker.lock().await.take().unwrap().await.unwrap();
    assert!(!engine.busy.load(Ordering::SeqCst));
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["status"], "error");
    assert!(saved["message"].as_str().unwrap().contains("异常中断"));
    assert_eq!(saved["pending"]["kind"], "claim");
    assert!(engine
        .dispatch("start", payload)
        .await
        .unwrap_err()
        .contains("待核对"));
}

#[tokio::test]
async fn stop_failure_preserves_owned_id_for_restart_and_retry() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(3, 0);
    mock.data.lock().unwrap().stop_failures = 1;
    let engine = fixture(&mock, storage.clone()).await;
    engine.change(|r| r.owned_game_id = Some(42)).await.unwrap();
    assert!(engine.dispatch("stop-owned", json!({})).await.is_err());
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert_eq!(saved["ownedGameId"], 42);
    assert_eq!(saved["cleanupError"], "模拟停止失败");
    let restored = Engine::new(Box::new(MockService(mock.clone())), storage.clone(), 0)
        .await
        .unwrap();
    restored.dispatch("stop-owned", json!({})).await.unwrap();
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert!(saved["ownedGameId"].is_null());
    assert!(saved["cleanupError"].is_null());
    assert!(restored.dispatch("stop-owned", json!({})).await.is_err());
}

#[tokio::test]
async fn shutdown_waits_for_existing_action_and_rejects_new_actions() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 0);
    mock.hold_action.store(true, Ordering::SeqCst);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let action = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.dispatch("connect", json!({})).await })
    };
    tokio::time::timeout(Duration::from_secs(3), mock.action_entered.notified())
        .await
        .unwrap();
    let closing = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.shutdown().await })
    };
    while !engine.closing.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    assert!(!closing.is_finished());
    assert!(engine.dispatch("connect", json!({})).await.is_err());
    mock.action_release.notify_one();
    action.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), closing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(mock.events(), vec!["action-start", "action-end"]);
}
