use super::*;

#[tokio::test]
async fn http_redirect_is_not_followed() {
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = source.local_addr().unwrap();
    let redirect = destination.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = source.accept().await.unwrap();
        read_request_headers(&mut socket).await;
        socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{redirect}/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    });
    let response = http_client(Duration::from_secs(2), false)
        .unwrap()
        .get(format!("http://{address}/"))
        .header(COOKIE, "fixture=private")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert!(timeout(Duration::from_millis(50), destination.accept())
        .await
        .is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn activity_request_sends_session_headers_and_keeps_transport_results_unknown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (path, status, response_body) in [
            (
                "/draw",
                "200 OK",
                br#"{"state":{"code":200},"data":{"ok":true}}"#.to_vec(),
            ),
            (
                "/draw",
                "200 OK",
                r#"{"state":{"code":403,"msg":"拒绝"}}"#.as_bytes().to_vec(),
            ),
            ("/draw", "503 Service Unavailable", Vec::new()),
            ("/draw", "200 OK", b"not-json".to_vec()),
            (
                "/getActiveAwardDetail",
                "200 OK",
                r#"{"state":{"code":200},"data":{"rightsName":"会员1小时","grantStatus":1}}"#
                    .as_bytes()
                    .to_vec(),
            ),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            let mut line = String::new();
            let mut content_length = 0;
            socket.read_line(&mut line).await.unwrap();
            request.push_str(&line);
            loop {
                line.clear();
                socket.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse::<usize>().unwrap();
                    }
                }
                request.push_str(&line);
            }
            let mut request_body = vec![0; content_length];
            socket.read_exact(&mut request_body).await.unwrap();
            let mut socket = socket.into_inner();
            assert!(request.starts_with(&format!("POST /activity/activityTemplate{path} HTTP/1.1")));
            let request = request.to_ascii_lowercase();
            assert!(request.contains("cookie:"));
            assert!(request.contains("session=good"));
            assert!(request.contains("csrftoken=token"));
            assert!(request.contains("x-csrf-token: token"));
            assert!(request.contains("origin: https://www.biubiu001.com"));
            assert!(request.contains("referer: https://www.biubiu001.com/activity/a"));
            assert!(request.contains("content-type: application/json; charset=utf-8"));
            assert!(request.contains("user-agent:"));
            let request_data = serde_json::from_slice::<Value>(&request_body).unwrap();
            assert_eq!(request_data["activityUuid"], "a");
            assert!(request_data["actId"].is_null());
            if path == "/getActiveAwardDetail" {
                assert_eq!(request_data["inventoryDetailId"], "inventory-42");
            }
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&response_body).await.unwrap();
        }
    });
    let root = tempfile::tempdir().unwrap();
    let mut backend = Backend::new(
        Storage::new(root.path().to_owned()).unwrap(),
        address.port(),
        root.path().join("unused.exe"),
    )
    .await
    .unwrap();
    backend.public_http = http_client(HTTP_TIMEOUT, false).unwrap();
    backend.request_base = Some(Url::parse(&format!("http://{address}/")).unwrap());
    backend.session = Some(
        ActivitySession::new(
            "fixture",
            &json!([
                {"name":"session","value":"good","domain":"www.biubiu001.com","path":"/"},
                {"name":"csrfToken","value":"token","domain":"www.biubiu001.com","path":"/"}
            ]),
        )
        .unwrap(),
    );
    assert_eq!(
        backend
            .request("/draw", json!({"activityUuid":"a"}))
            .await
            .unwrap()["ok"],
        true
    );
    let rejected = backend
        .request("/draw", json!({"activityUuid":"a"}))
        .await
        .unwrap_err();
    assert!(rejected.definitive);
    assert!(rejected.message.contains("403"));
    let unavailable = backend
        .request("/draw", json!({"activityUuid":"a"}))
        .await
        .unwrap_err();
    assert!(!unavailable.definitive);
    assert!(unavailable.message.contains("503"));
    let malformed = backend
        .request("/draw", json!({"activityUuid":"a"}))
        .await
        .unwrap_err();
    assert!(!malformed.definitive);
    assert!(malformed.message.contains("不是有效 JSON"));
    backend.entries =
        vec![serde_json::from_value(json!({"activeLink":domain::public_url("a")})).unwrap()];
    assert_eq!(
        backend.prize("a", &json!("inventory-42")).await.unwrap(),
        json!({"rightsName":"会员1小时","grantStatus":1})
    );
    server.await.unwrap();
}

#[tokio::test]
async fn obtain_session_accepts_extra_webview_text_and_close_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let mut http_requests = 0;
        let mut cdp_connections = 0;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut probe = [0_u8; 512];
            let length = loop {
                let length = socket.peek(&mut probe).await.unwrap();
                if length > 0 {
                    break length;
                }
                sleep(Duration::from_millis(1)).await;
            };
            let request = String::from_utf8_lossy(&probe[..length]);
            if request.starts_with("GET /json/list") {
                http_requests += 1;
                let targets = match http_requests {
                    1 => {
                        json!([{"type":"page","url":"http://127.0.0.1/renderer/index.html","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/renderer")}])
                    }
                    2 => {
                        json!([{"type":"page","url":domain::public_url("a"),"webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/activity")}])
                    }
                    3 => {
                        json!([{"type":"page","url":"http://127.0.0.1/renderer/webview.html","webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/webview")}])
                    }
                    _ => json!([]),
                };
                let body = targets.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let mut socket = socket;
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
                continue;
            }
            cdp_connections += 1;
            let connection = cdp_connections;
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(frame) = ws.next().await {
                    let request: Value =
                        serde_json::from_str(&frame.unwrap().into_text().unwrap()).unwrap();
                    let method = request["method"].as_str().unwrap_or("");
                    let expression = request["params"]["expression"].as_str().unwrap_or("");
                    if connection == 3 && expression.contains("window.windowManager.close") {
                        let _ = ws.close(None).await;
                        break;
                    }
                    let value = if method == "Network.getCookies" {
                        json!({"cookies":[
                            {"name":"session","value":"good","domain":"www.biubiu001.com","path":"/"},
                            {"name":"csrfToken","value":"token","domain":"www.biubiu001.com","path":"/"}
                        ]})
                    } else if connection == 1 && expression.contains("get-user-info") {
                        json!({"loggedIn":true,"expiresAt":1794499199000_i64,"memberStatus":1})
                    } else if connection == 3 && expression.contains("includes(") {
                        json!(true)
                    } else if connection == 2 && expression.contains("location.origin") {
                        json!(true)
                    } else if connection == 2 && expression == "navigator.userAgent" {
                        json!("fixture")
                    } else {
                        json!(true)
                    };
                    ws.send(Message::Text(
                        json!({"id":request["id"],"result":
                            if method == "Network.getCookies" {
                                json!({"cookies":value["cookies"].clone()})
                            } else {
                                json!({"result":{"value":value}})
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                }
            });
        }
    });
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mut backend = Backend::new(storage, port, root.path().join("unused.exe"))
        .await
        .unwrap();
    backend.cdp = Some(Arc::new(Mutex::new(
        Cdp::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/renderer"),
            port,
        )
        .await
        .unwrap(),
    )));
    backend.connection = json!({"connected":true,"loggedIn":true});
    backend
        .obtain_session(&domain::public_url("a"))
        .await
        .unwrap();
    assert!(backend.authenticated);
    assert!(backend.session.is_some());
    server.abort();
    let _ = server.await;
}
