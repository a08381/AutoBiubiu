use super::*;

#[test]
fn activity_url_validates_origin_path_and_id() {
    assert_eq!(activity_id(&public_url("Aa_01-b")).unwrap(), "Aa_01-b");
    assert_eq!(
        activity_id(
            "https://WWW.BIUBIU001.COM:443/activity/activityTemplate?activityUuid=%61_1#rules"
        )
        .unwrap(),
        "a_1"
    );
    for url in [
        "https://example.org/activity/activityTemplate?activityUuid=x",
        "http://www.biubiu001.com/activity/activityTemplate?activityUuid=x",
        "https://www.biubiu001.com:444/activity/activityTemplate?activityUuid=x",
        "https://www.biubiu001.com.evil.test/activity/activityTemplate?activityUuid=x",
        "https://www.biubiu001.com./activity/activityTemplate?activityUuid=x",
        "https://www.biubiu001.com/activity/activityTemplate/?activityUuid=x",
        "https://www.biubiu001.com/activity/other?activityUuid=x",
        "https://www.biubiu001.com/activity/activityTemplate",
        "https://www.biubiu001.com/activity/activityTemplate?activityUuid=",
        "https://www.biubiu001.com/activity/activityTemplate?activityUuid=a%2Fb",
        "https://www.biubiu001.com/activity/activityTemplate?activityUuid=a+b",
        "https://www.biubiu001.com/activity/activityTemplate?activityUuid=中文",
        "/activity/activityTemplate?activityUuid=x",
    ] {
        assert!(activity_id(url).is_err(), "{url}");
    }
}

#[test]
fn activity_url_rejects_all_userinfo() {
    for userinfo in ["user@", "user:pass@", ":pass@", ":@", "@", "user%40other@"] {
        let url = format!("https://{userinfo}www.biubiu001.com{ROUTE}?activityUuid=x");
        assert!(activity_id(&url).is_err(), "{url}");
    }
}

#[test]
fn activity_url_uses_first_query_id() {
    let prefix = format!("{ORIGIN}{ROUTE}");
    assert_eq!(
        activity_id(&format!("{prefix}?activityUuid=first&activityUuid=second")).unwrap(),
        "first"
    );
    assert!(activity_id(&format!("{prefix}?activityUuid=&activityUuid=second")).is_err());
    assert_eq!(
        activity_id(&format!("{prefix}?other=a@b&activityUuid=x")).unwrap(),
        "x"
    );
}

#[test]
fn public_url_encodes_like_encode_uri_component() {
    assert_eq!(
        public_url("a b/中+"),
        format!("{ORIGIN}{ROUTE}?activityUuid=a%20b%2F%E4%B8%AD%2B")
    );
    assert!(public_url("-_.!~*'()").ends_with("activityUuid=-_.!~*'()"));
}

#[test]
fn initial_state_parses_multiline_json_data() {
    assert_eq!(
        parse_initial_state(
            "<script>window.__INITIAL_STATE__ = {\n\"actInfo\":{\"tasks\":[]}};\n</script>"
        )
        .unwrap(),
        json!({"actInfo":{"tasks":[]}})
    );
    assert_eq!(
        parse_initial_state("<script>window.__INITIAL_STATE__ = {\"text\":\"}; keep\"};</script>")
            .unwrap(),
        json!({"text":"}; keep"})
    );
    assert_eq!(
        parse_initial_state("<script>window.__INITIAL_STATE__=null;</script>").unwrap(),
        Value::Null
    );
}

#[test]
fn initial_state_rejects_executable_or_missing_data() {
    for html in [
        "<script>window.__INITIAL_STATE__ = alert(1);</script>",
        "<script>window.__INITIAL_STATE__ = {\"x\":1};alert(1);</script>",
        "<script>window.__INITIAL_STATE__ = {x:1};</script>",
        "<script>window.__INITIAL_STATE__ = {\"x\":1,};</script>",
        "<script>window.__INITIAL_STATE__ = {};",
        "<html></html>",
    ] {
        assert!(parse_initial_state(html).is_err(), "{html}");
    }
}

#[test]
fn requirement_extracts_pc_durations_without_version_or_draw_counts() {
    for (title, name, seconds) in [
        ("加速《黎明杀机》10min", "黎明杀机", 600),
        ("每天加速赛马娘繁中版PC端超5分钟", "赛马娘繁中版", 300),
        ("加速COD系列游戏 10min", "COD", 600),
        ("每天加速街头霸王6 游戏 超10分钟", "街头霸王6", 600),
        ("加速PUBG 30min", "PUBG", 1800),
        ("加速《游戏2》1.5小时", "游戏2", 5400),
        ("加速GTA5Steam版10分钟", "GTA5Steam版", 600),
        ("加速战地2042S5赛季10分钟", "战地2042S5赛季", 600),
        ("加速赛车2HD版1h以上", "赛车2HD版", 3600),
    ] {
        assert_eq!(
            task_requirement(&json!({"type":7,"title":title,"subTitle":"获得1次抽奖机会"})),
            json!({"supported":true,"gameName":name,"seconds":seconds,"platformId":6}),
            "{title}"
        );
    }
}

