use super::*;

struct Fixture {
    activity: Value,
    anniversary_pages: VecDeque<Value>,
    mappings: Value,
    membership: Value,
    renew_on_draw: Option<i64>,
    catalog: HashSet<i64>,
    free_access: HashMap<i64, FreeAccess>,
    events: Vec<String>,
    starts: Vec<(i64, Option<i64>, i64)>,
    claims: Vec<(String, Value)>,
    claims_while_active: Vec<bool>,
    successful_winter_claims: usize,
    winter_task_kind: Option<i64>,
    winter_task_status: Option<i64>,
    allow_daily_claim_before_ready: bool,
    acceleration: Value,
    claim_error: Option<ApiError>,
    claim_error_task: Option<Value>,
    draw_error: Option<ApiError>,
    prize_detail: Option<Result<Value, String>>,
    refresh_after_claim_fails: bool,
    unchanged_tickets: bool,
    stop_failures: usize,
    active: bool,
    authenticated: bool,
}

struct Mock {
    data: StdMutex<Fixture>,
    hold_claim: AtomicBool,
    panic_on_claim: AtomicBool,
    claim_entered: Notify,
    claim_release: Notify,
    switched_game: Notify,
    hold_action: AtomicBool,
    action_entered: Notify,
    action_release: Notify,
}

impl Mock {
    fn new(status: i64, tickets: u64) -> Arc<Self> {
        Arc::new(Self {
            data: StdMutex::new(Fixture {
                anniversary_pages: VecDeque::new(),
                activity: json!({"id":"a","name":"测试活动","tickets":tickets,"tasks":[
                    {"id":1,"type":7,"status":status,"title":"测试任务","supported":true,"seconds":1,"finishCount":0}
                ]}),
                mappings: json!({"a:1":{"gameId":42,"gameName":"测试游戏"}}),
                membership: json!({"expiresAt":now_ms() + 86_400_000}),
                renew_on_draw: None,
                catalog: HashSet::new(),
                free_access: HashMap::new(),
                events: Vec::new(),
                starts: Vec::new(),
                claims: Vec::new(),
                claims_while_active: Vec::new(),
                successful_winter_claims: 0,
                winter_task_kind: None,
                winter_task_status: None,
                allow_daily_claim_before_ready: false,
                acceleration: json!({"gameId":42,"gameName":"测试游戏"}),
                claim_error: None,
                claim_error_task: None,
                draw_error: None,
                prize_detail: None,
                refresh_after_claim_fails: false,
                unchanged_tickets: false,
                stop_failures: 0,
                active: false,
                authenticated: false,
            }),
            hold_claim: AtomicBool::new(false),
            panic_on_claim: AtomicBool::new(false),
            claim_entered: Notify::new(),
            claim_release: Notify::new(),
            switched_game: Notify::new(),
            hold_action: AtomicBool::new(false),
            action_entered: Notify::new(),
            action_release: Notify::new(),
        })
    }
    fn events(&self) -> Vec<String> {
        self.data.lock().unwrap().events.clone()
    }
}

