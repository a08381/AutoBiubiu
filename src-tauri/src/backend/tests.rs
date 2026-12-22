use super::*;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::COOKIE;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::protocol::Message;

fn mapping_value(mappings: &MappingCache, key: &str) -> Value {
    mappings
        .get(key)
        .map(serde_json::to_value)
        .transpose()
        .unwrap()
        .unwrap_or(Value::Null)
}

fn mappings_value(mappings: &MappingCache) -> Value {
    serde_json::to_value(mappings).unwrap()
}

#[test]
fn mapping_cache_preserves_missing_null_extensions_and_invalid_records() {
    let original = json!({
        "missing": {"gameId": 42, "manual": true},
        "nullArea": {"gameId": 43, "areaId": null, "newField": {"keep": true}},
        "invalid": {"gameId": "not-a-number"},
        "nullRecord": null
    });
    let mappings: MappingCache = serde_json::from_value(original.clone()).unwrap();
    assert_eq!(mappings_value(&mappings), original);
    assert!(matches!(mappings["missing"], MappingRecord::Typed(_)));
    assert!(matches!(mappings["invalid"], MappingRecord::Raw(_)));
    assert!(matches!(
        mappings["nullRecord"],
        MappingRecord::Raw(Value::Null)
    ));
}

#[test]
fn anniversary_summary_keeps_only_display_fields_and_typed_task_ids() {
    let raw = json!({
        "tasks":[{"taskCode":"winterFreeGame","name":"加速","contributionDays":1,
            "status":"TODO","targetUrl":"biubiu:command://jump_game_set?gameSetId=12"}],
        "rounds":[],"shareCount":1,"pendingCount":0,"poolValue":2,"broadcasts":[{}],
        "championGames":[{"gameId":42,"gameName":"游戏","extra":true}],
        "winter":{"lotteryTicket":0,"startTime":1,"endTime":2,"status":1,"wish":{},
            "tasks":[
                {"taskId":7,"type":14,"status":1,"title":"加速","subTitle":""},
                {"taskId":"007","type":9,"status":2,"title":"浏览","subTitle":""},
                {"type":8,"status":1,"title":"邀请","subTitle":""}
            ]}
    });
    let progress: AnniversaryProgress = serde_json::from_value(raw).unwrap();
    let summary = json!(progress);
    assert_eq!(summary["tasks"][0]["taskCode"], "winterFreeGame");
    assert!(summary["tasks"][0].get("targetUrl").is_none());
    assert!(summary.get("broadcasts").is_none());
    assert!(summary["winter"].get("wish").is_none());
    assert_eq!(
        summary["championGames"][0],
        json!({"gameId":42,"gameName":"游戏"})
    );
    let tasks = &summary["winter"]["tasks"];
    assert_eq!(tasks[0]["taskId"], 7);
    assert_eq!(tasks[1]["taskId"], "007");
    assert!(tasks[2].get("taskId").is_none());
    assert!(serde_json::from_value::<WinterTaskId>(json!("")).is_err());
}

#[test]
fn anniversary_rejects_failed_responses_even_with_data() {
    let mut response = json!({"code":200,"state":{"code":2_000_000},"data":{"tasks":[]}});
    assert_eq!(anniversary_data(&response).unwrap(), &response["data"]);
    response["data"]["success"] = json!(false);
    assert!(anniversary_data(&response).is_err());
    response["data"]["success"] = json!(true);
    response["state"]["code"] = json!(1);
    assert!(anniversary_data(&response).is_err());
}

async fn read_request_headers(socket: &mut TcpStream) {
    let mut lines = BufReader::new(socket).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.is_empty() {
            return;
        }
    }
    panic!("连接关闭前未读到完整的 HTTP 请求头");
}

#[test]
fn status_accepts_snapshots_without_an_engine_result() {
    // 客户端初始/重置对象中的 code 为 undefined，经 CDP 序列化后会被省略。
    for raw in [
        json!({"bytes":0,"msg":""}),
        json!({"bytes":0,"code":null,"msg":"","networkDetectData":null}),
        json!({"bytes":0,"msg":"","checkSpeedUpInfo":{"canSpeedup":true}}),
        json!({"bytes":0,"msg":"","checkSpeedUpInfo":{"canSpeedup":false,"blockType":3}}),
    ] {
        let status = normalize_status(&raw).unwrap();
        assert_eq!(status["active"], false);
        assert_eq!(status["code"], Value::Null);
        assert_eq!(status["gameId"], Value::Null);
        assert_eq!(status["allowed"], raw["checkSpeedUpInfo"]["canSpeedup"]);
        assert_eq!(status["blockType"], raw["checkSpeedUpInfo"]["blockType"]);
    }
    let unconfirmed = normalize_status(&json!({
        "bytes":0,"msg":"","gameId":42
    }))
    .unwrap();
    assert_eq!(unconfirmed["active"], false);
    assert_eq!(unconfirmed["code"], Value::Null);
}

