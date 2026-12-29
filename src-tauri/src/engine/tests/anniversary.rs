use super::*;

#[tokio::test]
async fn anniversary_uses_real_timer_claims_once_and_skips_completed_or_unselected_tasks() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 0);
    let mut page = anniversary_page();
    {
        let mut fixture = mock.data.lock().unwrap();
        let pages = &mut fixture.anniversary_pages;
        pages.push_back(page.clone());
        page["tasks"][0]["status"] = json!("DONE");
        page["winter"]["tasks"][0]["status"] = json!(2);
        pages.push_back(page.clone());
        page["winter"]["tasks"][0]["status"] = json!(3);
        pages.push_back(page.clone());
        page["winter"]["lotteryTicket"] = json!(2);
        pages.push_back(page.clone());
        page["tasks"][1]["status"] = json!("DONE");
        page["winter"]["lotteryTicket"] = json!(1);
        pages.push_back(page.clone());
        page["winter"]["lotteryTicket"] = json!(0);
        pages.extend([page.clone(), page]);
    }
    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let settings = Arc::get_mut(&mut engine).unwrap();
    settings.buffer = 0.0;
    settings.tick = Duration::from_millis(50);
    settings
        .app_settings
        .get_mut()
        .unwrap()
        .shutdown_after_completion = true;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    settings
        .port
        .store(port.local_addr().unwrap().port(), Ordering::SeqCst);
    for _ in 0..2 {
        engine
            .dispatch("anniversary-start", json!({"draw":true}))
            .await
            .unwrap();
        engine.worker.lock().await.take().unwrap().await.unwrap();
        assert!(engine.shutdown_commands.lock().unwrap().is_empty());
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["status"], "completed", "{run}");
        assert!(run["pending"].is_null() && run["ownedGameId"].is_null());
        assert_eq!(run["results"].as_array().unwrap().len(), 2);
        assert_eq!(run["results"][0]["prizeName"], "冬促测试奖品");
        assert!(
            run["durationHistory"][0]["accelerationSeconds"]
                .as_f64()
                .unwrap()
                >= 1.0
        );
    }
    assert_eq!(
        mock.events(),
        [
            "membership",
            "start",
            "anniversaryV2.winterSale.task.claim",
            "anniversaryV2.winterSale.task.claim",
            "stop",
            "anniversaryV2.winterSale.draw",
            "anniversaryV2.winterSale.draw",
            "membership",
            "membership",
            "membership"
        ]
    );
}

#[tokio::test]
async fn anniversary_waits_for_daily_acceleration_to_become_claimable() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 0);
    let mut progress = anniversary_page();
    {
        let mut fixture = mock.data.lock().unwrap();
        fixture.anniversary_pages.push_back(progress.clone());
        progress["tasks"][0]["status"] = json!("DONE");
        fixture.anniversary_pages.push_back(progress.clone());
        progress["winter"]["tasks"][0]["status"] = json!(2);
        fixture.anniversary_pages.push_back(progress.clone());
        progress["winter"]["tasks"][0]["status"] = json!(3);
        fixture.anniversary_pages.push_back(progress.clone());
        fixture.anniversary_pages.push_back(progress);
    }

    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let settings = Arc::get_mut(&mut engine).unwrap();
    settings.buffer = 0.0;
    settings.tick = Duration::from_millis(1);

    assert!(
        engine
            .run_worker(Queue::Anniversary(
                AnniversaryOptions::parse(json!({"draw":false})).unwrap()
            ))
            .await
    );
    assert!(mock.data.lock().unwrap().successful_winter_claims == 1);
    assert!(mock
        .data
        .lock()
        .unwrap()
        .claims_while_active
        .iter()
        .all(|active| *active));
    assert!(engine.snapshot().await["run"]["pending"].is_null());
}

#[tokio::test]
async fn daily_acceleration_uses_a_mapped_pc_game_when_winter_free_game_is_done() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;

    let (game, access) = engine
        .daily_acceleration_group(300.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(game.game_id, 42);
    assert_eq!(game.platform_id.value(), Some(&crate::domain::PC_PLATFORM));
    assert!(matches!(access, AccessKind::Member));

    let (group, tasks) =
        Engine::anniversary_acceleration_group(game, "winterDailyAcceleration", "每日加速", 300.0);
    assert_eq!(group.anniversary.value(), Some(&true));
    assert_eq!(group.seconds.as_f64(), Some(300.0));
    assert_eq!(tasks[0].task_id.as_str(), Some("winterDailyAcceleration"));
}

