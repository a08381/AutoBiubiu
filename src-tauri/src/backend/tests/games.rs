use super::*;

#[test]
fn game_payload_preserves_pc_protocol_and_explicit_area() {
    let game = json!({"gameInfo":{"gameId":1,"platformId":6,"aliasName":"Game","gameName":"English"},
            "areaList":[{"areaId":10,"name":"一区"},{"areaId":20,"name":"二区"}],"speedupModelList":[{"speedupModelId":3},{"speedupModelId":4}]});
    let payload = start_payload(&game, &json!({"area":"20","accMode":4}), None).unwrap();
    assert_eq!(payload["gameAreaDto"]["area"]["areaId"], 20);
    assert_eq!(payload["gameAreaDto"]["accMode"]["speedupModelId"], 4);
    assert_eq!(payload["gameAreaDto"]["accPod"]["id"], "auto");
    assert_eq!(payload["useGiftVip"], false);
    assert!(start_payload(&game, &json!({}), Some(99)).is_err());
    assert_eq!(ui_game(&game)["english"], "English");
}

#[test]
fn console_payloads_preserve_platform_and_catalog_acceleration_mode() {
    for platform in [7, 8, 9, 10] {
        let game = json!({"gameInfo":{"gameId":42,"platformId":platform,"aliasName":"主机游戏"},
                "areaList":[{"areaId":1251,"name":"全球服"}],"speedupModelList":[{"speedupModelId":4}]});
        validate_game_platform(&game, platform).unwrap();
        assert!(validate_game_platform(&game, 6).is_err());
        let payload = start_payload(&game, &json!({"accMode":3}), None).unwrap();
        assert_eq!(payload["gameData"]["gameInfo"]["platformId"], platform);
        assert_eq!(payload["gameAreaDto"]["accMode"]["speedupModelId"], 4);
        assert_eq!(ui_game(&game)["platformId"], platform);
        assert_eq!(
            normalize_status(&json!({"code":0,"gameId":42,"gameData":game})).unwrap()["platformId"],
            platform
        );
    }
}

#[test]
fn stale_console_mappings_are_removed_without_discarding_pc_or_valid_manual_choices() {
    let mut mappings: MappingCache = serde_json::from_value(json!({
        "legacy":{"gameId":11001121,"manual":true},
        "wrong":{"gameId":11001121,"platformId":6},
        "valid":{"gameId":42,"platformId":8,"manual":true},
        "pc":{"gameId":1,"manual":true}
    }))
    .unwrap();
    for key in ["legacy", "wrong", "valid"] {
        discard_mismatched_mapping(&mut mappings, key, 8);
    }
    discard_mismatched_mapping(&mut mappings, "pc", 6);
    assert!(mappings.get("legacy").is_none());
    assert!(mappings.get("wrong").is_none());
    assert_eq!(mapping_value(&mappings, "valid")["gameId"], 42);
    assert_eq!(mapping_value(&mappings, "pc")["gameId"], 1);
    assert!(validate_manual_task(
        &json!({"id":1,"type":7,"title":"加速《GTA6》PS端10min"}),
        600.0
    )
    .is_ok());
    assert!(validate_manual_task(
        &json!({"id":2,"type":7,"title":"加速《GTA6》Xbox端10min"}),
        600.0
    )
    .is_ok());
}