#[test]
fn requirement_rejects_mobile_and_non_acceleration_tasks() {
    for suffix in ["手机端", "移动端", "安卓端", "iOS端", "IOS端", "手游端"] {
        assert_eq!(
            task_requirement(
                &json!({"type":7,"title":format!("每天加速边狱公司{suffix}超10分钟")})
            )["supported"],
            false
        );
        assert_eq!(
            task_requirement(&json!({"type":7,"title":"加速《游戏》10min","subTitle":suffix}))
                ["supported"],
            false
        );
    }
    for task in [
        json!({"type":11,"title":"游戏内累计生存时间30分钟"}),
        json!({"type":8,"title":"邀请好友加速10分钟"}),
        json!({"type":7,"title":"加速任意游戏"}),
        json!({"type":"7","title":"加速《游戏》10min"}),
    ] {
        assert_eq!(task_requirement(&task)["supported"], false);
    }
}

#[test]
fn warframe_mobile_requirements_are_rejected_for_every_name_and_platform_hint() {
    for name in ["Warframe", "WARFRAME", "星际战甲", "星際戰甲"] {
        for suffix in [
            "手机端",
            "移动端",
            "安卓",
            "安卓端",
            "iOS",
            "iOS端",
            "手游",
            "手游端",
        ] {
            for title in [
                format!("每天加速{name}{suffix}超10分钟"),
                format!("加速《{name}》{suffix}10min"),
                format!("加速《{name}{suffix}》10min"),
            ] {
                let requirement = task_requirement(&json!({"type":7,"title":title}));
                assert_eq!(
                    requirement,
                    json!({"supported":false,"reason":MOBILE_REASON}),
                    "{title}"
                );
            }
        }
    }
}

#[test]
fn warframe_pc_requirements_keep_the_original_search_name() {
    for name in [
        "Warframe",
        "WARFRAME",
        "星际战甲",
        "星際戰甲",
        "Helios",
        "Bioshock",
    ] {
        assert_eq!(
            task_requirement(&json!({"type":7,"title":format!("加速《{name}》PC端5分钟")})),
            json!({"supported":true,"gameName":name,"seconds":300,"platformId":6})
        );
    }
}

#[test]
fn mobile_requirements_cannot_be_overridden_by_console_platforms_or_reward_names() {
    for task in [
        json!({"type":7,"title":"加速《Warframe攻略》手机端10分钟"}),
        json!({"type":7,"title":"加速《其他游戏》手机端10分钟","subTitle":"Warframe 活动"}),
        json!({"type":7,"title":"加速其他游戏手机端10分钟","subTitle":"奖励来自《Warframe》"}),
        json!({"type":7,"title":"加速《Warframe》手机端 PS5 10分钟"}),
        json!({"type":7,"title":"加速《Warframe》手机端10分钟","platformId":9}),
        json!({"type":11,"title":"绑定《Warframe》手机端"}),
    ] {
        assert_eq!(task_requirement(&task)["supported"], false, "{task}");
        assert!(task_requirement(&task).get("sharedAcceleration").is_none());
    }
    for (hint, platform) in [("PS5", 8), ("Xbox", 9), ("Switch", 7), ("Steam Deck", 10)] {
        let requirement =
            task_requirement(&json!({"type":7,"title":format!("加速《Warframe》 {hint} 10分钟")}));
        assert_eq!(requirement["supported"], true);
        assert_eq!(requirement["platformId"], platform);
        assert!(requirement.get("sharedAcceleration").is_none());
    }
    let invalid = task_requirement(&json!({"type":7,"title":"加速《Warframe》手机端0分钟"}));
    assert_eq!(invalid["supported"], false);
    assert_eq!(invalid["reason"], MOBILE_REASON);
}

