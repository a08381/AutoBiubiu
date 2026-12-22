use super::*;

#[tokio::test]
async fn closed_port_reaches_launcher_validation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let root = tempfile::tempdir().unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        port,
        root.path().join("biubiu.exe"),
    )
    .await
    .unwrap();
    let started = Instant::now();
    let error = backend.connect().await.unwrap_err();
    eprintln!("closed-port connect: {:?}: {error}", started.elapsed());
    assert!(
        error.contains("请选择实际存在"),
        "连接流程在启动前被截断：{error}"
    );
}

#[tokio::test]
async fn occupied_port_without_a_client_page_never_launches_an_executable() {
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn({
        let listener = listener.clone();
        async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request_headers(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
                .await
                .unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        port,
        root.path().join("missing.exe"),
    )
    .await
    .unwrap();
    let error = backend.connect().await.unwrap_err();
    assert!(error.contains("已被占用"), "{error}");
    assert_eq!(backend.connection["connected"], false);
    let trace = String::from_utf8(backend.storage.read_events().await.unwrap()).unwrap();
    assert_eq!(trace.matches("wait-port").count(), 1);
    assert_eq!(trace.matches("attach-unavailable").count(), 2);
    assert!(!trace.contains("准备启动客户端"));
    server.await.unwrap();
}

#[tokio::test]
async fn new_loads_cache_without_opening_debug_socket_or_saving_credentials() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    storage.write("activities.json", &json!({"entries":[
            {"activeLink":domain::public_url("a"),"activeName":"旧版导入"},
            {"activeLink":domain::public_url("b"),"startTime":123},
            {"activeLink":domain::public_url("c"),"manual":false}
        ],"activities":[{"id":"a","tasks":[]},{"id":"b","tasks":[]},{"id":"c","tasks":[]}],"updatedAt":123})).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backend = Backend::new(
        storage.clone(),
        listener.local_addr().unwrap().port(),
        root.path().join("missing.exe"),
    )
    .await
    .unwrap();
    assert_eq!(backend.entries[0].manual.value(), Some(&true));
    assert_eq!(backend.entries[1].manual.value(), Some(&false));
    assert_eq!(backend.entries[2].manual.value(), Some(&false));
    backend.add_url(&domain::public_url("b")).await.unwrap();
    let saved = storage.read("activities.json", Value::Null).await.unwrap();
    assert_eq!(saved["entries"][1]["manual"], true);
    assert_eq!(saved["entries"].as_array().unwrap().len(), 3);
    assert!(!backend.authenticated);
    assert_eq!(backend.updated_at, 123);
    assert!(backend.session.is_none());
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn unowned_stop_is_a_noop_without_network() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backend = Backend::new(
        storage.clone(),
        listener.local_addr().unwrap().port(),
        root.path().join("missing.exe"),
    )
    .await
    .unwrap();
    backend.stop_game(42).await.unwrap();
    storage
        .write("run.json", &json!({"ownedGameId":42}))
        .await
        .unwrap();
    backend.stop_game(42).await.unwrap();
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn membership_refresh_requires_an_explicit_connection() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        listener.local_addr().unwrap().port(),
        root.path().join("unused.exe"),
    )
    .await
    .unwrap();
    assert!(backend.refresh_membership().await.is_err());
    assert_eq!(backend.membership, crate::membership::unavailable());
    assert!(timeout(Duration::from_millis(50), listener.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn membership_reads_expiry_and_clears_it_on_logout_or_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for (index, value) in [
            json!({"loggedIn":true,"expiresAt":1794499199000_i64,"memberStatus":1}),
            json!({"loggedIn":false,"expiresAt":1794499199000_i64,"memberStatus":1}),
        ]
        .into_iter()
        .enumerate()
        {
            let request: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            let expression = text(&request["params"]["expression"]);
            assert!(expression.contains(crate::membership::READ_USER_MEMBERSHIP));
            assert_eq!(expression.contains("update-user-info"), index == 0);
            ws.send(Message::Text(
                json!({
                    "id":request["id"], "result":{"result":{"type":"object","value":value}}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        }
        let _ = ws.next().await;
        ws.close(None).await.unwrap();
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
    backend.connection = json!({"connected":true,"loggedIn":true});
    let membership = backend.refresh_membership().await.unwrap();
    assert_eq!(membership["expiresAt"], 1794499199000_i64);
    assert_eq!(membership["kind"], "full");
    assert!(membership["checkedAt"].as_i64().unwrap() > 0);
    backend.authenticated = true;
    assert!(!backend.logged_in().await.unwrap());
    assert_eq!(backend.membership, crate::membership::unavailable());
    assert!(!backend.authenticated);
    backend.membership = membership;
    backend.authenticated = true;
    backend.anniversary = json!({"tasks":[]});
    assert!(backend.logged_in().await.is_err());
    assert_eq!(backend.membership, crate::membership::unavailable());
    assert_eq!(backend.connection["connected"], false);
    assert!(!backend.authenticated);
    assert!(backend.anniversary.is_null());
    server.await.unwrap();
    assert!(!root.path().join("membership.json").exists());
}