#[tokio::test]
async fn console_start_verifies_platform_and_stop_respects_a_game_switch() {
    for platform in [8, 9] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let game = json!({"gameInfo":{"gameId":42,"platformId":platform,"aliasName":"GTA6"},
                    "areaList":[{"areaId":7,"name":"全球服"}],"speedupModelList":[{"speedupModelId":4}]});
            let commands = [
                "get-accelerate-data",
                "get-games-by-ids",
                "get-local-game-config",
                "get-accelerate-data",
                "start-accelerate",
                "get-accelerate-data",
            ];
            for (step, command) in commands.iter().enumerate() {
                let request: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let expression = text(&request["params"]["expression"]);
                let call: Value = serde_json::from_str(
                    expression
                        .strip_prefix("window.ipc.send(")
                        .unwrap()
                        .strip_suffix(')')
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(call["command"], *command);
                let value = match step {
                    1 => json!([game]),
                    2 => json!({"area":7,"accMode":3}),
                    4 => {
                        assert_eq!(call["data"]["gameData"]["gameInfo"]["platformId"], platform);
                        assert_eq!(call["data"]["gameAreaDto"]["area"]["areaId"], 7);
                        assert_eq!(call["data"]["gameAreaDto"]["accMode"]["speedupModelId"], 4);
                        json!(true)
                    }
                    5 => json!({"code":0,"gameId":42,"gameData":game,"area":{"areaId":7}}),
                    _ => json!({"bytes":0,"msg":""}),
                };
                ws.send(Message::Text(
                    json!({"id":request["id"],"result":{"result":{"type":"object","value":value}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
            let switched = platform == 9;
            let replies = if switched {
                vec![json!({"code":0,"gameId":99})]
            } else {
                vec![
                    json!({"code":0,"gameId":42}),
                    json!(true),
                    json!({"bytes":0,"msg":""}),
                ]
            };
            for (index, value) in replies.into_iter().enumerate() {
                let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let request: Value = serde_json::from_str(&message).unwrap();
                let expression = text(&request["params"]["expression"]);
                if index == 1 {
                    assert!(expression.contains("s.gameId===42"));
                    assert!(expression.contains("stop-accelerate"));
                } else {
                    assert_eq!(expression, STATUS_QUERY);
                }
                let result = json!({"id":request["id"],"result":{"result":{"value":value}}});
                ws.send(Message::Text(result.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mut backend = Backend::new(storage, port, root.path().join("unused.exe"))
            .await
            .unwrap();
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));
        let (status, _) = backend.start_game(42, Some(7), platform).await.unwrap();
        assert!(domain::acceleration_matches(&status, 42, platform, Some(7)));
        assert_eq!(backend.owned_game_id, Some(42));
        backend.stop_game(42).await.unwrap();
        assert!(backend.owned_game_id.is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn console_resolution_searches_each_platform_and_replaces_legacy_pc_ids() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for platform in [8, 9] {
            let request: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            let expression = text(&request["params"]["expression"]);
            let call: Value = serde_json::from_str(
                expression
                    .strip_prefix("window.ipc.send(")
                    .unwrap()
                    .strip_suffix(')')
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(call["command"], "search-game-list-combine");
            assert_eq!(call["data"]["searchPlatformIds"], json!([platform]));
            let games = [6, 8, 9].map(
                |id| json!({"gameInfo":{"gameId":id * 100,"platformId":id,"aliasName":"GTA6"}}),
            );
            ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"success":true,"list":games}}}}).to_string().into())).await.unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    storage.write("activities.json", &json!({"entries":[],"activities":[{"id":"gta","tasks":[
            {"id":1,"type":7,"supported":true,"status":1,"seconds":600,"gameName":"GTA6","title":"加速《GTA6》PS端10min"},
            {"id":2,"type":7,"supported":true,"status":1,"seconds":600,"gameName":"GTA6","title":"加速《GTA6》Xbox端10min"}
        ]}]})).await.unwrap();
    storage
        .write(
            "mappings.json",
            &json!({"gta:1":{"gameId":11001121,"manual":true},"gta:2":{"gameId":11001121}}),
        )
        .await
        .unwrap();
    let mut backend = Backend::new(storage.clone(), port, root.path().join("unused.exe"))
        .await
        .unwrap();
    assert_eq!(backend.activities[0]["tasks"][0]["platformId"], 8);
    backend.cdp = Some(Arc::new(Mutex::new(
        Cdp::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
            port,
        )
        .await
        .unwrap(),
    )));
    backend.resolve_games().await.unwrap();
    assert_eq!(mapping_value(&backend.mappings, "gta:1")["gameId"], 800);
    assert_eq!(mapping_value(&backend.mappings, "gta:1")["platformId"], 8);
    assert_eq!(mapping_value(&backend.mappings, "gta:2")["gameId"], 900);
    assert_eq!(mapping_value(&backend.mappings, "gta:2")["platformId"], 9);
    assert_eq!(
        storage.read("mappings.json", Value::Null).await.unwrap(),
        mappings_value(&backend.mappings)
    );
    let plan = domain::build_plan_from_cache(
        &backend.activities,
        &backend.mappings,
        None,
        domain::now_ms(),
    );
    assert_eq!(plan.groups.len(), 2);
    assert_eq!(plan.total_seconds.as_i64(), Some(1200));
    server.await.unwrap();
}

#[tokio::test]
async fn resolution_expands_server_labeled_queries_and_rejects_conflicting_editions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let international = json!({"gameInfo":{"gameId":100,"platformId":6,
                "aliasName":"示例游戏国际服","gameName":"Example Game",
                "aliasSearchName":"示例游戏"}});
        let generic = json!({"gameInfo":{"gameId":200,"platformId":6,
                "aliasName":"示例游戏：新篇","gameName":"Example Game",
                "aliasSearchName":"示例游戏"}});
        let conflicting = json!({"gameInfo":{"gameId":300,"platformId":8,
                "aliasName":"不存在的游戏国际服","gameName":"Example Game",
                "aliasSearchName":"不存在的游戏"}});
        for (expected_keyword, games) in [
            ("示例游戏国服", vec![international.clone()]),
            ("示例游戏", vec![international, generic]),
            ("不存在的游戏国服", vec![conflicting.clone()]),
            ("不存在的游戏", vec![conflicting]),
        ] {
            let request: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            let expression = text(&request["params"]["expression"]);
            let call: Value = serde_json::from_str(
                expression
                    .strip_prefix("window.ipc.send(")
                    .unwrap()
                    .strip_suffix(')')
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(call["command"], "search-game-list-combine");
            assert_eq!(call["data"]["keyword"], expected_keyword);
            assert_eq!(call["data"]["searchPlatformIds"], json!([6]));
            ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"success":true,"list":games}}}}).to_string().into())).await.unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    storage
            .write(
                "activities.json",
                &json!({"entries":[],"activities":[{"id":"example","tasks":[
                    {"id":1,"type":7,"supported":true,"status":1,"seconds":600,
                     "gameName":"示例游戏国服","platformId":6,"title":"加速《示例游戏国服》10min"},
                    {"id":2,"type":7,"supported":true,"status":1,"seconds":600,
                     "gameName":"不存在的游戏国服","platformId":6,"title":"加速《不存在的游戏国服》10min"}
                ]}]}),
            )
            .await
            .unwrap();
    storage.write("mappings.json", &json!({})).await.unwrap();
    let mut backend = Backend::new(storage.clone(), port, root.path().join("unused.exe"))
        .await
        .unwrap();
    backend.cdp = Some(Arc::new(Mutex::new(
        Cdp::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
            port,
        )
        .await
        .unwrap(),
    )));
    backend.resolve_games().await.unwrap();
    assert_eq!(mapping_value(&backend.mappings, "example:1")["gameId"], 200);
    assert_eq!(
        mapping_value(&backend.mappings, "example:1")["platformId"],
        6
    );
    assert!(mapping_value(&backend.mappings, "example:2").is_null());
    let events = String::from_utf8(storage.read_events().await.unwrap()).unwrap();
    let diagnostic = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| {
            text(&event["message"]).contains("游戏自动匹配未命中：activityId=example taskId=2")
        })
        .unwrap();
    assert!(text(&diagnostic["message"]).contains("keyword=\"不存在的游戏国服\""));
    let filtered_response = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| text(&event["message"]).contains("游戏搜索原始响应全部被过滤"))
        .unwrap();
    assert!(text(&filtered_response["message"]).contains("\"gameId\":300"));
    assert!(text(&filtered_response["message"]).contains("\"platformId\":8"));
    server.await.unwrap();
}

#[test]
fn manual_mapping_uses_domain_mobile_exclusion() {
    assert!(validate_manual_task(&json!({"id":1,"type":7,"title":"自定任务"}), 60.0).is_ok());
    for field in ["title", "description", "subTitle"] {
        for hint in ["手机端", "移动端", "安卓", "iOS", "手游"] {
            let mut task = json!({"id":1,"type":7,"status":2,"supported":true});
            task[field] = json!(format!("加速《Warframe》{hint}10分钟"));
            assert_eq!(
                validate_manual_task(&task, 60.0).unwrap_err(),
                "这是手机端加速任务，PC 客户端不计入"
            );
        }
    }
    assert!(validate_manual_task(
        &json!({"id":1,"type":7,"status":2,"supported":true,"sharedAcceleration":"warframe-pc"}),
        60.0,
    )
    .is_ok());
    for hint in ["PC端", "PS端", "Xbox端", "Switch端", "Steam Deck端"] {
        assert!(validate_manual_task(
            &json!({"id":1,"type":7,"title":format!("加速《Warframe》{hint}10分钟")}),
            600.0,
        )
        .is_ok());
    }
}