#[test]
fn status_preserves_active_game_and_failure_details() {
    let active = normalize_status(&json!({
        "code":0,"gameId":42,
        "gameData":{"gameInfo":{"aliasName":"测试游戏"}},
        "area":{"areaId":7},
        "checkSpeedUpInfo":{"canSpeedup":true}
    }))
    .unwrap();
    assert_eq!(active["active"], true);
    assert_eq!(active["gameId"], 42);
    assert_eq!(active["gameName"], "测试游戏");
    assert_eq!(active["areaId"], 7);
    assert_eq!(active["allowed"], true);

    let failed = normalize_status(&json!({
        "code":-1,"gameId":42,"msg":"测试失败信息",
        "checkSpeedUpInfo":{"canSpeedup":false,"blockType":3}
    }))
    .unwrap();
    assert_eq!(failed["active"], false);
    assert_eq!(failed["code"], -1);
    assert_eq!(failed["message"], "测试失败信息");
    assert_eq!(failed["allowed"], false);
    assert_eq!(failed["blockType"], 3);
}

#[test]
fn status_does_not_count_unidentified_games_or_accept_malformed_responses() {
    for game_id in [Value::Null, json!(0), json!(-1), json!(1.5), json!("42")] {
        let status = normalize_status(&json!({"code":0,"gameId":game_id})).unwrap();
        assert_eq!(status["active"], false);
        assert_eq!(status["gameId"], Value::Null);
    }
    for raw in [
        json!([]),
        json!(false),
        json!("invalid"),
        json!(0),
        json!({"code":"invalid"}),
        json!({"code":false}),
        json!({"code":0.5}),
        json!({"unexpected":true}),
    ] {
        assert!(normalize_status(&raw).is_err());
    }
}

#[test]
fn cdp_accepts_only_loopback_and_expected_port() {
    assert_eq!(
        local_websocket_url("ws://localhost:9222/devtools/page/abc", 9222)
            .unwrap()
            .host_str(),
        Some("127.0.0.1")
    );
    assert!(local_websocket_url("ws://[::1]:9222/devtools/page/abc", 9222).is_ok());
    for address in [
        "ws://example.org:9222/devtools/page/a",
        "ws://127.0.0.1:9223/devtools/page/a",
        "wss://127.0.0.1:9222/devtools/page/a",
        "ws://user@127.0.0.1:9222/devtools/page/a",
        "ws://127.0.0.1:9222/other",
        "ws://127.0.0.1:9222/devtools/page/a?url=remote",
    ] {
        assert!(local_websocket_url(address, 9222).is_err(), "{address}");
    }
}

#[test]
fn business_rejections_are_definitive_but_unknown_json_is_not() {
    for result in [
        json!({"state":{"code":400,"msg":"未完成"}}),
        json!({"data":{"state":{"code":"5000001","message":"活动结束"}}}),
    ] {
        assert!(api_data(&result).unwrap_err().definitive);
    }
    for result in [
        Value::Null,
        json!({}),
        json!({"state":{}}),
        json!({"data":null}),
        json!({"success":false}),
        json!({"data":{"success":false}}),
    ] {
        assert!(!api_data(&result).unwrap_err().definitive);
    }
    for code in [json!(200), json!(2000000), json!("200"), json!("2000000")] {
        assert_eq!(
            api_data(&json!({"state":{"code":code},"data":{"awardNum":1}})).unwrap(),
            json!({"awardNum":1})
        );
    }
    assert_eq!(
        api_data(&json!({"data":{"activeInfo":{}}})).unwrap(),
        json!({"activeInfo":{}})
    );
}

#[tokio::test]
async fn missing_activity_detail_is_read_once_more_but_api_errors_are_not_retried() {
    use std::future::ready;

    let mut responses = [
        json!({"state":{"code":200},"data":{}}),
        json!({"data":{"activeInfo":{"lotteryTicket":1}}}),
    ]
    .into_iter();
    let info = read_active_info(|| ready(api_data(&responses.next().unwrap())))
        .await
        .unwrap();
    assert_eq!(info["lotteryTicket"], 1);

    let mut reads = 0;
    let error = read_active_info(|| {
        reads += 1;
        ready(api_data(&json!({"data":{"activeInfo":null}})))
    })
    .await
    .unwrap_err();
    assert_eq!(reads, 2);
    assert!(error.contains("activeInfo"));

    reads = 0;
    let error = read_active_info(|| {
        reads += 1;
        ready(api_data(&json!({"state":{"code":403,"msg":"访问失败"}})))
    })
    .await
    .unwrap_err();
    assert_eq!(reads, 1);
    assert_eq!(error, "访问失败（403）");
}