#[test]
fn mobile_cache_uses_task_description_and_preserves_reward_state() {
    let pc = json!({"id":101,"type":7,"title":"加速《星际战甲》PC端5分钟",
            "status":2,"finishCount":1,"supported":true,"gameName":"星际战甲","seconds":300,"platformId":6,"canConfigure":true});
    let other = json!({"id":2,"type":7,"title":"加速《边狱公司》手机端10分钟",
            "status":1,"finishCount":0,"supported":false,"reason":MOBILE_REASON,"canConfigure":false});
    let mut activities = [json!({"id":"a","tasks":[
        {"id":"mobile-202","type":7,"title":"Warframe","description":"加速《Warframe》移动端10分钟",
            "status":2,"finishCount":3,"supported":true,"gameName":"Warframe","seconds":600,
            "platformId":6,"sharedAcceleration":"warframe-pc"},
        pc,
        other
    ]})];
    normalize_task_platforms(&mut activities);
    let task = &activities[0]["tasks"][0];
    assert_eq!(task["id"], "mobile-202");
    assert_eq!(task["canConfigure"], false);
    assert_eq!(task["status"], 2);
    assert_eq!(task["finishCount"], 3);
    assert_eq!(task["supported"], false);
    assert_eq!(task["reason"], MOBILE_REASON);
    assert_eq!(task["gameName"], "Warframe");
    assert_eq!(task["seconds"], 600);
    assert_eq!(task["platformId"], 6);
    assert_eq!(task["sharedAcceleration"], "warframe-pc");
    assert_eq!(activities[0]["tasks"][1], pc);
    assert_eq!(activities[0]["tasks"][2], other);
    let normalized = activities.clone();
    normalize_task_platforms(&mut activities);
    assert_eq!(activities, normalized);
}

