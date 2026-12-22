use super::*;

#[tokio::test]
async fn pending_survives_legacy_cache_loading_and_blocks_resubmission() {
    for kind in ["claim", "claim-reconcile"] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let pending = json!({"kind":kind,"activityId":"a","taskId":"mobile-202","startedAt":123});
        let saved = json!({"status":"running","day":day_key(now_ms()),"pending":pending,
                "ownedGameId":42,"logs":[{"message":"移动奖励结果待核对"}],
                "results":[{"prizeName":"旧 PC 奖品"}]});
        storage.write("run.json", &saved).await.unwrap();
        storage
            .write(
                "activities.json",
                &json!({"entries":[{"activeLink":crate::domain::public_url("a")}],
                "activities":[{"id":"a","tickets":0,"tasks":[
                    {"id":"mobile-202","type":7,"status":2,"finishCount":4,"title":"旧奖励",
                        "supported":true,"seconds":2,"sharedAcceleration":"warframe-pc"}
                ]}]}),
            )
            .await
            .unwrap();
        storage
            .write(
                "mappings.json",
                &json!({"a:mobile-202":{"gameId":42,"manual":true,"seconds":2}}),
            )
            .await
            .unwrap();
        let backend = Backend::new(storage.clone(), 9222, root.path().join("unused.exe"))
            .await
            .unwrap();
        let engine = Engine::new(Box::new(backend), storage.clone(), 0)
            .await
            .unwrap();
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["activities"][0]["tasks"][0]["supported"], true);
        assert_eq!(
            snapshot["activities"][0]["tasks"][0]["sharedAcceleration"],
            "warframe-pc"
        );
        assert_eq!(snapshot["activities"][0]["tasks"][0]["id"], "mobile-202");
        assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 2);
        assert_eq!(snapshot["activities"][0]["tasks"][0]["finishCount"], 4);
        assert_eq!(snapshot["plan"]["groups"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["plan"]["totalSeconds"], 0);
        assert_eq!(snapshot["mappings"]["a:mobile-202"]["gameId"], 42);
        assert_eq!(snapshot["run"]["status"], "interrupted");
        assert_eq!(snapshot["run"]["pending"], pending);
        assert_eq!(snapshot["run"]["ownedGameId"], 42);
        assert_eq!(snapshot["run"]["logs"], saved["logs"]);
        assert_eq!(snapshot["run"]["results"], saved["results"]);
        assert!(engine
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .unwrap_err()
            .contains("待核对"));
        assert_eq!(engine.snapshot().await["run"]["pending"], pending);
        let persisted = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(persisted["status"], "interrupted");
        assert_eq!(persisted["pending"], pending);
        assert_eq!(persisted["rewardHistoryReconciled"], true);
    }
}

#[tokio::test]
async fn repeated_connection_failures_are_visible_and_persisted_with_startup_phases() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let backend = Backend::new(storage.clone(), port, root.path().join("biubiu.exe"))
        .await
        .unwrap();
    let engine = Engine::new(Box::new(backend), storage.clone(), port)
        .await
        .unwrap();
    for _ in 0..2 {
        let error = engine.dispatch("connect", json!({})).await.unwrap_err();
        assert!(error.contains("请选择实际存在"), "{error}");
    }
    let snapshot = engine.snapshot().await;
    let logs = snapshot["run"]["logs"].as_array().unwrap();
    assert_eq!(
        logs.iter()
            .filter(|log| log["message"] == "开始连接 biubiu 客户端")
            .count(),
        2
    );
    assert_eq!(logs.iter().filter(|log| log["level"] == "error").count(), 2);
    assert_eq!(
        storage.read("run.json", Value::Null).await.unwrap()["logs"],
        snapshot["run"]["logs"]
    );
    let events = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
    let events: Vec<Value> = events
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["phase"] == "launch")
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["level"] == "error")
            .count(),
        2
    );
    assert!(!engine.has_operation());
}

#[tokio::test]
async fn app_settings_save_while_running_without_changing_client_state_and_reload() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(2, 0);
    let engine = fixture(&mock, storage.clone()).await;
    assert_eq!(engine.close_behavior(), CloseBehavior::Background);
    assert_eq!(
        engine.snapshot().await["appSettings"]["shutdownAfterCompletion"],
        false
    );
    let client_settings = json!({"executablePath":"biubiu.exe","debugPort":9333});
    storage
        .write("settings.json", &client_settings)
        .await
        .unwrap();
    engine.busy.store(true, Ordering::SeqCst);
    let settings = json!({"shutdownAfterCompletion":true,"closeBehavior":"exit"});
    engine
        .dispatch("app-settings", settings.clone())
        .await
        .unwrap();
    assert_eq!(engine.snapshot().await["appSettings"], settings);
    assert_eq!(engine.close_behavior(), CloseBehavior::Exit);
    assert!(mock.events().is_empty());
    assert_eq!(
        storage.read("settings.json", Value::Null).await.unwrap(),
        client_settings
    );
    assert_eq!(
        storage
            .read("app-settings.json", Value::Null)
            .await
            .unwrap(),
        settings
    );
    for invalid in [
        json!({"shutdownAfterCompletion":"true","closeBehavior":"exit"}),
        json!({"shutdownAfterCompletion":true,"closeBehavior":"unknown"}),
    ] {
        assert!(engine.dispatch("app-settings", invalid).await.is_err());
        assert_eq!(engine.snapshot().await["appSettings"], settings);
    }
    let restored = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
        .await
        .unwrap();
    assert_eq!(restored.snapshot().await["appSettings"], settings);
    assert_eq!(restored.close_behavior(), CloseBehavior::Exit);
}

