use super::*;

#[tokio::test]
async fn winter_game_searches_next_page_and_stops_on_repeated_results() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let now = domain::now_ms();
        let free = json!({"gameInfo":{"gameId":42,"platformId":6,"gameName":"限免游戏",
                "limitFreeInfo":{"startTime":now - 1000,"endTime":now + 60_000}},
                "areaList":[{}],"speedupModelList":[{}]});
        let mut unavailable = free.clone();
        unavailable["gameInfo"]["gameId"] = json!(10);
        unavailable["gameInfo"]["limitFreeInfo"]["endTime"] = json!(now + 12_000);
        for (page, game) in [
            (1, &unavailable),
            (2, &free),
            (1, &unavailable),
            (2, &unavailable),
        ] {
            let request: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            let expression = text(&request["params"]["expression"]);
            assert!(expression.contains("get-game-set-by-ids"));
            assert!(expression.contains(&format!(r#""page":{page}"#)));
            ws.send(Message::Text(
                json!({"id":request["id"],
                    "result":{"result":{"value":{"list":[game]}}}})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        port,
        root.path().join("unused.exe"),
    )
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
    let tasks: Vec<AnniversaryTask> = serde_json::from_value(json!([{
        "taskCode":"winterFreeGame","name":"加速任一冬促限免游戏满 10 秒","contributionDays":1,
        "status":"TODO","targetUrl":"biubiu:command://jump_game_set?gameSetId=12"
    }]))
    .unwrap();
    assert_eq!(
        backend.winter_game(&tasks).await.unwrap().unwrap().game_id,
        42
    );
    assert!(backend.winter_game(&tasks).await.unwrap().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn status_reads_idle_starting_success_failure_and_reset_through_cdp() {
    let snapshots = [
        json!({"bytes":0,"msg":""}),
        json!({"bytes":0,"msg":"","checkSpeedUpInfo":{"canSpeedup":true}}),
        json!({"bytes":1024,"code":0,"msg":"","gameId":42,"area":{"areaId":7}}),
        json!({"bytes":0,"code":200115,"msg":"节点暂时不可用"}),
        json!({"bytes":0,"msg":""}),
    ];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for raw in snapshots {
            let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "Runtime.evaluate");
            assert!(text(&request["params"]["expression"]).contains("get-accelerate-data"));
            ws.send(Message::Text(
                json!({
                    "id":request["id"],
                    "result":{"result":{"type":"object","value":raw}}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        port,
        root.path().join("unused.exe"),
    )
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

    let monitor: Arc<dyn AccelerationMonitor> = backend.cdp.as_ref().unwrap().clone();
    for (active, code, game_id) in [
        (false, Value::Null, Value::Null),
        (false, Value::Null, Value::Null),
        (true, json!(0), json!(42)),
        (false, json!(200115), Value::Null),
        (false, Value::Null, Value::Null),
    ] {
        let status = monitor.read().await.unwrap();
        assert_eq!(status["active"], active);
        assert_eq!(status["code"], code);
        assert_eq!(status["gameId"], game_id);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn cdp_matches_ids_ignores_events_and_preserves_json_values() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        ws.send(Message::Text(
            json!({"method":"Runtime.consoleAPICalled","params":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"ok":true,"id":"001"}}}}).to_string().into())).await.unwrap();
    });
    let mut cdp = Cdp::connect(&format!("ws://127.0.0.1:{port}/devtools/page/test"), port)
        .await
        .unwrap();
    assert_eq!(
        cdp.evaluate("fixture()").await.unwrap(),
        json!({"ok":true,"id":"001"})
    );
    server.await.unwrap();
}
