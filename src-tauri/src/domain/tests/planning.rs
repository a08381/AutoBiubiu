use super::*;

#[test]
fn requirement_distinguishes_console_tasks_from_the_pc_client() {
    for (suffix, platform) in [
        ("PS端", 8),
        ("PS5版", 8),
        ("ＰＳ５版", 8),
        ("Xbox端", 9),
        ("Switch端", 7),
        ("Steam Deck端", 10),
        ("Steam-Deck 版", 10),
    ] {
        let task = json!({"type":7,"title":format!("加速《GTA6》{suffix}10min"),
                "subTitle":format!("使用biubiu加速器（PC端）累计加速《GTA6》{suffix}10min")});
        let requirement = task_requirement(&task);
        assert_eq!(requirement["supported"], true);
        assert_eq!(requirement["platformId"], platform);
        assert_eq!(requirement["gameName"], "GTA6");
        assert_eq!(requirement["seconds"], 600);
    }
    assert_eq!(
        task_platform(&json!({"title":"加速《Xbox PC Game Pass》PC端10min"})).unwrap(),
        6
    );
    assert!(task_platform(&json!({"title":"加速《GTA6》PS端或Xbox端10min"})).is_err());
    assert_eq!(
        task_platform(&json!({"title":"加速《GTA6》10min","subTitle":"PS：每日限领1次"})).unwrap(),
        PC_PLATFORM
    );
    assert!(task_platform(&json!({"title":"加速《GTA6》主机端10min"})).is_err());
    assert!(task_platform(&json!({"title":"游戏机加速《GTA6》10min"})).is_err());
    assert_eq!(
        task_platform(&json!({"title":"加速《游戏机》10min"})).unwrap(),
        PC_PLATFORM
    );
    assert_eq!(
        task_requirement(&json!({"type":7,"title":"加速《游戏》10min","description":"手机端"}))
            ["supported"],
        false
    );
}

#[test]
fn cached_requirements_correct_old_duration_and_platform_without_overriding_manual_time() {
    let mut activities = [json!({"id":"a","tasks":[{
        "id":"001","type":7,"status":1,"finishCount":2,"supported":true,
        "title":"加速GTA5Steam版10分钟","description":"PS：每日限领1次",
        "gameName":"GTA","seconds":5,"platformId":8
    }]})];
    normalize_task_platforms(&mut activities);
    let task = &activities[0]["tasks"][0];
    assert_eq!(task["platformId"], PC_PLATFORM);
    assert_eq!(task["seconds"], 600);
    assert_eq!(task["gameName"], "GTA5Steam版");
    assert_eq!(task["finishCount"], 2);
    let mapping = json!({"a:001":{"gameId":42,"manual":true,"seconds":720}});
    assert_eq!(
        json!(build_plan(&activities, &mapping, None, NOW))["groups"][0]["seconds"],
        720
    );
    assert_eq!(
        task_platform(&json!({"title":"加速FPS游戏10分钟"})).unwrap(),
        PC_PLATFORM
    );
    assert_eq!(task_platform(&json!({"platformId":8})).unwrap(), 8);
}