#[tokio::test]
async fn cleanup_failure_does_not_report_successful_completion() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(2, 0);
    mock.data.lock().unwrap().stop_failures = 1;
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    engine.change(|r| r.owned_game_id = Some(42)).await.unwrap();
    assert!(!execute(&engine).await);
    assert_eq!(engine.snapshot().await["run"]["status"], "error");
    assert_eq!(engine.snapshot().await["run"]["ownedGameId"], 42);
}

#[tokio::test]
async fn settings_save_updates_snapshot_storage_and_the_task_lease_port() {
    let root = tempfile::tempdir().unwrap();
    let exe = root.path().join("biubiu.exe");
    std::fs::write(&exe, b"fixture").unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    storage
        .write(
            "activities.json",
            &json!({"entries":[],"activities":[{"id":"a","tasks":[]}]}),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let old_port = if port == 9222 { 9223 } else { 9222 };
    storage
        .write(
            "run.json",
            &json!({"ownedGameId":42.0,"cleanupError":"旧端口失效","pending":{"kind":"claim"}}),
        )
        .await
        .unwrap();
    let backend = Backend::new(storage.clone(), old_port, exe.clone())
        .await
        .unwrap();
    let engine = Engine::new(Box::new(backend), storage.clone(), old_port)
        .await
        .unwrap();
    let payload = json!({"executablePath":exe,"debugPort":port});
    for input in [json!({"gameId":42}), json!({"gameId":43,"confirmed":true})] {
        assert!(engine.dispatch("release-owned", input).await.is_err());
    }
    engine
        .dispatch("release-owned", json!({"gameId":42,"confirmed":true}))
        .await
        .unwrap();
    let saved = storage.read("run.json", Value::Null).await.unwrap();
    assert!(saved["ownedGameId"].is_null() && saved["cleanupError"].is_null());
    assert_eq!(saved["pending"]["kind"], "claim");
    assert!(engine
        .dispatch("client-settings", payload.clone())
        .await
        .is_err());
    engine
        .dispatch("reconcile", json!({"confirmed":true}))
        .await
        .unwrap();
    engine
        .dispatch("client-settings", payload.clone())
        .await
        .unwrap();
    assert_eq!(engine.port.load(Ordering::SeqCst), port);
    assert_eq!(engine.snapshot().await["clientSettings"], payload);
    assert_eq!(
        storage.read("settings.json", Value::Null).await.unwrap(),
        payload
    );
    let _lease = Lease::acquire(port).unwrap();
    let error = engine
        .dispatch(
            crate::ipc::START,
            json!({"ids":["a"],"autoClickTasks":false}),
        )
        .await
        .unwrap_err();
    assert!(error.contains("另一份 AutoBiubiu"), "{error}");
    assert!(!engine.busy.load(Ordering::SeqCst));
    // 被租约拦截，未运行队列、连接端口或启动模拟可执行文件。
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn settings_cannot_change_during_running_pending_owned_or_another_operation() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(2, 0);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let payload = json!({"executablePath":"missing.exe","debugPort":9333});
    engine.busy.store(true, Ordering::SeqCst);
    assert!(engine
        .dispatch("client-settings", payload.clone())
        .await
        .unwrap_err()
        .contains("请先停止任务"));
    engine.busy.store(false, Ordering::SeqCst);
    engine
        .change(|r| r.pending = Some(json!({"kind":"claim"})))
        .await
        .unwrap();
    assert!(engine
        .dispatch("client-settings", payload.clone())
        .await
        .unwrap_err()
        .contains("请先核对"));
    engine
        .change(|r| {
            r.pending = None;
            r.owned_game_id = Some(42);
        })
        .await
        .unwrap();
    assert!(engine
        .dispatch("client-settings", payload.clone())
        .await
        .unwrap_err()
        .contains("请先核对"));
    engine.change(|r| r.owned_game_id = None).await.unwrap();
    let _gate = engine.gate.lock().await;
    assert!(engine
        .dispatch("client-settings", payload)
        .await
        .unwrap_err()
        .contains("正在处理请求"));
    assert!(!root.path().join("settings.json").exists());
    assert_eq!(engine.port.load(Ordering::SeqCst), 0);
}