// 纯内存 Service：不创建调试连接，不调用真实领奖接口。
struct MockService(Arc<Mock>);
#[async_trait]
impl AccelerationMonitor for Mock {
    async fn read(&self) -> Result<Value, String> {
        let data = self.data.lock().unwrap();
        let mut status = data.acceleration.clone();
        status["active"] = json!(data.active);
        if status["gameId"] == 43 {
            self.switched_game.notify_one();
        }
        Ok(status)
    }
}
#[async_trait]
impl Service for MockService {
    fn snapshot(&self) -> Value {
        let data = self.0.data.lock().unwrap();
        json!({"activities":[data.activity],"mappings":data.mappings,"membership":data.membership,
                "authenticated":data.authenticated,"connection":{"connected":data.authenticated,"loggedIn":data.authenticated}})
    }
    async fn action(&mut self, _action: &str, _payload: &Value) -> Result<Value, String> {
        self.0
            .data
            .lock()
            .unwrap()
            .events
            .push("action-start".to_owned());
        self.0.action_entered.notify_one();
        if self.0.hold_action.load(Ordering::SeqCst) {
            self.0.action_release.notified().await;
        }
        self.0
            .data
            .lock()
            .unwrap()
            .events
            .push("action-end".to_owned());
        Ok(json!({"ok":true}))
    }
    async fn connect_session(&mut self, _id: &str) -> Result<(), String> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("connect".to_owned());
        data.authenticated = true;
        Ok(())
    }
    async fn refresh(&mut self, _id: &str) -> Result<Value, String> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("refresh".to_owned());
        if data.refresh_after_claim_fails && data.events.iter().any(|e| e == "claim") {
            return Err("模拟领取后刷新失败".to_owned());
        }
        Ok(data.activity.clone())
    }
    async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String> {
        let mut data = self.0.data.lock().unwrap();
        let page = data
            .anniversary_pages
            .pop_front()
            .ok_or("模拟周年庆刷新失败")?;
        data.winter_task_kind = page["winter"]["tasks"][0]["type"].as_i64();
        data.winter_task_status = page["winter"]["tasks"][0]["status"].as_i64();
        Ok(serde_json::from_value(page).unwrap())
    }
    async fn refresh_winter_sale(&mut self) -> Result<WinterSale, String> {
        let mut data = self.0.data.lock().unwrap();
        let page = data
            .anniversary_pages
            .pop_front()
            .ok_or("模拟周年庆刷新失败")?;
        data.winter_task_kind = page["winter"]["tasks"][0]["type"].as_i64();
        data.winter_task_status = page["winter"]["tasks"][0]["status"].as_i64();
        Ok(serde_json::from_value(page["winter"].clone()).unwrap())
    }
    async fn anniversary_ipc(&mut self, command: &str, data: Value) -> Result<Value, ApiError> {
        let mut fixture = self.0.data.lock().unwrap();
        let api = data["api"].as_str().unwrap_or(command);
        fixture.events.push(api.to_owned());
        if api == "anniversaryV2.winterSale.task.claim" {
            fixture
                .claims
                .push(("anniversary".to_owned(), data["data"]["taskId"].clone()));
            let active = fixture.active;
            fixture.claims_while_active.push(active);
            let ready = match fixture.winter_task_kind {
                Some(12) => matches!(fixture.winter_task_status, Some(1 | 2)),
                Some(14) if fixture.allow_daily_claim_before_ready => true,
                Some(14) => fixture.winter_task_status == Some(2),
                _ => false,
            };
            if !ready {
                return Err(ApiError::known("模拟冬促任务暂不可领取"));
            }
        }
        if let Some(error) = &fixture.claim_error {
            return Err(error.clone());
        }
        if api == "anniversaryV2.winterSale.task.claim" {
            fixture.successful_winter_claims += 1;
        }
        Ok(match api {
            "nameplate_status" => json!({"name":"纪念奖章"}),
            "yearReview.open" => {
                json!({"userNameplateDTO":{"name":"专属铭牌样本"},"content":"私人回忆"})
            }
            "voice.submit" => json!({"name":"全平台会员6小时","content":"私人心声"}),
            _ => json!({"rightsName":"冬促测试奖品"}),
        })
    }
    async fn status(&mut self) -> Result<Value, String> {
        self.0.read().await
    }
    async fn refresh_membership(&mut self) -> Result<Value, String> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("membership".to_owned());
        Ok(data.membership.clone())
    }
    async fn free_catalog(&mut self) -> Result<HashSet<i64>, String> {
        Ok(self.0.data.lock().unwrap().catalog.clone())
    }
    async fn free_access(
        &mut self,
        id: i64,
        _platform: i64,
        in_free_catalog: bool,
    ) -> Result<FreeAccess, String> {
        let data = self.0.data.lock().unwrap();
        Ok(data
            .free_access
            .get(&id)
            .copied()
            .unwrap_or(if in_free_catalog {
                FreeAccess::Catalog
            } else {
                FreeAccess::Unconfirmed
            }))
    }
    async fn start_game(
        &mut self,
        id: i64,
        area: Option<i64>,
        platform: i64,
    ) -> Result<(Value, Arc<dyn AccelerationMonitor>), String> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("start".to_owned());
        data.starts.push((id, area, platform));
        data.active = true;
        data.acceleration = json!({"active":true,"gameId":id,"areaId":area,"platformId":platform});
        Ok((data.acceleration.clone(), self.0.clone()))
    }
    async fn stop_game(&mut self, _id: i64) -> Result<(), String> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("stop".to_owned());
        if data.stop_failures > 0 {
            data.stop_failures -= 1;
            return Err("模拟停止失败".to_owned());
        }
        data.active = false;
        Ok(())
    }
    fn set_owned_game(&mut self, _: Option<i64>) {}
    async fn claim(&mut self, id: &str, task: &Value) -> Result<Value, ApiError> {
        {
            let mut data = self.0.data.lock().unwrap();
            data.events.push("claim".to_owned());
            data.claims.push((id.to_owned(), task.clone()));
        }
        self.0.claim_entered.notify_one();
        assert!(
            !self.0.panic_on_claim.load(Ordering::SeqCst),
            "模拟任务异常"
        );
        if self.0.hold_claim.load(Ordering::SeqCst) {
            self.0.claim_release.notified().await;
        }
        let mut data = self.0.data.lock().unwrap();
        if data
            .claim_error_task
            .as_ref()
            .is_none_or(|target| target == task)
        {
            if let Some(error) = data.claim_error.clone() {
                return Err(error);
            }
        }
        assert_eq!(data.activity["id"], id);
        let current = data.activity["tasks"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|current| current["id"] == *task)
            .expect("模拟领取必须使用原始任务编号");
        current["status"] = json!(3);
        data.activity["tickets"] = json!(data.activity["tickets"].as_u64().unwrap() + 1);
        Ok(json!({"ok":true}))
    }
    async fn draw(&mut self, _id: &str) -> Result<Value, ApiError> {
        let mut data = self.0.data.lock().unwrap();
        data.events.push("draw".to_owned());
        if let Some(error) = data.draw_error.clone() {
            return Err(error);
        }
        if !data.unchanged_tickets {
            data.activity["tickets"] = json!(data.activity["tickets"].as_u64().unwrap() - 1);
            if let Some(end) = data.renew_on_draw.take() {
                data.membership["expiresAt"] = json!(end);
            }
        }
        if data.prize_detail.is_some() {
            return Ok(json!({"rightsName":"测试奖品", "inventoryDetailId":"0042"}));
        }
        Ok(json!({"rightsName":"测试奖品"}))
    }
    async fn prize(&mut self, id: &str, inventory: &Value) -> Result<Value, String> {
        assert_eq!(id, "a");
        assert_eq!(inventory, "0042");
        let mut data = self.0.data.lock().unwrap();
        data.events.push("prize".to_owned());
        data.prize_detail.take().unwrap()
    }
}