#[test]
fn session_limits_domain_path_expiry_and_keeps_plus_in_csrf() {
    let session = ActivitySession::new("fixture", &json!([
            {"name":"csrfToken","value":"abc%2Bdef+ghi","domain":".biubiu001.com","path":"/","expires":-1,"secure":true},
            {"name":"session","value":"good","domain":"www.biubiu001.com","path":ROUTE,"expires":-1},
            {"name":"expired","value":"bad","domain":"www.biubiu001.com","path":"/","expires":1},
            {"name":"differentPath","value":"bad","domain":"www.biubiu001.com","path":"/other"},
            {"name":"foreign","value":"bad","domain":"evil.example","path":"/"}
        ])).unwrap();
    let headers = session
        .headers(
            &Url::parse(&format!("{ORIGIN}{ROUTE}/draw")).unwrap(),
            "abc",
        )
        .unwrap();
    assert_eq!(headers["x-csrf-token"], "abc+def+ghi");
    assert_eq!(headers[COOKIE], "session=good; csrfToken=abc%2Bdef+ghi");
    assert!(headers[COOKIE].is_sensitive());
    assert!(session
        .headers(
            &Url::parse("https://example.org/activity/activityTemplate/draw").unwrap(),
            "abc"
        )
        .is_err());
    assert!(percent_decode("bad%XX").is_err());
}

#[test]
fn session_preserves_browser_cookie_values() {
    // Chromium 的 Cookie 值可以包含逗号、空格、引号和反斜杠，不能擅自转义。
    let values = [
        "1700000000,1700000060",
        r#"{"source":"pc", "label":"a\\b"}"#,
        r#""quoted value""#,
        "中文值",
        "",
    ];
    let url = Url::parse(&format!("{ORIGIN}{ROUTE}")).unwrap();
    for value in values {
        let session = ActivitySession::new(
            "fixture",
            &json!([
                {"name":"csrfToken","value":"test-token","domain":"www.biubiu001.com","path":"/"},
                {"name":"browserValue","value":value,"domain":".biubiu001.com","path":"/"}
            ]),
        )
        .unwrap_or_else(|_| panic!("浏览器兼容的 Cookie 被误判"));
        let headers = session.headers(&url, "abc").unwrap();
        assert_eq!(
            headers[COOKIE].as_bytes(),
            format!("csrfToken=test-token; browserValue={value}").as_bytes()
        );
        assert_eq!(headers["x-csrf-token"], "test-token");
        assert!(headers[COOKIE].is_sensitive());
        assert!(headers["x-csrf-token"].is_sensitive());
    }
}

#[test]
fn session_rejects_cookie_delimiters_and_control_characters() {
    for value in [
        "value; injected=1",
        "value\r\nX-Injected: 1",
        "a\tb",
        "a\0b",
        "a\u{7f}b",
    ] {
        assert!(ActivitySession::new(
            "fixture",
            &json!([
                {"name":"session","value":value,"domain":"www.biubiu001.com","path":"/"}
            ])
        )
        .is_err());
    }
    for name in ["", "bad=name", "bad;name", "bad\r\nname"] {
        assert!(ActivitySession::new(
            "fixture",
            &json!([
                {"name":name,"value":"value","domain":"www.biubiu001.com","path":"/"}
            ])
        )
        .is_err());
    }
}

#[test]
fn catalog_deduplicates_and_removes_session_query_parameters() {
    let result = json!({"success":true,"data":{"drawActiveList":[
            {"activeLink":format!("{}&serviceTicket=secret",domain::public_url("a")),"activeName":"A","cookie":"secret"},
            {"activeLink":"https://evil.example/"}],"residentActiveList":[{"activeLink":domain::public_url("a")}]}});
    let entries = center_entries(&result, &[]).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        json!(entries[0]),
        json!({"activeLink":domain::public_url("a"),"activeName":"A","manual":false})
    );
    let manual: ActivityEntry = serde_json::from_value(
        json!({"activeLink":domain::public_url("b"),"activeName":"B","manual":true}),
    )
    .unwrap();
    let merged = center_entries(
        &result,
        &[
            serde_json::from_value(
                json!({"activeLink":domain::public_url("a"),"activeName":"旧名称","manual":true}),
            )
            .unwrap(),
            manual.clone(),
            serde_json::from_value(json!({"activeLink":domain::public_url("c"),"manual":false}))
                .unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].active_name, "A");
    assert_eq!(merged[0].manual.value(), Some(&true));
    assert_eq!(json!(merged[1]), json!(manual));
    assert_eq!(
        json!(center_entries(&json!({"success":true,"data":{}}), &merged).unwrap()),
        json!(merged)
    );
}

#[path = "tests/catalog.rs"]
mod catalog;
#[path = "tests/games.rs"]
mod games;