#[test]
fn cached_mobile_reason_stays_disabled_without_task_description() {
    let task = json!({"id":"00202","type":7,"title":"每日奖励",
            "status":2,"finishCount":"4","supported":true,"seconds":600,"reason":MOBILE_REASON});
    let mut activities = [json!({"id":"a","tasks":[task]})];
    normalize_task_platforms(&mut activities);
    let task = &activities[0]["tasks"][0];
    assert_eq!(task["id"], "00202");
    assert_eq!(task["status"], 2);
    assert_eq!(task["finishCount"], "4");
    assert_eq!(task["supported"], false);
    assert_eq!(task["reason"], MOBILE_REASON);
    let plan = json!(build_plan(
        &activities,
        &json!({"a:00202":{"gameId":42,"manual":true,"seconds":600}}),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"], json!([]));
    assert_eq!(plan["skipped"][0]["reason"], MOBILE_REASON);
}

#[test]
fn legacy_sharing_marker_does_not_change_requirements_or_planning() {
    for name in ["Warframe", "星际战甲", "其他游戏"] {
        for (hint, platform) in [("PC端", 6), ("PS5端", 8), ("Xbox端", 9), ("手机端", 6)] {
            for status in [1, 2, 3] {
                let task = json!({"id":"00202","type":7,"title":format!("加速《{name}》{hint}10分钟"),
                        "status":status,"finishCount":"4"});
                let mut legacy = task.clone();
                legacy["sharedAcceleration"] = json!("warframe-pc");
                assert_eq!(task_requirement(&legacy), task_requirement(&task));
                let mut activities = [json!({"id":"a","tasks":[task]})];
                let mut marked = [json!({"id":"a","tasks":[legacy]})];
                normalize_task_platforms(&mut activities);
                normalize_task_platforms(&mut marked);
                assert_eq!(marked[0]["tasks"][0]["sharedAcceleration"], "warframe-pc");
                marked[0]["tasks"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("sharedAcceleration");
                assert_eq!(marked, activities);
                marked[0]["tasks"][0]["sharedAcceleration"] = json!("warframe-pc");
                let mappings = json!({"a:00202":{"gameId":42,"platformId":platform,"manual":true,"seconds":600}});
                let plan = json!(build_plan(&marked, &mappings, None, NOW));
                assert_eq!(plan, json!(build_plan(&activities, &mappings, None, NOW)));
                assert_eq!(
                    plan["totalSeconds"],
                    if hint == "手机端" || status != 1 {
                        0
                    } else {
                        600
                    }
                );
            }
        }
    }
}

#[test]
fn requirement_takes_maximum_duration_and_supports_units() {
    for (unit, multiplier) in [
        ("分钟", 60),
        ("MINUTES", 60),
        ("min", 60),
        ("小时", 3600),
        ("hour", 3600),
        ("H", 3600),
        ("秒", 1),
        ("秒钟", 1),
        ("SECONDS", 1),
        ("s", 1),
    ] {
        let task = json!({"type":7,"title":format!("加速《游戏2》2{unit}")});
        assert_eq!(task_requirement(&task)["seconds"], 2 * multiplier);
    }
    let task = json!({"type":7,"title":"累计加速《游戏》5分钟。加速《游戏》10min","subTitle":"获得99次抽奖机会"});
    assert_eq!(task_requirement(&task)["seconds"], 600);
    assert_eq!(
        task_requirement(&json!({"type":7,"title":"游戏","subTitle":"加速《另一游戏》3分钟"}))
            ["gameName"],
        "另一游戏"
    );
}

#[test]
fn requirement_preserves_unresolved_fields_and_rejects_invalid_lengths() {
    assert_eq!(
        task_requirement(&json!({"type":7,"title":"加速任意游戏"})),
        json!({"supported":false,"reason":REQUIREMENT_REASON,"gameName":null,"seconds":null,"platformId":6})
    );
    for title in [
        "加速《游戏》0分钟",
        "加速《游戏》-5分钟",
        "加速《游戏》25小时",
    ] {
        assert_eq!(
            task_requirement(&json!({"type":7,"title":title}))["supported"],
            false
        );
    }
    assert_eq!(
        task_requirement(&json!({"type":7,"title":"加速《游戏》24小时"}))["seconds"],
        86400
    );
    assert_eq!(
        task_requirement(&json!({"type":7,"title":"加速1分钟"}))["supported"],
        false
    );
}

#[test]
fn simplify_activity_preserves_json_fields_and_id_types() {
    let entry = json!({"activeLink":public_url("abc"),"activeName":"入口名","activeCoverImg":"入口封面","startTime":2,"endTime":3});
    let info = json!({"startTime":10,"endTime":20,"activeCoverImg":"详情封面","isOver":1,"lotteryTicket":"3",
    "freeGiftModule":{"id":1},"tasks":[
        {"taskId":123,"type":7,"status":2,"title":"加速《游戏》10min","subTitle":"获得1次抽奖机会","awardNum":2,"finishCount":1},
        {"taskId":"00123","type":7,"status":1,"title":"加速《游戏》5min","finishCount":"2"},
        {"type":11,"title":"游戏内累计生存时间30分钟"},
        {"taskId":0,"type":7,"title":"加速《游戏》1min"}
    ]});
    let result = simplify_activity(
        &entry,
        &info,
        &json!({"pageTitle":"配置名","ruleContent":["规则"]}),
    )
    .unwrap();
    assert_eq!(result["id"], "abc");
    assert_eq!(result["name"], "入口名");
    assert_eq!(result["cover"], "入口封面");
    assert_eq!(result["startTime"], 10);
    assert_eq!(result["endTime"], 20);
    assert_eq!(result["isOver"], true);
    assert_eq!(result["tickets"], 3);
    assert_eq!(result["rules"], json!(["规则"]));
    assert_eq!(result["freeGiftModule"], json!({"id":1}));
    assert_eq!(
        result["tasks"][0],
        json!({"id":123,"type":7,"status":2,"title":"加速《游戏》10min",
            "description":"获得1次抽奖机会","awardNum":2,"finishCount":1,"supported":true,"gameName":"游戏","seconds":600,"platformId":6,"canConfigure":true})
    );
    assert_eq!(result["tasks"][1]["id"], "00123");
    assert_eq!(result["tasks"][1]["finishCount"], 2);
    assert_eq!(result["tasks"][2]["id"], "type-11");
    assert_eq!(result["tasks"][2]["canConfigure"], false);
    assert!(result["tasks"][2].get("finishCount").is_none());
    assert_eq!(result["tasks"][3]["id"], 0);
    assert!(result["tasks"][1].get("awardNum").is_none());
}

#[test]
fn simplify_activity_fallbacks_and_missing_dates_match_js() {
    let entry = json!({"activeLink":public_url("a"),"startTime":2,"endTime":3});
    let result = simplify_activity(
        &entry,
        &json!({"startTime":0,"endTime":null,"activeCoverImg":"详情封面"}),
        &json!({"pageTitle":"配置名"}),
    )
    .unwrap();
    assert_eq!(result["name"], "配置名");
    assert_eq!(result["cover"], "详情封面");
    assert_eq!(result["startTime"], 2);
    assert_eq!(result["endTime"], 3);
    assert_eq!(result["tickets"], 0);
    assert_eq!(result["freeGiftModule"], Value::Null);
    let missing = simplify_activity(
        &json!({"activeLink":public_url("a")}),
        &json!({}),
        &json!({}),
    )
    .unwrap();
    assert_eq!(
        missing,
        json!({"id":"a","name":"a","url":public_url("a"),"cover":"","isOver":false,
            "tickets":0,"rules":[],"freeGiftModule":null,"tasks":[]})
    );
}

#[test]
fn simplify_activity_reports_invalid_url_or_tasks() {
    assert!(simplify_activity(&json!({}), &json!({}), &json!({})).is_err());
    let entry = json!({"activeLink":public_url("a")});
    for tasks in [json!({}), json!("wrong"), json!([null])] {
        assert!(simplify_activity(&entry, &json!({"tasks":tasks}), &json!({})).is_err());
    }
}
