use super::*;

#[tokio::test]
async fn cached_tasks_use_generic_rules_without_changing_ids_counts_or_pending() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let pc = json!({"id":101,"type":7,"status":2,"finishCount":1,
            "title":"加速《星际战甲》PC端5分钟","supported":true,"gameName":"星际战甲",
            "seconds":300,"platformId":6});
    let activities = json!([{"id":"a","tasks":[pc,
        {"id":"mobile-202","type":7,"status":2,"finishCount":3,"supported":true,
            "title":"加速《Warframe》移动端10分钟","seconds":600,"gameName":"Warframe",
            "platformId":6,"sharedAcceleration":"warframe-pc"},
        {"id":"00202","type":7,"status":1,"finishCount":"4","title":"每日奖励",
            "supported":true,"seconds":600,"sharedAcceleration":"warframe-pc"}
    ]}]);
    let mappings = json!({
        "a:101":{"gameId":42,"platformId":6,"manual":true,"seconds":300},
        "a:mobile-202":{"gameId":42,"platformId":6,"manual":true,"seconds":600},
        "a:00202":{"gameId":42,"platformId":6,"manual":false},
        "ps:1":{"gameId":8,"platformId":8,"manual":true},
        "xbox:1":{"gameId":9,"platformId":9},
        "switch:1":{"gameId":7,"platformId":7},
        "deck:1":{"gameId":10,"platformId":10}
    });
    let run = json!({"status":"interrupted","ownedGameId":42,
            "pending":{"kind":"claim-reconcile","activityId":"a","taskId":"mobile-202","startedAt":123},
            "logs":[{"message":"旧领取待核对"}],"results":[{"prizeName":"旧奖品"}]});
    storage
        .write(
            "activities.json",
            &json!({"entries":[{"activeLink":domain::public_url("a")}],
            "activities":activities,"updatedAt":123,"legacyMetadata":"keep"}),
        )
        .await
        .unwrap();
    storage.write("mappings.json", &mappings).await.unwrap();
    storage.write("run.json", &run).await.unwrap();
    let run_bytes = std::fs::read(root.path().join("run.json")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = Backend::new(
        storage.clone(),
        listener.local_addr().unwrap().port(),
        root.path().join("unused.exe"),
    )
    .await
    .unwrap();
    let mut normalized_pc = pc;
    normalized_pc["canConfigure"] = json!(true);
    assert_eq!(backend.activities[0]["tasks"][0], normalized_pc);
    for index in [1, 2] {
        let task = &backend.activities[0]["tasks"][index];
        let previous = &activities[0]["tasks"][index];
        for field in ["id", "status", "finishCount"] {
            assert_eq!(task[field], previous[field]);
        }
        assert_eq!(task["sharedAcceleration"], "warframe-pc");
    }
    let mobile = &backend.activities[0]["tasks"][1];
    assert_eq!(mobile["canConfigure"], false);
    assert_eq!(mobile["supported"], false);
    assert_eq!(mobile["reason"], "这是手机端加速任务，PC 客户端不计入");
    let generic = &backend.activities[0]["tasks"][2];
    assert_eq!(generic["canConfigure"], true);
    assert_eq!(generic["supported"], true);
    assert!(generic.get("reason").is_none());
    assert_eq!(generic["platformId"], 6);
    assert!(backend.mappings.get("a:mobile-202").is_none());
    for key in ["a:101", "a:00202", "ps:1", "xbox:1", "switch:1", "deck:1"] {
        assert_eq!(mapping_value(&backend.mappings, key), mappings[key]);
    }
    let saved = storage.read("activities.json", Value::Null).await.unwrap();
    assert_eq!(saved["activities"], json!(backend.activities));
    assert_eq!(saved["legacyMetadata"], "keep");
    assert_eq!(saved["updatedAt"], 123);
    assert_eq!(
        storage.read("mappings.json", Value::Null).await.unwrap(),
        mappings_value(&backend.mappings)
    );
    assert_eq!(
        std::fs::read(root.path().join("run.json")).unwrap(),
        run_bytes
    );
    assert_eq!(backend.owned_game_id, None);
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn mobile_mapping_and_claim_are_rejected_before_any_client_request() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backend = Backend::new(
        storage.clone(),
        listener.local_addr().unwrap().port(),
        root.path().join("unused.exe"),
    )
    .await
    .unwrap();
    backend.entries =
        vec![serde_json::from_value(json!({"activeLink":domain::public_url("a")})).unwrap()];
    for name in ["Warframe", "其他游戏"] {
        let task = json!({"id":"mobile-202","type":7,"status":2,"finishCount":4,"supported":true,
                "title":format!("加速《{name}》手机端10分钟"),
                "seconds":600,"platformId":6});
        backend.activities = vec![json!({"id":"a","tasks":[task]})];
        let before = backend.activities.clone();
        let error = backend
            .set_mapping(&json!({"key":"a:mobile-202","gameId":42,
                "seconds":600,"platformId":6,"manual":true}))
            .await
            .unwrap_err();
        assert_eq!(error, "这是手机端加速任务，PC 客户端不计入");
        assert_eq!(backend.activities, before);
        assert_eq!(mappings_value(&backend.mappings), json!({}));
        let error = backend.claim("a", &json!("mobile-202")).await.unwrap_err();
        assert!(error.definitive);
        assert_eq!(error.message, "这是手机端加速任务，PC 客户端不计入");
    }
    assert!(!root.path().join("mappings.json").exists());
    assert!(!root.path().join("activities.json").exists());
    assert!(!root.path().join("run.json").exists());
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn catalog_refresh_cleans_mobile_mappings_but_preserves_generic_legacy_tasks() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mut backend = Backend::new(storage.clone(), 9222, root.path().join("unused.exe"))
        .await
        .unwrap();
    backend.activities = vec![json!({"id":"a","tasks":[
        {"id":"old-mobile","type":7,"title":"旧奖励","sharedAcceleration":"warframe-pc"},
        {"id":"new-mobile","type":7,"title":"加速《Warframe》PC端10分钟"}
    ]})];
    backend.mappings = serde_json::from_value(json!({
        "a:old-mobile":{"gameId":42,"platformId":6,"manual":true},
        "a:new-mobile":{"gameId":42,"platformId":6,"manual":true},
        "a:101":{"gameId":42,"platformId":6,"manual":true},
        "a:ps":{"gameId":8,"platformId":8,"manual":true},
        "a:xbox":{"gameId":9,"platformId":9},
        "a:switch":{"gameId":7,"platformId":7},
        "a:deck":{"gameId":10,"platformId":10}
    }))
    .unwrap();
    storage
        .write("mappings.json", &mappings_value(&backend.mappings))
        .await
        .unwrap();
    let run = json!({"pending":{"kind":"claim","activityId":"a","taskId":"old-mobile"}});
    storage.write("run.json", &run).await.unwrap();
    let refreshed = domain::simplify_activity(
        &json!({"activeLink":domain::public_url("a")}),
        &json!({"tasks":[
            {"taskId":"new-mobile","type":7,"status":2,"finishCount":5,
                "title":"加速《Warframe》手游10分钟"},
            {"taskId":101,"type":7,"status":1,"title":"加速《Warframe》PC端10分钟"}
        ]}),
        &json!({}),
    )
    .unwrap();
    backend
        .save_catalog(&[], std::slice::from_ref(&refreshed), &json!(456))
        .await
        .unwrap();
    assert!(backend.mappings.get("a:new-mobile").is_none());
    for key in [
        "a:old-mobile",
        "a:101",
        "a:ps",
        "a:xbox",
        "a:switch",
        "a:deck",
    ] {
        assert!(backend.mappings.get(key).is_some());
    }
    assert_eq!(
        storage.read("mappings.json", Value::Null).await.unwrap(),
        mappings_value(&backend.mappings)
    );
    let saved = storage.read("activities.json", Value::Null).await.unwrap();
    assert_eq!(saved["activities"], json!([refreshed]));
    assert_eq!(saved["activities"][0]["tasks"][0]["status"], 2);
    assert_eq!(saved["activities"][0]["tasks"][0]["finishCount"], 5);
    assert_eq!(saved["activities"][0]["tasks"][0]["supported"], false);
    assert_eq!(storage.read("run.json", Value::Null).await.unwrap(), run);
}