#[tokio::test]
async fn anniversary_starts_a_mapped_game_for_daily_acceleration_without_a_winter_free_game() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    let mut progress = anniversary_page();
    progress["tasks"][0]["status"] = json!("DONE");
    progress["winterGame"] = Value::Null;
    {
        let mut fixture = mock.data.lock().unwrap();
        fixture.anniversary_pages.push_back(progress.clone());
        progress["winter"]["tasks"][0]["status"] = json!(2);
        fixture.anniversary_pages.push_back(progress.clone());
        progress["winter"]["tasks"][0]["status"] = json!(3);
        fixture.anniversary_pages.push_back(progress);
    }
    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    Arc::get_mut(&mut engine).unwrap().tick = Duration::from_millis(1);
    let worker = tokio::spawn({
        let engine = engine.clone();
        async move {
            engine
                .run_worker(Queue::Anniversary(
                    AnniversaryOptions::parse(json!({"draw":false})).unwrap(),
                ))
                .await
        }
    });

    tokio::time::timeout(Duration::from_secs(3), async {
        while mock.data.lock().unwrap().claims.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        mock.data.lock().unwrap().starts,
        [(42, None, crate::domain::PC_PLATFORM)]
    );
    assert_eq!(mock.data.lock().unwrap().claims_while_active, [true]);
    assert!(mock.events().iter().any(|event| event == "start"));
    engine.cancelled.store(true, Ordering::SeqCst);
    engine.wake.notify_one();
    assert!(!worker.await.unwrap());
    assert!(mock.events().iter().any(|event| event == "stop"));
}

#[tokio::test]
async fn daily_acceleration_claim_is_attempted_while_running_and_stops_when_accepted() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    let mut progress = anniversary_page();
    progress["tasks"][0]["status"] = json!("DONE");
    progress["winterGame"] = Value::Null;
    let mut claimed = progress.clone();
    claimed["winter"]["tasks"][0]["status"] = json!(3);
    {
        let mut fixture = mock.data.lock().unwrap();
        fixture.allow_daily_claim_before_ready = true;
        fixture
            .anniversary_pages
            .extend([progress.clone(), claimed.clone(), claimed]);
    }

    let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    Arc::get_mut(&mut engine).unwrap().tick = Duration::from_millis(25);
    let completed = tokio::time::timeout(
        Duration::from_secs(2),
        engine.run_worker(Queue::Anniversary(
            AnniversaryOptions::parse(json!({"draw":false})).unwrap(),
        )),
    )
    .await
    .unwrap();

    assert!(completed);
    assert_eq!(mock.data.lock().unwrap().claims_while_active, [true]);
    assert_eq!(mock.data.lock().unwrap().successful_winter_claims, 1);
    let events = mock.events();
    let started = events.iter().position(|event| event == "start").unwrap();
    let claimed = events
        .iter()
        .position(|event| event == "anniversaryV2.winterSale.task.claim")
        .unwrap();
    let stopped = events.iter().position(|event| event == "stop").unwrap();
    assert!(started < claimed && claimed < stopped);
    assert!(engine.snapshot().await["run"]["pending"].is_null());
}

#[tokio::test]
async fn failed_acceleration_does_not_retry_a_rejected_daily_claim() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(1, 0);
    mock.data.lock().unwrap().active = true;
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let mut progress = serde_json::from_value(anniversary_page()).unwrap();
    let (finished, done) = tokio::sync::oneshot::channel();
    let stop = Notify::new();
    let fail = async {
        while mock.data.lock().unwrap().claims.is_empty() {
            tokio::task::yield_now().await;
        }
        finished.send(false).unwrap();
    };
    let (result, ()) = tokio::join!(
        engine.monitor_daily_acceleration_claim(&mut progress, done, &stop, false),
        fail
    );
    result.unwrap();
    assert_eq!(mock.data.lock().unwrap().claims_while_active, [true]);
}