async fn fixture(mock: &Arc<Mock>, storage: Storage) -> Arc<Engine> {
    let engine = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
        .await
        .unwrap();
    engine.change(|r| r.day = day_key(now_ms())).await.unwrap();
    engine
}

async fn execute(engine: &Engine) -> bool {
    tokio::time::timeout(
        Duration::from_secs(3),
        engine.run_worker(Queue::Activities(vec!["a".to_owned()])),
    )
    .await
    .unwrap()
}

fn anniversary_page() -> Value {
    json!({
        "tasks":[
            {"taskCode":"winterFreeGame","name":"加速任一冬促限免游戏满 1 秒","contributionDays":1,"status":"TODO"},
            {"taskCode":"winterSaleBuy","name":"冬促抽奖","contributionDays":1,"status":"TODO"},
            {"taskCode":"growthStory","name":"查看勋章","contributionDays":2,"status":"DONE"},
            {"taskCode":"anniversaryVoice","name":"周年心声","contributionDays":3,"status":"TODO"},
            {"taskCode":"championLine","name":"专线抽签","contributionDays":3,"status":"TODO"},
            {"taskCode":"anniversaryPay","name":"购买商品","contributionDays":5,"status":"TODO"}
        ],
        "rounds":[],"shareCount":3,"pendingCount":0,"poolValue":10,"championGames":[],
        "winterGame":{"gameId":42,"gameName":"限免测试游戏","seconds":1,"expiresAt":now_ms()+60_000},
        "winter":{"lotteryTicket":1,"status":1,"startTime":1,"endTime":now_ms()+60_000,
            "tasks":[{"taskId":"007","type":14,"status":1,"title":"每日加速","subTitle":""}]}
    })
}

#[path = "tests/anniversary.rs"]
mod anniversary;
#[path = "tests/mutations.rs"]
mod mutations;
#[path = "tests/queue-planning.rs"]
mod queue_planning;
#[path = "tests/queue-safety.rs"]
mod queue_safety;
#[path = "tests/state.rs"]
mod state;