#[tokio::test]
async fn resolution_removes_mobile_mappings_without_searching() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backend = Backend::new(
        storage.clone(),
        listener.local_addr().unwrap().port(),
        root.path().join("unused.exe"),
    )
    .await
    .unwrap();
    backend.activities = vec![json!({"id":"a","tasks":[
        {"id":"mobile-202","type":7,"status":2,"title":"加速《Warframe》安卓端10分钟",
            "supported":true,"gameName":"Warframe","seconds":600,"sharedAcceleration":"warframe-pc"},
        {"id":101,"type":7,"status":1,"title":"加速《Warframe》PC端10分钟",
            "supported":true,"gameName":"Warframe","seconds":600,"platformId":6}
    ]})];
    backend.mappings = serde_json::from_value(json!({
        "a:mobile-202":{"gameId":42,"manual":true},
        "a:101":{"gameId":42,"manual":true,"platformId":6}
    }))
    .unwrap();
    backend.resolve_games().await.unwrap();
    assert!(backend.mappings.get("a:mobile-202").is_none());
    assert_eq!(mapping_value(&backend.mappings, "a:101")["gameId"], 42);
    assert_eq!(
        storage.read("mappings.json", Value::Null).await.unwrap(),
        mappings_value(&backend.mappings)
    );
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn settings_are_saved_before_connection_and_membership_are_cleared() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let exe = root.path().join("biubiu.exe");
    std::fs::write(&exe, b"fixture").unwrap();
    let mut backend = Backend::new(storage.clone(), 9222, exe.clone())
        .await
        .unwrap();
    backend.connection = json!({"connected":true,"loggedIn":true});
    backend.authenticated = true;
    backend.membership = json!({"expiresAt":1794499199000_i64});
    let old = backend.client_settings.clone();
    assert!(backend
        .save_client_settings(&json!({"executablePath":exe,"debugPort":0}))
        .await
        .is_err());
    assert_eq!(backend.client_settings, old);
    assert_eq!(backend.connection["connected"], true);
    std::fs::write(root.path().join("settings.json"), b"broken json").unwrap();
    let payload = json!({"executablePath":exe,"debugPort":9333});
    assert!(backend.save_client_settings(&payload).await.is_err());
    assert_eq!(backend.client_settings, old);
    assert!(backend.authenticated);
    // 只修复临时夹具，验证正常落盘后才切换内存设置。
    std::fs::write(
        root.path().join("settings.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    backend.save_client_settings(&payload).await.unwrap();
    assert_eq!(backend.client_settings.debug_port, 9333);
    assert_eq!(backend.connection["connected"], false);
    assert!(!backend.authenticated);
    assert_eq!(backend.membership, crate::membership::unavailable());
    assert_eq!(
        crate::client_settings::ClientSettings::load(&storage, 9222, false)
            .await
            .unwrap(),
        backend.client_settings
    );
}