#[tokio::test]
async fn anniversary_uses_all_tickets_after_daily_task_is_done_unless_unselected() {
    for (draw, tickets) in [(true, 3), (false, 3), (true, 0)] {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(3, 0);
        let mut page = anniversary_page();
        page["tasks"][0]["status"] = json!("DONE");
        page["tasks"][1]["status"] = json!("DONE");
        page["winter"]["tasks"][0]["status"] = json!(3);
        page["winter"]["lotteryTicket"] = json!(tickets);
        {
            let mut data = mock.data.lock().unwrap();
            data.anniversary_pages.push_back(page.clone());
            for remaining in (0..tickets).rev() {
                page["winter"]["lotteryTicket"] = json!(remaining);
                data.anniversary_pages.push_back(page.clone());
            }
        }
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let options = AnniversaryOptions::parse(json!({"draw":draw})).unwrap();
        assert!(engine.run_worker(Queue::Anniversary(options)).await);
        let run = &engine.snapshot().await["run"];
        let results = run["results"].as_array().unwrap();
        assert_eq!(results.len(), if draw { tickets as usize } else { 0 });
        assert!(run["pending"].is_null());
        for (index, result) in results.iter().enumerate() {
            assert_eq!(result["beforeTickets"], tickets - index as u64);
            assert_eq!(result["prizeName"], "冬促测试奖品");
        }
        assert_eq!(
            mock.events()
                .iter()
                .filter(|event| *event == "anniversaryV2.winterSale.draw")
                .count(),
            results.len()
        );
    }
}

#[tokio::test]
async fn anniversary_stops_drawing_when_ticket_decrease_is_unconfirmed() {
    for failure in ["unchanged", "refresh", "timeout"] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 0);
        let mut page = anniversary_page();
        page["tasks"][0]["status"] = json!("DONE");
        page["tasks"][1]["status"] = json!("DONE");
        page["winter"]["tasks"][0]["status"] = json!(3);
        page["winter"]["lotteryTicket"] = json!(3);
        {
            let mut data = mock.data.lock().unwrap();
            data.anniversary_pages.push_back(page.clone());
            if failure == "unchanged" {
                data.anniversary_pages.push_back(page);
            }
            if failure == "timeout" {
                data.claim_error = Some(ApiError::unknown("模拟超时"));
            }
        }
        let engine = fixture(&mock, storage.clone()).await;
        let options = AnniversaryOptions::parse(json!({"draw":true})).unwrap();
        assert!(!engine.run_worker(Queue::Anniversary(options)).await);
        let run = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(run["pending"]["beforeTickets"], 3);
        assert_eq!(run["pending"]["taskId"], "winterSaleBuy");
        assert_eq!(
            run["results"].as_array().unwrap().len(),
            usize::from(failure != "timeout")
        );
        if failure != "timeout" {
            assert_eq!(run["results"][0]["prizeName"], "冬促测试奖品");
            assert_eq!(run["durationHistory"][0]["membershipSeconds"], 0);
        }
        let restored = fixture(&mock, storage).await;
        assert!(restored
            .dispatch("anniversary-start", json!({"draw":true}))
            .await
            .is_err());
        restored
            .dispatch("reconcile", json!({"confirmed":true}))
            .await
            .unwrap();
        let reconciled = restored.snapshot().await;
        assert_eq!(reconciled["run"]["results"], run["results"]);
        assert_eq!(reconciled["run"]["durationHistory"], run["durationHistory"]);
        assert!(reconciled["run"]["pending"].is_null());
        assert_eq!(
            mock.events(),
            if failure == "timeout" {
                vec!["membership", "anniversaryV2.winterSale.draw"]
            } else {
                vec!["membership", "anniversaryV2.winterSale.draw", "membership"]
            }
        );
    }
}

#[tokio::test]
async fn anniversary_ticket_timeout_preserves_the_original_id_and_blocks_resubmission() {
    for task_id in [json!(7), json!("007")] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 0);
        let mut page = anniversary_page();
        page["winter"]["tasks"][0]["taskId"] = task_id.clone();
        page["winter"]["tasks"][0]["type"] = json!(12);
        {
            let mut data = mock.data.lock().unwrap();
            data.anniversary_pages.push_back(page);
            data.claim_error = Some(ApiError::unknown("模拟超时"));
        }
        let engine = fixture(&mock, storage.clone()).await;
        assert!(
            !engine
                .run_worker(Queue::Anniversary(
                    AnniversaryOptions::parse(json!({"draw":false})).unwrap()
                ))
                .await
        );
        let pending = storage.read("run.json", Value::Null).await.unwrap()["pending"].clone();
        assert_eq!(pending["kind"], "anniversary");
        assert_eq!(pending["activityId"], "anniversary");
        assert_eq!(pending["taskId"], task_id);
        assert_eq!(pending["taskName"], "每日加速");
        assert_eq!(
            mock.data.lock().unwrap().claims,
            [("anniversary".to_owned(), task_id)]
        );
        let restored = fixture(&mock, storage).await;
        assert_eq!(restored.snapshot().await["run"]["pending"], pending);
        assert!(restored
            .dispatch("anniversary-start", json!({"draw":false}))
            .await
            .unwrap_err()
            .contains("待核对"));
        assert_eq!(
            mock.events(),
            ["membership", "anniversaryV2.winterSale.task.claim"]
        );
    }
}

