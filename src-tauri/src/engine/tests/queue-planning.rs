use super::*;

#[tokio::test]
async fn automatically_imports_legacy_logs_only_when_trend_history_is_empty() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = Mock::new(1, 0);
    std::fs::write(root.path().join("events.jsonl"), b"{\"message\":\"\xe4").unwrap();
    Engine::new(Box::new(MockService(mock.clone())), storage.clone(), 0)
        .await
        .unwrap();
    assert_eq!(
        storage.read("run.json", Value::Null).await.unwrap()["rewardHistoryReconciled"],
        true
    );
    storage
        .write(
            "run.json",
            &json!({"results":[{
                "time":1_767_000_000_000_i64,
                "prizeName":"全平台会员3小时"
            }]}),
        )
        .await
        .unwrap();
    let engine = Engine::new(Box::new(MockService(mock.clone())), storage.clone(), 0)
        .await
        .unwrap();
    assert_eq!(
        engine.snapshot().await["run"]["durationHistory"],
        json!([{
            "time":1_767_000_000_000_i64,
            "membershipSeconds":10_800,
            "accelerationSeconds":null
        }])
    );

    storage
        .log(&json!({
            "time":1_767_000_000_100_i64,
            "message":"活动完成！你本次运行共获得 4 小时会员时长"
        }))
        .await
        .unwrap();
    let restored = Engine::new(Box::new(MockService(mock)), storage, 0)
        .await
        .unwrap();
    assert_eq!(
        restored.snapshot().await["run"]["durationHistory"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn expired_membership_prioritizes_free_games_and_resumes_only_after_verified_renewal() {
    for renewal in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(1, 0);
        let now = now_ms();
        {
            let mut data = mock.data.lock().unwrap();
            data.membership = json!({"expiresAt":now - 10_000});
            data.renew_on_draw = renewal.then_some(now + 86_400_000);
            data.activity["tasks"] = json!([
                {"id":1,"type":7,"status":1,"title":"会员任务","supported":true,"seconds":1},
                {"id":2,"type":7,"status":1,"title":"免费目录任务","supported":true,"seconds":1},
                {"id":3,"type":7,"status":1,"title":"限免任务","supported":true,"seconds":1},
                {"id":4,"type":7,"status":1,"title":"限免已过期任务","supported":true,"seconds":1}
            ]);
            data.mappings = json!({
                "a:1":{"gameId":41,"gameName":"会员游戏"},
                "a:2":{"gameId":42,"gameName":"目录游戏"},
                "a:3":{"gameId":43,"gameName":"限免游戏"},
                "a:4":{"gameId":44,"gameName":"限免已过期游戏"}
            });
            data.catalog.extend([42, 44]);
            data.free_access.insert(
                43,
                FreeAccess::Limited {
                    start: now - 10_000,
                    end: now + 60_000,
                },
            );
            data.free_access.insert(
                44,
                FreeAccess::Limited {
                    start: now - 10_000,
                    end: now - 1,
                },
            );
            if !renewal {
                data.activity["tasks"].as_array_mut().unwrap().push(json!({
                    "id":5,"type":7,"status":1,"title":"限免即将结束","supported":true,"seconds":600
                }));
                data.mappings["a:5"] = json!({"gameId":45,"gameName":"限免余量不足游戏"});
                data.free_access.insert(
                    45,
                    FreeAccess::Limited {
                        start: now - 10_000,
                        end: now + 180_000,
                    },
                );
            }
        }
        let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let test_engine = Arc::get_mut(&mut engine).unwrap();
        test_engine.tick = Duration::from_millis(10);
        test_engine.buffer = 0.0;
        let completed = tokio::time::timeout(
            Duration::from_secs(10),
            engine.run_worker(Queue::Activities(vec!["a".into()])),
        )
        .await
        .unwrap();
        assert_eq!(completed, renewal);
        let snapshot = engine.snapshot().await;
        let run = &snapshot["run"];
        assert_eq!(run["status"], "completed", "{run}");
        let data = mock.data.lock().unwrap();
        let started: Vec<_> = data.starts.iter().map(|(id, _, _)| *id).collect();
        if renewal {
            assert_eq!(started, vec![43, 41, 42, 44]);
            assert_eq!(snapshot["membership"]["expiresAt"], now + 86_400_000);
            assert!(run["logs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["message"]
                    .as_str()
                    .unwrap()
                    .contains("新的有效会员时长")));
        } else {
            assert_eq!(started, vec![43, 42]);
            assert!(run["message"].as_str().unwrap().contains("3 组"));
            assert!(run["logs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["message"]
                    .as_str()
                    .unwrap()
                    .contains("限免剩余时间不足")));
        }
        let lottery = data
            .events
            .iter()
            .position(|event| event == "draw")
            .unwrap();
        let membership = data
            .events
            .iter()
            .rposition(|event| event == "membership")
            .unwrap();
        assert!(lottery < membership);
    }
}

#[tokio::test]
async fn click_rewards_are_opt_in_and_only_collected_while_accelerating() {
    for (status, enabled) in [(1, false), (1, true), (2, true)] {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(status, 0);
        mock.data.lock().unwrap().activity = crate::domain::simplify_activity(
            &json!({"activeLink":crate::domain::public_url("a")}),
            &json!({"tasks":[
                {"taskId":1,"type":7,"status":status,"title":"加速《测试游戏》1秒"},
                {"taskId":"002","type":9,"status":1,"title":"点击浏览详情页","awardNum":1},
                {"taskId":3,"type":9,"status":3,"awardNum":1},
                {"taskId":4,"type":9,"status":1,"awardNum":0},
                {"taskId":5,"type":12,"status":1,"title":"点击查看活动"},
                {"taskId":6,"type":8,"status":1,"awardNum":1},
                {"type":9,"status":1,"awardNum":1}
            ]}),
            &json!({}),
        )
        .unwrap();
        let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let test_engine = Arc::get_mut(&mut engine).unwrap();
        test_engine.tick = Duration::from_millis(50);
        test_engine.buffer = 0.0;
        mock.hold_claim
            .store(enabled && status == 1, Ordering::SeqCst);
        engine
            .app_settings
            .lock()
            .unwrap()
            .shutdown_after_completion = true;
        engine
            .dispatch("start", json!({"ids":["a"],"autoClickTasks":enabled}))
            .await
            .unwrap();
        if enabled && status == 1 {
            tokio::time::timeout(Duration::from_secs(3), mock.claim_entered.notified())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while engine.snapshot().await["run"]["elapsed"].as_f64().unwrap() < 0.1 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(engine.snapshot().await["run"]["pending"]["taskId"], "002");
            mock.hold_claim.store(false, Ordering::SeqCst);
            mock.claim_release.notify_one();
        }
        let worker = engine.worker.lock().await.take().unwrap();
        tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .unwrap()
            .unwrap();
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["status"], "completed", "{run}");
        assert!(run["pending"].is_null());
        assert_eq!(
            engine.shutdown_commands.lock().unwrap().len(),
            usize::from(status == 1)
        );
        let data = mock.data.lock().unwrap();
        let events: Vec<_> = data
            .events
            .iter()
            .map(String::as_str)
            .filter(|event| matches!(*event, "start" | "claim" | "draw" | "stop"))
            .collect();
        if enabled && status == 1 {
            assert_eq!(events, ["start", "claim", "draw", "claim", "draw", "stop"]);
            assert_eq!(
                data.claims,
                [("a".into(), json!("002")), ("a".into(), json!(1))]
            );
            assert_eq!(run["results"].as_array().unwrap().len(), 2);
            continue;
        }
        assert_eq!(data.claims, [("a".into(), json!(1))]);
        assert_eq!(run["results"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn available_lottery_can_renew_membership_before_any_game_starts() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 1);
    {
        let mut data = mock.data.lock().unwrap();
        data.membership = json!({"expiresAt":null});
        data.renew_on_draw = Some(now_ms() + 86_400_000);
    }
    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let test_engine = Arc::get_mut(&mut engine).unwrap();
    test_engine.tick = Duration::from_millis(10);
    test_engine.buffer = 0.0;
    execute(&engine).await;
    let events = mock.events();
    let first = |event| events.iter().position(|item| item == event).unwrap();
    assert!(first("membership") < first("draw"));
    assert!(events[first("draw") + 1..first("start")]
        .iter()
        .any(|e| e == "membership"));
    assert_eq!(engine.snapshot().await["run"]["status"], "completed");
}

fn warframe_mock(pc_status: i64, mobile_status: i64) -> Arc<Mock> {
    let task = |id: Value, title: &str, status: i64| {
        let mut task = json!({
            "id":id,"type":7,"status":status,"title":title,"finishCount":0
        });
        let requirement = crate::domain::task_requirement(&task);
        task.as_object_mut()
            .unwrap()
            .extend(requirement.as_object().unwrap().clone());
        task
    };
    let mock = Mock::new(pc_status, 0);
    {
        let mut data = mock.data.lock().unwrap();
        // 保留两端原始编号，PC 领取不能改变移动奖励记录。
        data.activity["tasks"] = json!([
            task(json!(101), "加速《Warframe》PC端达到1秒", pc_status),
            task(
                json!("mobile-202"),
                "加速《星际战甲》移动端达到2秒",
                mobile_status
            )
        ]);
        data.mappings = json!({
            "a:101":{"gameId":42,"areaId":9,"gameName":"Warframe","platformId":6},
            "a:mobile-202":{"gameId":42,"areaId":9,"gameName":"Warframe","platformId":6,"manual":true,"seconds":2}
        });
    }
    mock
}

#[tokio::test]
async fn warframe_pc_accelerates_and_claims_without_timing_the_legacy_mobile_task() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = warframe_mock(1, 1);
    {
        let mut data = mock.data.lock().unwrap();
        data.activity["tasks"][1]["supported"] = json!(true);
        data.activity["tasks"][1]["sharedAcceleration"] = json!("warframe-pc");
        data.activity["tasks"][1]["seconds"] = json!(2);
    }
    let mut engine = fixture(&mock, storage.clone()).await;
    // accelerate 用局部 elapsed 和 std::time::Instant，run.elapsed 不能快进。
    // 仅缩短测试实例的采样间隔/缓冲，保留 PC 的真实 1 秒合法阈值。
    let test_engine = Arc::get_mut(&mut engine).unwrap();
    test_engine.tick = Duration::from_millis(5);
    test_engine.buffer = 0.0;
    let plan = engine.snapshot().await["plan"].clone();
    let groups = plan["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["platformId"], 6);
    assert_eq!(groups[0]["seconds"], 1);
    assert_eq!(groups[0]["tasks"][0]["taskId"], 101);
    assert_eq!(groups[0]["tasks"][0]["seconds"], 1);
    assert_eq!(groups[0]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(plan["skipped"][0]["key"], "a:mobile-202");
    assert_eq!(plan["totalSeconds"], 1);

    tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_worker(Queue::Activities(vec!["a".to_owned()])),
    )
    .await
    .unwrap();
    let snapshot = engine.snapshot().await;
    assert_eq!(snapshot["run"]["status"], "completed");
    assert!(snapshot["run"]["elapsed"].as_f64().unwrap() >= 1.0);
    assert!(snapshot["run"]["pending"].is_null());
    assert!(snapshot["run"]["ownedGameId"].is_null());
    assert_eq!(snapshot["run"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 3);
    assert_eq!(snapshot["activities"][0]["tasks"][1]["status"], 1);
    assert_eq!(snapshot["activities"][0]["tasks"][1]["finishCount"], 0);
    assert_eq!(snapshot["activities"][0]["tickets"], 0);
    assert_eq!(
        storage.read("run.json", Value::Null).await.unwrap()["pending"],
        Value::Null
    );
    let data = mock.data.lock().unwrap();
    assert_eq!(data.starts, vec![(42, Some(9), 6)]);
    assert_eq!(data.claims, vec![("a".to_owned(), json!(101))]);
    assert!(!data.active);
    assert_eq!(
        data.events
            .iter()
            .filter(|event| matches!(event.as_str(), "start" | "claim" | "draw" | "stop"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["start", "claim", "draw", "stop"]
    );
}

#[tokio::test]
async fn warframe_ready_mobile_reward_is_not_claimed_when_pc_is_already_claimed() {
    let root = tempfile::tempdir().unwrap();
    let mock = warframe_mock(3, 2);
    {
        let mut data = mock.data.lock().unwrap();
        data.activity["tasks"][1]["supported"] = json!(true);
        data.activity["tasks"][1]["sharedAcceleration"] = json!("warframe-pc");
    }
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    execute(&engine).await;
    let snapshot = engine.snapshot().await;
    assert_eq!(snapshot["run"]["status"], "error");
    assert_eq!(
        snapshot["run"]["message"],
        "所选活动没有可运行任务或可用抽奖次数"
    );
    assert!(snapshot["run"]["pending"].is_null());
    assert_eq!(snapshot["run"]["results"], json!([]));
    assert_eq!(snapshot["plan"]["groups"], json!([]));
    assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 3);
    assert_eq!(snapshot["activities"][0]["tasks"][1]["status"], 2);
    let data = mock.data.lock().unwrap();
    assert!(data.starts.is_empty());
    assert!(data.claims.is_empty());
    assert!(!data.events.iter().any(|event| event == "draw"));
    assert!(!data.events.iter().any(|event| event == "stop"));
}

#[tokio::test]
async fn warframe_ready_pc_reward_is_claimed_while_ready_mobile_reward_is_untouched() {
    let root = tempfile::tempdir().unwrap();
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let mock = warframe_mock(2, 2);
    {
        let mut data = mock.data.lock().unwrap();
        data.activity["tasks"][1]["supported"] = json!(true);
        data.activity["tasks"][1]["sharedAcceleration"] = json!("warframe-pc");
    }
    let engine = fixture(&mock, storage.clone()).await;
    execute(&engine).await;
    let snapshot = engine.snapshot().await;
    assert_eq!(snapshot["run"]["status"], "completed");
    assert!(snapshot["run"]["pending"].is_null());
    assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 3);
    assert_eq!(snapshot["activities"][0]["tasks"][1]["status"], 2);
    assert_eq!(snapshot["run"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        storage.read("run.json", Value::Null).await.unwrap()["pending"],
        Value::Null
    );
    let data = mock.data.lock().unwrap();
    assert_eq!(data.claims, vec![("a".to_owned(), json!(101))]);
    assert!(data.starts.is_empty());
    assert_eq!(
        data.events.iter().filter(|event| *event == "draw").count(),
        1
    );
}

#[tokio::test]
async fn ready_tasks_ignore_legacy_sharing_marker_for_every_game_name() {
    for name in ["Warframe", "其他游戏"] {
        for marked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mock = Mock::new(2, 0);
            {
                let mut data = mock.data.lock().unwrap();
                data.activity["tasks"][0]["title"] = json!(format!("加速《{name}》PC端10分钟"));
                if marked {
                    data.activity["tasks"][0]["sharedAcceleration"] = json!("warframe-pc");
                }
            }
            let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
            assert_eq!(engine.snapshot().await["plan"]["totalSeconds"], 0);
            execute(&engine).await;
            let snapshot = engine.snapshot().await;
            assert_eq!(snapshot["run"]["status"], "completed");
            assert!(snapshot["run"]["pending"].is_null());
            assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 3);
            assert_eq!(snapshot["run"]["results"].as_array().unwrap().len(), 1);
            let data = mock.data.lock().unwrap();
            assert!(data.starts.is_empty());
            assert_eq!(data.claims, vec![("a".to_owned(), json!(1))]);
        }
    }
}

#[tokio::test]
async fn stale_groups_and_direct_collection_reject_mobile_tasks_in_every_state() {
    for status in [1, 2, 3] {
        for cached_reason_only in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mock = warframe_mock(3, status);
            {
                let mut data = mock.data.lock().unwrap();
                data.activity["tasks"][1]["supported"] = json!(true);
                if cached_reason_only {
                    data.activity["tasks"][1]["title"] = json!("旧奖励");
                }
            }
            let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
            // 旧计划没有说明，执行时必须以最新任务要求再次排除。
            let task: PlannedTask = serde_json::from_value(json!({"key":"a:mobile-202", "activityId":"a","taskId":"mobile-202","title":"旧队列任务",
                    "seconds":2,"status":status,"manual":true})).unwrap();
            let group: TaskGroup = serde_json::from_value(
                    json!({"id":"legacy","seconds":2,"gameId":42,"gameName":"Warframe","platformId":6,"tasks":[task]})).unwrap();
            let (pending, verified) = engine.prepare_group(&group).await.unwrap();
            assert!(pending.is_empty());
            assert!(!verified);
            assert_eq!(
                engine.collect(&task).await.unwrap_err(),
                "这是手机端加速任务，PC 客户端不计入"
            );
            let snapshot = engine.snapshot().await;
            assert_eq!(snapshot["run"]["elapsed"].as_f64(), Some(0.0));
            assert!(snapshot["run"]["pending"].is_null());
            assert!(snapshot["run"]["ownedGameId"].is_null());
            assert_eq!(snapshot["activities"][0]["tasks"][1]["status"], status);
            let data = mock.data.lock().unwrap();
            assert!(data.starts.is_empty());
            assert!(data.claims.is_empty());
            assert!(!data.events.iter().any(|event| event == "draw"));
        }
    }
}