#[test]
fn cached_console_tasks_reject_legacy_pc_mappings_even_when_manual() {
    let mut tasks = vec![json!({"id":"gta","tasks":[
        {"id":1,"type":7,"status":1,"title":"加速《GTA6》PS端10min","supported":true,"seconds":600},
        {"id":2,"type":7,"status":1,"title":"加速《GTA6》Xbox端10min","supported":true,"seconds":600},
        {"id":3,"type":9,"status":1,"title":"点击领取","canConfigure":true}
    ]})];
    normalize_task_platforms(&mut tasks);
    assert_eq!(tasks[0]["tasks"][0]["platformId"], 8);
    assert_eq!(tasks[0]["tasks"][1]["platformId"], 9);
    assert_eq!(tasks[0]["tasks"][2]["canConfigure"], false);
    for manual in [false, true] {
        let plan = json!(build_plan(
            &tasks,
            &json!({
                "gta:1":{"gameId":11001121,"manual":manual},
                "gta:2":{"gameId":11001121,"platformId":6,"manual":manual}
            }),
            None,
            NOW,
        ));
        assert_eq!(plan["groups"], json!([]));
        assert_eq!(plan["skipped"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn console_platforms_have_separate_groups_and_durations() {
    let mut ps = activity("ps", 600, 1);
    ps["tasks"][0]["platformId"] = json!(8);
    let mut xbox = activity("xbox", 600, 1);
    xbox["tasks"][0]["platformId"] = json!(9);
    let plan = json!(build_plan(
        &[ps, xbox],
        &json!({
            "ps:1":{"gameId":42,"platformId":8},
            "xbox:1":{"gameId":42,"platformId":9}
        }),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 2);
    assert_eq!(plan["groups"][0]["platformId"], 8);
    assert_eq!(plan["groups"][1]["platformId"], 9);
    assert_ne!(plan["groups"][0]["id"], plan["groups"][1]["id"]);
    assert_eq!(plan["totalSeconds"], 1200);
}

#[test]
fn acceleration_requires_the_requested_platform_and_area() {
    let status = json!({"active":true,"gameId":42,"platformId":8,"areaId":7});
    assert!(acceleration_matches(&status, 42, 8, Some(7)));
    assert!(!acceleration_matches(&status, 42, 9, Some(7)));
    assert!(!acceleration_matches(&status, 42, 8, Some(8)));
    assert!(!acceleration_matches(&status, 41, 8, Some(7)));
    let legacy = json!({"active":true,"gameId":42});
    assert!(acceleration_matches(&legacy, 42, 6, None));
    assert!(!acceleration_matches(&legacy, 42, 8, None));
}

#[test]
fn plan_shares_same_game_and_uses_maximum_not_sum() {
    let plan = json!(build_plan(
        &[activity("a", 300, 1), activity("b", 600, 1)],
        &mapping(&[("a", 1), ("b", 1)]),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 1);
    assert_eq!(plan["totalSeconds"], 600);
    assert_eq!(plan["groups"][0]["id"], "1:auto");
    assert_eq!(plan["groups"][0]["tasks"].as_array().unwrap().len(), 2);
}

fn warframe_activity() -> Value {
    simplify_activity(
        &json!({"activeLink":public_url("warframe"),"activeName":"Warframe"}),
        &json!({"startTime":1,"endTime":NOW + 86400000,"tasks":[
            {"taskId":101,"type":7,"status":1,"title":"加速《Warframe》PC端5分钟"},
            {"taskId":"mobile-202","type":7,"status":1,"title":"加速《Warframe》手机端10分钟"}
        ]}),
        &json!({}),
    )
    .unwrap()
}

#[test]
fn warframe_plan_keeps_only_pc_rewards_with_original_ids_and_duration() {
    let plan = json!(build_plan(
        &[warframe_activity()],
        &json!({
            "warframe:101":{"gameId":42,"gameName":"Warframe","platformId":6},
            "warframe:mobile-202":{"gameId":42,"gameName":"Warframe","platformId":6}
        }),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 1);
    assert_eq!(plan["totalSeconds"], 300);
    let group = &plan["groups"][0];
    assert_eq!(group["platformId"], 6);
    assert_eq!(group["gameId"], 42);
    assert_eq!(group["tasks"][0]["taskId"], 101);
    assert_eq!(group["tasks"][0]["seconds"], 300);
    assert_eq!(group["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        plan["skipped"],
        json!([{"key":"warframe:mobile-202","reason":MOBILE_REASON}])
    );
}

#[test]
fn warframe_mobile_description_survives_simplification_cache_and_planning() {
    for (subtitle, description) in [
        ("", "加速《Warframe》手机端10分钟"),
        ("每日奖励", "加速《Warframe》手机端10分钟"),
        ("加速《Warframe》手机端10分钟", "每日奖励"),
    ] {
        let mut activity = simplify_activity(
            &json!({"activeLink":public_url("warframe")}),
            &json!({"tasks":[{
                "taskId":"mobile-202","type":7,"status":1,"title":"每天累计加速10分钟",
                "subTitle":subtitle,"description":description
            }]}),
            &json!({}),
        )
        .unwrap();
        let task = &activity["tasks"][0];
        assert_eq!(task["supported"], false);
        assert_eq!(task["reason"], MOBILE_REASON);
        assert!(task.get("sharedAcceleration").is_none());
        assert!(task["description"].as_str().unwrap().contains("Warframe"));
        normalize_task_platforms(std::slice::from_mut(&mut activity));
        let plan = json!(build_plan(
            &[activity],
            &json!({"warframe:mobile-202":{"gameId":42,"platformId":6,"manual":true,"seconds":600}}),
            None,
            NOW,
        ));
        assert_eq!(plan["totalSeconds"], 0);
        assert_eq!(plan["groups"], json!([]));
        assert_eq!(
            plan["skipped"],
            json!([{"key":"warframe:mobile-202","reason":MOBILE_REASON}])
        );
    }
}

#[test]
fn warframe_mobile_ready_reward_stays_excluded_after_pc_is_claimed() {
    let mut activity = warframe_activity();
    activity["tasks"][0]["status"] = json!(3);
    activity["tasks"][1]["status"] = json!(2);
    activity["tasks"][1]["supported"] = json!(true);
    activity["tasks"][1]["sharedAcceleration"] = json!("warframe-pc");
    let plan = json!(build_plan(
        &[activity],
        &json!({"warframe:mobile-202":{"gameId":42,"platformId":6,"manual":true,"seconds":600}}),
        None,
        NOW,
    ));
    assert_eq!(plan["totalSeconds"], 0);
    assert_eq!(plan["groups"], json!([]));
    assert_eq!(
        plan["skipped"][1],
        json!({"key":"warframe:mobile-202","reason":MOBILE_REASON})
    );
}

#[test]
fn warframe_mobile_tasks_reject_legacy_manual_mappings_on_every_platform_and_status() {
    for status in [1, 2, 3] {
        for platform in [1, 6, 7, 8, 9, 10] {
            for manual in [false, true] {
                let mut activity = warframe_activity();
                activity["tasks"][1]["status"] = json!(status);
                activity["tasks"][1]["supported"] = json!(true);
                activity["tasks"][1]["seconds"] = json!(600);
                activity["tasks"][1]["sharedAcceleration"] = json!("warframe-pc");
                let plan = json!(build_plan(
                    &[activity],
                    &json!({"warframe:mobile-202":{"gameId":42,"platformId":platform,
                            "manual":manual,"seconds":600}}),
                    None,
                    NOW,
                ));
                assert_eq!(plan["groups"], json!([]));
                assert_eq!(plan["totalSeconds"], 0);
                assert_eq!(plan["skipped"][1]["reason"], MOBILE_REASON);
            }
        }
    }
}

#[test]
fn plan_excludes_claimed_expired_and_keeps_areas_separate() {
    let mut old = activity("old", 600, 1);
    old["endTime"] = json!(1);
    let plan = json!(build_plan(
        &[
            activity("a", 600, 1),
            activity("b", 600, 1),
            activity("done", 600, 3),
            old,
        ],
        &json!({"a:1":{"gameId":1,"areaId":10},"b:1":{"gameId":1,"areaId":20},"done:1":{"gameId":2},"old:1":{"gameId":3}}),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 2);
    assert_eq!(plan["totalSeconds"], 1200);
    assert_eq!(
        plan["skipped"],
        json!([{"key":"done:1","reason":"服务器显示已领取"},{"activityId":"old","reason":"活动未开始或已结束"}])
    );
}

#[test]
fn plan_ready_tasks_have_zero_acceleration_but_keep_claim_details() {
    let plan = json!(build_plan(
        &[activity("a", 600, 2)],
        &mapping(&[("a", 1)]),
        None,
        NOW
    ));
    assert_eq!(plan["totalSeconds"], 0);
    assert_eq!(plan["groups"][0]["seconds"], 0);
    assert_eq!(plan["groups"][0]["tasks"][0]["seconds"], 600);
    assert_eq!(plan["groups"][0]["tasks"][0]["status"], 2);
    let mixed = json!(build_plan(
        &[activity("a", 1800, 2), activity("b", 300, 1)],
        &mapping(&[("a", 1), ("b", 1)]),
        None,
        NOW,
    ));
    assert_eq!(mixed["totalSeconds"], 300);
}

#[test]
fn plan_respects_selection_and_start_end_boundaries() {
    let mut future = activity("future", 600, 1);
    future["startTime"] = json!(NOW + 1);
    let mut ended = activity("ended", 600, 1);
    ended["endTime"] = json!(NOW);
    let mut over = activity("over", 600, 1);
    over["isOver"] = json!(true);
    let mut started = activity("started", 600, 1);
    started["startTime"] = json!(NOW);
    let activities = [future, ended, over, started];
    let mappings = mapping(&[("future", 1), ("ended", 2), ("over", 3), ("started", 4)]);
    let plan = json!(build_plan(&activities, &mappings, None, NOW));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 1);
    assert_eq!(plan["skipped"].as_array().unwrap().len(), 3);
    assert_eq!(
        json!(build_plan(&activities, &mappings, Some(&[]), NOW)),
        json!({"groups":[],"skipped":[],"totalSeconds":0})
    );
    let selected = ["started".to_owned()];
    let selected_plan = json!(build_plan(&activities, &mappings, Some(&selected), NOW));
    assert_eq!(selected_plan["totalSeconds"], 600);
    assert_eq!(selected_plan["skipped"], json!([]));
}

#[test]
fn plan_does_not_exclude_cache_errors_or_missing_dates() {
    let errored = json!({"id":"error","name":"错误缓存","tasks":[],"error":"读取失败"});
    let mut missing = activity("a", 600, 1);
    missing.as_object_mut().unwrap().remove("startTime");
    missing.as_object_mut().unwrap().remove("endTime");
    missing["error"] = json!("旧缓存");
    let plan = json!(build_plan(
        &[errored, missing],
        &mapping(&[("a", 1)]),
        None,
        NOW
    ));
    assert_eq!(plan["skipped"], json!([]));
    assert_eq!(plan["totalSeconds"], 600);
    assert!(plan["groups"][0]["tasks"][0].get("endTime").is_none());
    let mut explicit_null = activity("a", 600, 1);
    explicit_null["endTime"] = Value::Null;
    assert_eq!(
        json!(build_plan(
            &[explicit_null],
            &mapping(&[("a", 1)]),
            None,
            NOW
        ))["groups"],
        json!([])
    );
}

#[test]
fn plan_coerces_numeric_date_strings_like_js() {
    let mut a = activity("a", 600, 1);
    a["startTime"] = json!("1");
    a["endTime"] = json!((NOW + 1).to_string());
    assert_eq!(
        json!(build_plan(&[a.clone()], &mapping(&[("a", 1)]), None, NOW))["totalSeconds"],
        600
    );
    a["endTime"] = json!(NOW.to_string());
    assert_eq!(
        json!(build_plan(&[a.clone()], &mapping(&[("a", 1)]), None, NOW))["totalSeconds"],
        0
    );
    a["endTime"] = json!("invalid date");
    assert_eq!(
        json!(build_plan(&[a], &mapping(&[("a", 1)]), None, NOW))["totalSeconds"],
        600
    );
}

#[test]
fn plan_manual_mapping_and_nullish_duration_override() {
    let mut a = activity("a", 600, 1);
    a["tasks"][0]["supported"] = json!(false);
    let plan = json!(build_plan(
        &[a],
        &json!({"a:1":{"gameId":1,"seconds":90,"manual":true}}),
        None,
        NOW,
    ));
    assert_eq!(plan["totalSeconds"], 90);
    assert_eq!(plan["groups"][0]["tasks"][0]["manual"], true);
    let plan = json!(build_plan(
        &[activity("a", 600, 1)],
        &json!({"a:1":{"gameId":1,"seconds":null}}),
        None,
        NOW,
    ));
    assert_eq!(plan["totalSeconds"], 600);
}

#[test]
fn plan_rejects_invalid_duration_or_missing_mapping() {
    for seconds in [
        json!(0),
        json!(-1),
        json!(86401),
        json!("600"),
        json!(true),
        json!({}),
    ] {
        let plan = json!(build_plan(
            &[activity("a", 600, 1)],
            &json!({"a:1":{"gameId":1,"seconds":seconds}}),
            None,
            NOW,
        ));
        assert_eq!(plan["groups"], json!([]));
        assert_eq!(plan["skipped"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        json!(build_plan(&[activity("a", 600, 1)], &json!({}), None, NOW))["groups"],
        json!([])
    );
    let mut unsupported = activity("a", 600, 1);
    unsupported["tasks"][0]["supported"] = json!(false);
    unsupported["tasks"][0]["reason"] = json!("需要手动设置");
    let plan = json!(build_plan(&[unsupported], &mapping(&[("a", 1)]), None, NOW));
    assert_eq!(plan["skipped"][0]["reason"], "需要手动设置");
}

#[test]
fn typed_plans_skip_invalid_mappings_without_leaving_empty_groups() {
    for invalid in [
        json!({"gameId":true}),
        json!({"gameId":"42"}),
        json!({"gameId":42.0}),
        json!({"gameId":-42}),
        json!({"gameId":42,"gameName":{}}),
        json!({"gameId":42,"areaId":"1"}),
        json!({"gameId":42,"areaId":-1}),
    ] {
        let plan = build_plan(
            &[activity("bad", 300, 1), activity("good", 600, 1)],
            &json!({"bad:1":invalid,"good:1":{"gameId":42}}),
            None,
            NOW,
        );
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.groups[0].tasks.len(), 1);
        assert_eq!(plan.groups[0].tasks[0].activity_id, "good");
        assert_eq!(plan.total_seconds, serde_json::Number::from(600));
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].key.value().unwrap(), "bad:1");
    }
}

#[test]
fn typed_plans_validate_cached_task_fields_before_grouping() {
    for (field, value) in [
        ("id", json!(true)),
        ("id", json!(null)),
        ("id", json!({"id":1})),
        ("title", json!([])),
        ("status", json!("1")),
    ] {
        let mut invalid = activity("bad", 300, 1);
        invalid["tasks"][0][field] = value;
        let key = format!("bad:{}", value_id(&invalid["tasks"][0]["id"]));
        let plan = build_plan(
            &[invalid, activity("good", 600, 1)],
            &json!({key:{"gameId":42},"good:1":{"gameId":42}}),
            None,
            NOW,
        );
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.groups[0].tasks.len(), 1);
        assert_eq!(plan.groups[0].tasks[0].activity_id, "good");
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].reason, "任务格式无效，请刷新活动");
    }
}

#[test]
fn typed_cache_inputs_preserve_plan_null_missing_and_zero_fields() {
    let mut source = activity("a", 600, 1);
    source["name"] = Value::Null;
    source.as_object_mut().unwrap().remove("endTime");
    source["tasks"][0]["title"] = Value::Null;
    source["tasks"][0]["status"] = Value::Null;

    let plan = json!(build_plan(
        &[source],
        &json!({"a:1":{"gameId":42,"gameName":null,"areaId":0,"seconds":null,"manual":null}}),
        None,
        NOW,
    ));
    let planned = &plan["groups"][0]["tasks"][0];
    assert_eq!(planned["activityName"], Value::Null);
    assert_eq!(planned["title"], Value::Null);
    assert_eq!(planned["status"], Value::Null);
    assert!(planned.get("endTime").is_none());
    assert_eq!(plan["groups"][0]["gameName"], Value::Null);
    assert_eq!(plan["groups"][0]["areaId"], 0);
    assert_eq!(plan["totalSeconds"], 600);

    let null_area = json!(build_plan(
        &[activity("a", 600, 1)],
        &json!({"a:1":{"gameId":42,"areaId":null}}),
        None,
        NOW,
    ));
    assert_eq!(null_area["groups"][0]["areaId"], Value::Null);
}

#[test]
fn plan_mobile_tasks_stay_excluded_after_manual_mapping() {
    for field in ["title", "description", "subTitle"] {
        for mobile in ["手机端", "移动端", "安卓", "ios", "手游"] {
            for status in [1, 2, 3] {
                let mut a = activity("a", 600, status);
                a["tasks"][0][field] = json!(format!("加速游戏{mobile}10分钟"));
                let plan = json!(build_plan(
                    &[a],
                    &json!({"a:1":{"gameId":1,"manual":true,"seconds":600}}),
                    None,
                    NOW,
                ));
                assert_eq!(plan["groups"], json!([]));
                assert_eq!(plan["skipped"][0]["reason"], MOBILE_REASON);
            }
        }
    }
}

#[test]
fn plan_preserves_numeric_and_string_task_ids() {
    for task_id in [json!(42), json!(42.0), json!("42"), json!("0042")] {
        let mut a = activity("a", 600, 1);
        a["tasks"][0]["id"] = task_id.clone();
        let key = format!("a:{}", value_id(&task_id));
        let mappings = Value::Object([(key.clone(), json!({"gameId":1}))].into_iter().collect());
        let plan = json!(build_plan(&[a], &mappings, None, NOW));
        assert_eq!(plan["groups"][0]["tasks"][0]["taskId"], task_id);
        assert_eq!(plan["groups"][0]["tasks"][0]["key"], key);
    }
    assert_eq!(value_id(&json!(42.0)), "42");
    assert_eq!(value_id(&json!("0042")), "0042");
    assert_eq!(value_id(&json!(u64::MAX)), u64::MAX.to_string());
    assert_eq!(value_id(&json!(-0.0)), "0");
}

#[test]
fn plan_uses_earliest_deadline_and_stable_order_for_ties() {
    let mut a = activity("a", 600, 1);
    let mut b = activity("b", 600, 1);
    let mut c = activity("c", 300, 1);
    let mut d = activity("d", 600, 1);
    a["endTime"] = json!(NOW + 900);
    b["endTime"] = json!(NOW + 100);
    c["endTime"] = json!(NOW + 50);
    d["endTime"] = json!(NOW + 100);
    let plan = json!(build_plan(
        &[b, a, c, d],
        &mapping(&[("a", 1), ("b", 2), ("c", 1), ("d", 3)]),
        None,
        NOW,
    ));
    let ids: Vec<&str> = plan["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["1:auto", "2:auto", "3:auto"]);
    assert_eq!(plan["totalSeconds"], 1800);
}

#[test]
fn plan_merges_zero_and_missing_area_and_ignores_other_task_types() {
    let mut other = activity("other", 600, 1);
    other["tasks"][0]["type"] = json!(8);
    let plan = json!(build_plan(
        &[activity("a", 300, 1), activity("b", 600, 1), other],
        &json!({"a:1":{"gameId":1,"areaId":0},"b:1":{"gameId":1},"other:1":{"gameId":2}}),
        None,
        NOW,
    ));
    assert_eq!(plan["groups"].as_array().unwrap().len(), 1);
    assert_eq!(plan["totalSeconds"], 600);
    assert_eq!(plan["skipped"], json!([]));
}