#[tokio::test]
async fn anniversary_can_sign_in_and_draw_when_no_winter_game_is_available() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 0);
    let mut page = anniversary_page();
    page["winterGame"] = Value::Null;
    page["winter"]["tasks"][0]["type"] = json!(12);
    page["winter"]["lotteryTicket"] = json!(0);
    {
        let mut data = mock.data.lock().unwrap();
        data.anniversary_pages.push_back(page.clone());
        page["winter"]["tasks"][0]["status"] = json!(3);
        page["winter"]["lotteryTicket"] = json!(1);
        data.anniversary_pages.push_back(page.clone());
        page["tasks"][1]["status"] = json!("DONE");
        page["winter"]["lotteryTicket"] = json!(0);
        data.anniversary_pages.push_back(page);
    }
    let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
    let options = AnniversaryOptions::parse(json!({"draw":true})).unwrap();
    assert!(!engine.run_worker(Queue::Anniversary(options)).await);
    let run = &engine.snapshot().await["run"];
    assert!(run["message"].as_str().unwrap().contains("暂无可用"));
    assert!(run["pending"].is_null());
    assert_eq!(
        mock.events(),
        [
            "membership",
            "anniversaryV2.winterSale.task.claim",
            "anniversaryV2.winterSale.draw",
            "membership"
        ]
    );
}

#[tokio::test]
async fn anniversary_records_only_confirmed_prize_names_without_private_content() {
    let root = tempfile::tempdir().unwrap();
    let mock = Mock::new(3, 0);
    let mut page = anniversary_page();
    page["tasks"][0]["status"] = json!("DONE");
    page["winter"]["tasks"][0]["status"] = json!(3);
    page["tasks"][2]["status"] = json!("TODO");
    page["tasks"].as_array_mut().unwrap().push(
        json!({"taskCode":"yearReview","name":"年度回忆","contributionDays":3,"status":"TODO"}),
    );
    {
        let mut data = mock.data.lock().unwrap();
        data.anniversary_pages.push_back(page.clone());
        for i in [2, 6, 3] {
            page["tasks"][i]["status"] = json!("DONE");
            data.anniversary_pages.push_back(page.clone());
        }
    }
    let storage = Storage::new(root.path().to_owned()).unwrap();
    let engine = fixture(&mock, storage.clone()).await;
    let options = AnniversaryOptions::parse(json!({"voice":"私人心声","draw":false})).unwrap();
    assert!(engine.run_worker(Queue::Anniversary(options)).await);
    let run = storage.read("run.json", Value::Null).await.unwrap();
    let names: Vec<_> = run["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(prize_name)
        .collect();
    assert_eq!(names, ["纪念奖章", "专属铭牌样本", "全平台会员6小时"]);
    assert!(!run.to_string().contains("私人"));
    let events = String::from_utf8(storage.read_events().await.unwrap()).unwrap();
    assert!(!events.contains("私人"));
    assert!(run["pending"].is_null());
}

#[tokio::test]
async fn unconfirmed_voice_never_persists_text_or_repeats_on_restart() {
    for timeout in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 0);
        mock.data
            .lock()
            .unwrap()
            .anniversary_pages
            .push_back(anniversary_page());
        if timeout {
            mock.data.lock().unwrap().claim_error = Some(ApiError::unknown("模拟超时"));
        }
        let engine = fixture(&mock, storage.clone()).await;
        let options =
            AnniversaryOptions::parse(json!({"voice":"仅本次提交的文字","draw":false})).unwrap();
        assert!(!engine.run_worker(Queue::Anniversary(options)).await);
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["pending"]["kind"], "anniversary");
        assert_eq!(saved["pending"]["taskId"], "anniversaryVoice");
        assert!(saved["results"].as_array().unwrap().is_empty());
        assert!(!saved.to_string().contains("仅本次提交的文字"));
        let restored = fixture(&mock, storage).await;
        assert!(restored
            .dispatch("anniversary-start", json!({"draw":false}))
            .await
            .is_err());
        assert_eq!(mock.events(), ["membership", "voice.submit"]);
    }
}
