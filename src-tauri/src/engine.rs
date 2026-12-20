use crate::{
    backend::{AccelerationMonitor, AnniversaryProgress, ApiError, Backend},
    client_settings::{AppSettings, CloseBehavior},
    domain::{build_plan, day_key, now_ms, valid_interval},
    entitlement::{FreeAccess, SETTLEMENT_SECONDS},
    lease::Lease,
    storage::Storage,
};
use async_trait::async_trait;
use futures_util::FutureExt;
use regex::Regex;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
};

mod anniversary;
use anniversary::AnniversaryOptions;

const STOPPED: &str = "用户停止运行";

fn ipc_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../ipc-contract.json"))
            .expect("IPC contract must be valid JSON")
    })
}

fn contract_type_matches(value: &Value, expected: &Value) -> bool {
    let matches = |kind: &str| match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "null" => value.is_null(),
        _ => false,
    };
    expected.as_str().is_some_and(matches)
        || expected
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str().is_some_and(matches)))
}

fn contract_valid(value: &Value, schema: &Value) -> bool {
    if schema
        .get("type")
        .is_some_and(|kind| !contract_type_matches(value, kind))
    {
        return false;
    }
    if schema
        .get("const")
        .is_some_and(|expected| value != expected)
    {
        return false;
    }
    if schema
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|values| !values.contains(value))
    {
        return false;
    }
    if schema
        .get("minimum")
        .and_then(Value::as_f64)
        .is_some_and(|minimum| value.as_f64().is_some_and(|number| number < minimum))
        || schema
            .get("maximum")
            .and_then(Value::as_f64)
            .is_some_and(|maximum| value.as_f64().is_some_and(|number| number > maximum))
        || schema
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| {
                value
                    .as_str()
                    .is_some_and(|text| text.chars().count() < minimum as usize)
            })
        || schema
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| {
                value
                    .as_array()
                    .is_some_and(|items| items.len() < minimum as usize)
            })
        || schema
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|maximum| {
                value
                    .as_array()
                    .is_some_and(|items| items.len() > maximum as usize)
            })
    {
        return false;
    }
    if let Some(object) = value.as_object() {
        if schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| {
                required
                    .iter()
                    .any(|key| key.as_str().is_some_and(|key| !object.contains_key(key)))
            })
        {
            return false;
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            if schema.get("additionalProperties") == Some(&Value::Bool(false))
                && object.keys().any(|key| !properties.contains_key(key))
            {
                return false;
            }
            if object.iter().any(|(key, value)| {
                properties
                    .get(key)
                    .is_some_and(|property| !contract_valid(value, property))
            }) {
                return false;
            }
        }
    }
    if let (Some(items), Some(item_schema)) = (value.as_array(), schema.get("items")) {
        if items.iter().any(|item| !contract_valid(item, item_schema)) {
            return false;
        }
    }
    true
}

fn validate_dispatch_contract(action: &str, payload: &Value) -> Result<(), String> {
    if !crate::ipc::ENGINE_ACTIONS.contains(&action)
        && !crate::ipc::SERVICE_ACTIONS.contains(&action)
    {
        return Err("操作不存在".to_owned());
    }
    let schema = ipc_contract()
        .get(action)
        .ok_or_else(|| "操作不存在".to_owned())?;
    if !contract_valid(payload, schema) {
        return Err("请求参数不符合 IPC 操作约定".to_owned());
    }
    Ok(())
}

struct RunStart {
    time: i64,
    expires_at: Option<i64>,
    result_count: usize,
}

struct AccelerationClock {
    monitor: Arc<dyn AccelerationMonitor>,
    id: i64,
    platform: i64,
    area: Option<i64>,
    previous: Value,
    wall: i64,
    mono: Instant,
    elapsed: f64,
    total_before: f64,
}

enum Queue {
    Activities(Vec<String>),
    Anniversary(AnniversaryOptions),
}

enum Mutation {
    Claim,
    Draw,
    Anniversary { command: &'static str, data: Value },
}

#[async_trait]
pub(crate) trait Service: Send {
    fn snapshot(&self) -> Value;
    async fn action(&mut self, action: &str, payload: &Value) -> Result<Value, String>;
    async fn connect_session(&mut self, id: &str) -> Result<(), String>;
    async fn refresh(&mut self, id: &str) -> Result<Value, String>;
    async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String>;
    async fn status(&mut self) -> Result<Value, String>;
    async fn refresh_membership(&mut self) -> Result<Value, String>;
    async fn free_catalog(&mut self) -> Result<HashSet<i64>, String>;
    async fn free_access(
        &mut self,
        id: i64,
        platform: i64,
        in_free_catalog: bool,
    ) -> Result<FreeAccess, String>;
    async fn start_game(
        &mut self,
        id: i64,
        area: Option<i64>,
        platform: i64,
    ) -> Result<(Value, Arc<dyn AccelerationMonitor>), String>;
    async fn stop_game(&mut self, id: i64) -> Result<(), String>;
    fn set_owned_game(&mut self, id: Option<i64>);
    async fn claim(&mut self, id: &str, task: &Value) -> Result<Value, ApiError>;
    async fn draw(&mut self, id: &str) -> Result<Value, ApiError>;
    async fn anniversary_ipc(&mut self, command: &str, data: Value) -> Result<Value, ApiError>;
    async fn prize(&mut self, id: &str, inventory: &Value) -> Result<Value, String>;
}

#[async_trait]
impl Service for Backend {
    fn snapshot(&self) -> Value {
        json!({"connection":self.connection,"membership":self.membership,"activities":self.activities,"mappings":self.mappings,
            "authenticated":self.authenticated,"updatedAt":self.updated_at,"clientSettings":self.client_settings,
            "anniversary":self.anniversary})
    }
    async fn action(&mut self, action: &str, payload: &Value) -> Result<Value, String> {
        match action {
            crate::ipc::CONNECT => self.connect().await,
            crate::ipc::ANNIVERSARY_REFRESH => {
                self.refresh_anniversary().await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::MEMBERSHIP => self.refresh_membership().await,
            crate::ipc::CLIENT_SETTINGS => self.save_client_settings(payload).await,
            crate::ipc::SCAN => {
                self.scan(payload["publicOnly"].as_bool().unwrap_or(false))
                    .await
            }
            crate::ipc::IMPORT => {
                self.add_url(text(payload, "url")?).await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::SEARCH => {
                let platform = payload
                    .get("platformId")
                    .filter(|value| !value.is_null())
                    .map_or(Ok(crate::domain::PC_PLATFORM), |value| {
                        value.as_i64().ok_or("游戏搜索平台无效")
                    })?;
                Ok(json!(
                    self.search(text(payload, "keyword")?, platform).await?
                ))
            }
            crate::ipc::MAPPING => {
                self.set_mapping(payload).await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::OPEN => {
                self.open_activity(text(payload, "id")?).await?;
                Ok(json!({"ok":true}))
            }
            _ => Err("操作不存在".to_owned()),
        }
    }
    async fn connect_session(&mut self, id: &str) -> Result<(), String> {
        Backend::connect_session(self, id).await
    }
    async fn refresh(&mut self, id: &str) -> Result<Value, String> {
        Backend::refresh(self, id).await
    }
    async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String> {
        Backend::refresh_anniversary(self).await
    }
    async fn status(&mut self) -> Result<Value, String> {
        Backend::status(self).await
    }
    async fn refresh_membership(&mut self) -> Result<Value, String> {
        Backend::refresh_membership(self).await
    }
    async fn free_catalog(&mut self) -> Result<HashSet<i64>, String> {
        Backend::free_catalog(self).await
    }
    async fn free_access(
        &mut self,
        id: i64,
        platform: i64,
        in_free_catalog: bool,
    ) -> Result<FreeAccess, String> {
        Backend::free_access(self, id, platform, in_free_catalog).await
    }
    async fn start_game(
        &mut self,
        id: i64,
        area: Option<i64>,
        platform: i64,
    ) -> Result<(Value, Arc<dyn AccelerationMonitor>), String> {
        Backend::start_game(self, id, area, platform).await
    }
    async fn stop_game(&mut self, id: i64) -> Result<(), String> {
        Backend::stop_game(self, id).await
    }
    fn set_owned_game(&mut self, id: Option<i64>) {
        Backend::set_owned_game(self, id);
    }
    async fn claim(&mut self, id: &str, task: &Value) -> Result<Value, ApiError> {
        Backend::claim(self, id, task).await
    }
    async fn draw(&mut self, id: &str) -> Result<Value, ApiError> {
        Backend::draw(self, id).await
    }
    async fn anniversary_ipc(&mut self, command: &str, data: Value) -> Result<Value, ApiError> {
        Backend::anniversary_ipc(self, command, data).await
    }
    async fn prize(&mut self, id: &str, inventory: &Value) -> Result<Value, String> {
        Backend::prize(self, id, inventory).await
    }
}

pub struct Engine {
    service: Mutex<Box<dyn Service>>,
    cached: StdMutex<Value>,
    app_settings: StdMutex<AppSettings>,
    shutdown_at: StdMutex<Option<i64>>,
    #[cfg(test)]
    shutdown_commands: StdMutex<Vec<&'static [&'static str]>>,
    run: Mutex<Value>,
    gate: Mutex<()>,
    operation: StdMutex<Option<String>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    pub storage: Storage,
    pub busy: AtomicBool,
    pub closing: AtomicBool,
    cancelled: AtomicBool,
    wake: Notify,
    port: AtomicU16,
    tick: Duration,
    buffer: f64,
}

#[derive(Clone, Copy)]
enum QueueAccess {
    Member(i64),
    Free(FreeAccess),
}

impl QueueAccess {
    fn kind(self, now: i64, required_seconds: f64) -> Option<&'static str> {
        match self {
            Self::Member(expires_at) => (expires_at > now).then_some("member"),
            Self::Free(access) => access.kind(now, required_seconds),
        }
    }
}

struct Operation<'a>(&'a StdMutex<Option<String>>);
impl Drop for Operation<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Engine {
    pub async fn new(
        mut service: Box<dyn Service>,
        storage: Storage,
        port: u16,
    ) -> Result<Arc<Self>, String> {
        let saved = storage.read("run.json", json!({})).await?;
        let mut run = restore_run(saved)?;
        service.set_owned_game(run["ownedGameId"].as_i64());
        if run["rewardHistoryReconciled"] != true {
            let events = storage.read_events().await?;
            let history = import_legacy_membership_history(
                &events,
                run["results"].as_array().unwrap(),
                run["durationHistory"].as_array().unwrap(),
            );
            run["rewardHistoryReconciled"] = json!(true);
            let imported = !history.is_empty();
            if imported {
                let records = run["durationHistory"].as_array_mut().unwrap();
                records.extend(history);
                records.sort_by_key(|record| record["time"].as_i64().unwrap());
            }
            storage.write("run.json", &run).await?;
        }
        let app_settings = serde_json::from_value(
            storage
                .read("app-settings.json", json!(AppSettings::default()))
                .await?,
        )
        .map_err(|_| "应用设置格式无效，请检查 data/app-settings.json".to_owned())?;
        Ok(Arc::new(Self {
            cached: StdMutex::new(service.snapshot()),
            app_settings: StdMutex::new(app_settings),
            shutdown_at: StdMutex::new(None),
            #[cfg(test)]
            shutdown_commands: StdMutex::new(Vec::new()),
            service: Mutex::new(service),
            run: Mutex::new(run),
            gate: Mutex::new(()),
            operation: StdMutex::new(None),
            worker: Mutex::new(None),
            storage,
            busy: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            wake: Notify::new(),
            port: AtomicU16::new(port),
            tick: Duration::from_secs(5),
            buffer: SETTLEMENT_SECONDS,
        }))
    }
    pub async fn snapshot(&self) -> Value {
        // 状态读取独立于网络锁，连接或领奖时仍可操作“停止”。
        let mut value = self.cached.lock().unwrap().clone();
        value["plan"] = build_plan(
            value["activities"].as_array().unwrap_or(&Vec::new()),
            &value["mappings"],
            None,
            now_ms(),
        );
        value["appSettings"] = json!(*self.app_settings.lock().unwrap());
        value["shutdownAt"] = json!(self.pending_shutdown());
        value["operation"] = json!(*self.operation.lock().unwrap());
        value["run"] = self.run.lock().await.clone();
        value["dataDir"] = json!(self.storage.dir().to_string_lossy());
        value["version"] = json!(env!("CARGO_PKG_VERSION"));
        value
    }
    pub fn close_behavior(&self) -> CloseBehavior {
        self.app_settings.lock().unwrap().close_behavior
    }
    fn pending_shutdown(&self) -> Option<i64> {
        let mut deadline = self.shutdown_at.lock().unwrap();
        if deadline.is_some_and(|at| at <= now_ms()) {
            *deadline = None;
        }
        *deadline
    }
    pub fn has_operation(&self) -> bool {
        self.operation.lock().unwrap().is_some()
    }
    fn publish(&self, service: &dyn Service) {
        *self.cached.lock().unwrap() = service.snapshot();
    }
    pub(crate) async fn change(&self, update: impl FnOnce(&mut Value)) -> Result<(), String> {
        let mut run = self.run.lock().await;
        let mut next = run.clone();
        update(&mut next);
        self.commit_run(&mut run, next).await
    }
    async fn commit_run(&self, run: &mut Value, next: Value) -> Result<(), String> {
        // 写入失败时保留原内存状态，尤其不能提前忘记 pending 或加速归属。
        self.storage.write("run.json", &next).await?;
        *run = next;
        Ok(())
    }
    pub(crate) async fn log(&self, message: impl Into<String>, level: &str) -> Result<(), String> {
        let event = json!({"time":now_ms(),"level":level,"message":message.into()});
        let mut run = self.run.lock().await;
        let mut next = run.clone();
        let logs = next["logs"].as_array_mut().unwrap();
        logs.push(event.clone());
        if logs.len() > 200 {
            logs.drain(..logs.len() - 200);
        }
        self.storage.log(&event).await?;
        self.commit_run(&mut run, next).await
    }
    async fn assert_running(&self) -> Result<(), String> {
        let run = self.run.lock().await;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(STOPPED.to_owned());
        }
        if run["day"] != day_key(now_ms()) {
            return Err("已跨过活动每日重置时间，请刷新活动后重新开始".to_owned());
        }
        Ok(())
    }
    pub async fn dispatch(self: &Arc<Self>, action: &str, payload: Value) -> Result<Value, String> {
        if !payload.is_object() || payload.to_string().len() > 100_000 {
            return Err("请求内容无效或过大".to_owned());
        }
        validate_dispatch_contract(action, &payload)?;
        if action == crate::ipc::STOP {
            self.stop().await?;
            return Ok(json!({"ok":true}));
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err("工具正在退出".to_owned());
        }
        let _gate = self
            .gate
            .try_lock()
            .map_err(|_| "正在处理请求，请稍候".to_owned())?;
        if action == crate::ipc::APP_SETTINGS {
            let settings: AppSettings =
                serde_json::from_value(payload).map_err(|_| "应用设置格式无效".to_owned())?;
            self.storage
                .write("app-settings.json", &json!(settings))
                .await?;
            *self.app_settings.lock().unwrap() = settings;
            return Ok(json!({"ok":true}));
        }
        if action == crate::ipc::CANCEL_SHUTDOWN {
            if self.pending_shutdown().is_some() {
                self.shutdown_command(&["/a"]).await?;
                *self.shutdown_at.lock().unwrap() = None;
            }
            return Ok(json!({"ok":true}));
        }
        if self.busy.load(Ordering::SeqCst) {
            return Err("请先停止任务，再修改配置或刷新活动".to_owned());
        }
        *self.operation.lock().unwrap() = Some(action.to_owned());
        let _operation = Operation(&self.operation);
        match action {
            crate::ipc::START | crate::ipc::ANNIVERSARY_START => {
                if self.pending_shutdown().is_some() {
                    return Err("请先取消自动关机，再启动任务".to_owned());
                }
                let anniversary = action == crate::ipc::ANNIVERSARY_START;
                let auto_click = !anniversary && payload["autoClickTasks"] == true;
                let queue = if anniversary {
                    Queue::Anniversary(AnniversaryOptions::parse(payload)?)
                } else {
                    let ids: Vec<String> = serde_json::from_value(payload["ids"].clone())
                        .map_err(|_| "活动编号格式无效".to_owned())?;
                    let cache = self.cached.lock().unwrap();
                    let entries = cache["activities"].as_array().ok_or("活动缓存格式无效")?;
                    if ids.is_empty()
                        || ids.len() > 500
                        || ids.iter().any(|id| !entries.iter().any(|a| a["id"] == *id))
                    {
                        return Err("请选择有效活动".to_owned());
                    }
                    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
                        return Err("活动编号重复".to_owned());
                    }
                    Queue::Activities(ids)
                };
                let run = self.run.lock().await;
                if !run["pending"].is_null() {
                    return Err("有操作结果待核对，请先核对记录".to_owned());
                }
                if !run["ownedGameId"].is_null() {
                    return Err("请先停止上次遗留的加速".to_owned());
                }
                drop(run);
                let lease = Lease::acquire(self.port.load(Ordering::SeqCst))?;
                self.cancelled.store(false, Ordering::SeqCst);
                self.change(|r| {
                    r["status"] = json!("starting");
                    r["day"] = json!(day_key(now_ms()));
                    r["message"] = json!("正在读取服务器状态");
                    r["selectedIds"] = match &queue {
                        Queue::Activities(ids) => json!(ids),
                        Queue::Anniversary(_) => json!([]),
                    };
                    r["anniversary"] = json!(anniversary);
                    r["autoClickTasks"] = json!(auto_click);
                    r["plan"] = Value::Null;
                    r["membershipEarned"] = Value::Null;
                    r["startedAt"] = json!(now_ms());
                    r["group"] = Value::Null;
                    r["elapsed"] = json!(0);
                    r["acceleratedSecondsTotal"] = json!(0);
                })
                .await?;
                self.busy.store(true, Ordering::SeqCst);
                let engine = Arc::clone(self);
                *self.worker.lock().await = Some(tokio::spawn(async move {
                    let _busy = Busy(&engine.busy);
                    let work = async {
                        let completed = engine.run_worker(queue).await;
                        drop(lease);
                        if completed
                            && !anniversary
                            && !engine.cancelled.load(Ordering::SeqCst)
                            && !engine.closing.load(Ordering::SeqCst)
                            && engine
                                .app_settings
                                .lock()
                                .unwrap()
                                .shutdown_after_completion
                        {
                            let result: Result<(), String> = async {
                                engine
                                    .log("本轮执行结束，准备在 30 秒后自动关机", "info")
                                    .await?;
                                if engine.cancelled.load(Ordering::SeqCst)
                                    || engine.closing.load(Ordering::SeqCst)
                                    || !engine
                                        .app_settings
                                        .lock()
                                        .unwrap()
                                        .shutdown_after_completion
                                {
                                    return Ok(());
                                }
                                let shutdown_at = now_ms() + 30_000;
                                engine.shutdown_command(&["/s", "/t", "30"]).await?;
                                *engine.shutdown_at.lock().unwrap() = Some(shutdown_at);
                                Ok(())
                            }
                            .await;
                            if let Err(error) = result {
                                let _ = engine
                                    .change(|r| {
                                        r["status"] = json!("error");
                                        r["message"] = json!(format!("自动关机失败：{error}"));
                                    })
                                    .await;
                                let _ = engine.log(format!("自动关机失败：{error}"), "error").await;
                            }
                        }
                    };
                    if AssertUnwindSafe(work).catch_unwind().await.is_err() {
                        let mut run = engine.run.lock().await;
                        run["status"] = json!("error");
                        run["group"] = Value::Null;
                        run["message"] = json!("任务队列异常中断，请检查加速状态和待核对记录");
                        if let Err(error) = engine.storage.write("run.json", &run).await {
                            run["message"] =
                                json!(format!("任务队列异常中断，保存执行状态失败：{error}"));
                        }
                    }
                }));
                Ok(json!({"ok":true}))
            }
            crate::ipc::RECONCILE => {
                if payload["confirmed"] != true {
                    return Err("请先在官方页面核对操作结果".to_owned());
                }
                self.change(|r| r["pending"] = Value::Null).await?;
                self.log("用户已核对上次操作结果，允许重新读取服务器状态", "info")
                    .await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::STOP_OWNED => {
                if self.run.lock().await["ownedGameId"].is_null() {
                    return Err("没有记录到由工具启动的加速".to_owned());
                }
                self.stop_owned().await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::RELEASE_OWNED => {
                if payload["confirmed"] != true {
                    return Err("请先确认已在客户端停止加速".into());
                }
                let id = payload["gameId"]
                    .as_i64()
                    .filter(|id| *id > 0)
                    .ok_or("游戏编号无效")?;
                if self.run.lock().await["ownedGameId"] != id {
                    return Err("遗留加速记录已变化，请重新核对".into());
                }
                self.change(|r| {
                    r["ownedGameId"] = Value::Null;
                    r["cleanupError"] = Value::Null;
                    if r["pending"].is_null() {
                        r["status"] = json!("stopped");
                        r["message"] = json!(format!("已手动确认游戏 {id} 的加速已停止"));
                    }
                })
                .await?;
                self.service.lock().await.set_owned_game(None);
                Ok(json!({"ok":true}))
            }
            _ => {
                if action == crate::ipc::CLIENT_SETTINGS {
                    let run = self.run.lock().await;
                    if !run["pending"].is_null() || !run["ownedGameId"].is_null() {
                        return Err("请先核对待确认记录并停止遗留加速，再修改客户端设置".into());
                    }
                }
                if action == crate::ipc::CONNECT {
                    self.log("开始连接 biubiu 客户端", "info").await?;
                }
                let mut service = self.service.lock().await;
                let result = service.action(action, &payload).await;
                if action == crate::ipc::CLIENT_SETTINGS && result.is_ok() {
                    let port = service.snapshot()["clientSettings"]["debugPort"]
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0)
                        .ok_or("客户端设置未返回有效端口")?;
                    // 配置保存与下一次任务租约使用同一端口，整个更新仍在 gate 内。
                    self.port.store(port, Ordering::SeqCst);
                }
                self.publish(service.as_ref());
                drop(service);
                if action == crate::ipc::CONNECT {
                    let (message, level) = match &result {
                        Ok(_) => ("biubiu 客户端连接成功".to_owned(), "info"),
                        Err(error) => (format!("连接 biubiu 客户端失败：{error}"), "error"),
                    };
                    if let Err(log_error) = self.log(message, level).await {
                        return Err(match result {
                            Ok(_) => format!("客户端已连接，但连接日志写入失败：{log_error}"),
                            Err(error) => format!("{error}；连接日志写入失败：{log_error}"),
                        });
                    }
                }
                result
            }
        }
    }
    pub async fn stop(&self) -> Result<(), String> {
        if self.busy.load(Ordering::SeqCst) {
            self.cancelled.store(true, Ordering::SeqCst);
            self.wake.notify_one();
            self.change(|r| {
                if matches!(r["status"].as_str(), Some("starting" | "running")) {
                    r["status"] = json!("stopping");
                }
            })
            .await?;
        }
        Ok(())
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        self.closing.store(true, Ordering::SeqCst);
        let mut failure = self.stop().await.err();
        let _gate = self.gate.lock().await;
        // 即使状态落盘失败，也要等待已发出的请求并尝试停止自有加速。
        if let Err(error) = self.stop().await {
            failure.get_or_insert(error);
        }
        if let Some(worker) = self.worker.lock().await.take() {
            if let Err(error) = worker.await {
                failure.get_or_insert(format!("任务队列异常：{error}"));
            }
        }
        if let Err(error) = self.stop_owned().await {
            failure.get_or_insert(error);
        }
        if let Err(error) = self.change(|_| {}).await {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }
    async fn stop_owned(&self) -> Result<(), String> {
        let id = self.run.lock().await["ownedGameId"].as_i64();
        if let Some(id) = id {
            let result = self.service.lock().await.stop_game(id).await;
            match result {
                Ok(()) => {
                    self.change(|r| {
                        r["ownedGameId"] = Value::Null;
                        r["cleanupError"] = Value::Null;
                    })
                    .await?
                }
                Err(error) => {
                    self.change(|r| {
                        r["cleanupError"] = json!(error);
                        r["status"] = json!("error");
                        r["message"] = json!(format!("请检查客户端加速状态：{error}"));
                    })
                    .await?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    async fn refresh(&self, id: &str) -> Result<Value, String> {
        let mut service = self.service.lock().await;
        let result = service.refresh(id).await;
        self.publish(service.as_ref());
        result
    }
    async fn run_worker(&self, queue: Queue) -> bool {
        let mut start = None;
        let mut result = match queue {
            Queue::Activities(ids) => self.prepare_execute(&ids, &mut start).await,
            Queue::Anniversary(options) => self.execute_anniversary(options, &mut start).await,
        };
        if let Err(error) = self.stop_owned().await {
            let cleanup = format!("停止或保存加速状态失败：{error}");
            result = Err(match result {
                Err(original) => format!("{original}。{cleanup}"),
                Ok(_) => cleanup,
            });
        }
        self.publish(self.service.lock().await.as_ref());
        let failure = result.as_ref().err().cloned();
        match self.finish_run(start, result).await {
            Ok(completed) => completed,
            Err(error) => {
                let mut run = self.run.lock().await;
                run["status"] = json!("error");
                let storage = format!("保存执行状态失败：{error}");
                run["message"] = json!(match failure {
                    Some(original) => format!("{original}。{storage}"),
                    None => storage,
                });
                false
            }
        }
    }

    async fn begin_run(&self, plan: Value, message: &str) -> Result<RunStart, String> {
        self.assert_running().await?;
        let expires_at = self.read_queue_membership().await?;
        self.assert_running().await?;
        self.change(|r| {
            r["status"] = json!("running");
            r["plan"] = plan;
            r["message"] = json!(message);
        })
        .await?;
        let run = self.run.lock().await;
        Ok(RunStart {
            time: run["startedAt"].as_i64().unwrap_or_else(now_ms),
            expires_at,
            result_count: run["results"].as_array().unwrap().len(),
        })
    }

    async fn prepare_execute(
        &self,
        ids: &[String],
        start: &mut Option<RunStart>,
    ) -> Result<(bool, String), String> {
        self.assert_running().await?;
        {
            let mut service = self.service.lock().await;
            service.connect_session(&ids[0]).await?;
            // 启动流程绕过 action 分发，连接状态也要立即进入桌面快照。
            self.publish(service.as_ref());
        }
        self.assert_running().await?;
        let current = self.service.lock().await.status().await?;
        if current["active"] == true {
            return Err(format!(
                "客户端正在加速 {}，请先停止后再运行任务队列",
                current["gameName"].as_str().unwrap_or("游戏")
            ));
        }
        for id in ids {
            self.assert_running().await?;
            self.refresh(id).await?;
        }
        let cache = self.cached.lock().unwrap().clone();
        let activities = cache["activities"].as_array().ok_or("活动列表无效")?;
        let plan = build_plan(activities, &cache["mappings"], Some(ids), now_ms());
        let groups = plan["groups"].as_array().ok_or("任务计划无效")?;
        if groups.is_empty()
            && !activities.iter().any(|a| {
                ids.iter().any(|id| a["id"] == *id)
                    && check_activity(a).is_ok()
                    && a["tickets"].as_f64().unwrap_or(0.0) > 0.0
            })
        {
            return Err("所选活动没有可运行任务或可用抽奖次数".to_owned());
        }
        *start = Some(self.begin_run(plan.clone(), "正在执行").await?);
        self.log(format!("开始执行 {} 组游戏任务", groups.len()), "info")
            .await?;
        // 已经可以领取的任务和现有抽奖次数不需要加速，也可能发放会员时长。
        let mut pending = Vec::new();
        let mut completed = true;
        for group in groups {
            let (tasks, verified) = self.prepare_group(group).await?;
            completed &= verified;
            if !tasks.is_empty() {
                let mut group = group.clone();
                group["seconds"] = json!(group_seconds(&tasks));
                group["tasks"] = json!(tasks);
                pending.push(group);
            }
        }
        let auto_click_tasks = self.run.lock().await["autoClickTasks"] == true;
        let mut click_tasks = VecDeque::new();
        for id in ids {
            self.assert_running().await?;
            let activity = self.refresh(id).await?;
            if check_activity(&activity).is_err() {
                continue;
            }
            if auto_click_tasks {
                let mut seen = HashSet::new();
                for task in activity["tasks"].as_array().ok_or("活动任务列表无效")? {
                    if task["clickReward"] == true
                        && matches!(task["status"].as_i64(), Some(1 | 2))
                        && seen.insert(&task["id"])
                    {
                        click_tasks.push_back(json!({
                            "activityId":id, "activityName":activity["name"],
                            "taskId":task["id"], "title":task["title"], "clickReward":true
                        }));
                    }
                }
            }
            self.draw_tickets(id, activity).await?;
        }
        completed &= self.execute_pending(&mut pending, click_tasks).await?;
        let message = if pending.is_empty() {
            "本轮执行结束，请查看任务与奖品记录".to_owned()
        } else {
            format!(
                "本轮执行结束：未确认有效会员时长，{} 组未确认免费可用的任务暂未执行",
                pending.len()
            )
        };
        Ok((completed && pending.is_empty(), message))
    }

    async fn finish_run(
        &self,
        start: Option<RunStart>,
        mut result: Result<(bool, String), String>,
    ) -> Result<bool, String> {
        let (acceleration, result_count) = {
            let run = self.run.lock().await;
            (
                run["acceleratedSecondsTotal"].as_f64().unwrap(),
                run["results"].as_array().unwrap().len(),
            )
        };
        // 停止后只核对会员到期时间；保留 pending，禁止重发领取或抽奖。
        let start =
            start.filter(|s| result.is_ok() || acceleration > 0.0 || result_count > s.result_count);
        let end = if start.is_some() {
            self.read_queue_membership().await?
        } else {
            None
        };
        if result.is_ok() {
            result = self.assert_running().await.and(result);
        }
        let (status, level, complete, mut message) = match result {
            Ok((complete, message)) => (
                "completed",
                if complete { "info" } else { "warn" },
                complete,
                message,
            ),
            Err(error) if error == STOPPED && self.cancelled.load(Ordering::SeqCst) => {
                ("stopped", "info", false, error)
            }
            Err(error) => ("error", "error", false, error),
        };
        let mut membership_message = None;
        self.change(|r| {
            r["status"] = json!(status);
            r["group"] = Value::Null;
            if let Some(s) = start {
                let results = &r["results"].as_array().unwrap()[s.result_count..];
                let valid_before = s.expires_at.filter(|before| *before > s.time);
                let (seconds, summary) = if let (Some(before), Some(after)) = (valid_before, end) {
                    let seconds = membership_earned_seconds(before, after);
                    let duration = membership_duration(seconds);
                    let text = if status == "completed" {
                        format!("活动完成！你本次运行共获得 {duration}会员时长")
                    } else {
                        format!("会员增加 {duration}")
                    };
                    (seconds, text)
                } else {
                    let seconds = confirmed_prize_seconds(results);
                    let text = if seconds > 0 {
                        format!("按本轮已发放奖品记录会员 {} 分钟", seconds / 60)
                    } else {
                        "会员增量暂未确认".to_owned()
                    };
                    (seconds, text)
                };
                if status == "completed" {
                    membership_message = Some(summary);
                } else {
                    message = format!(
                        "{message}。本轮已核验加速 {} 秒，{summary}",
                        acceleration as u64
                    );
                }
                let now = now_ms();
                let time = if day_key(now) == day_key(s.time) {
                    now
                } else {
                    s.time
                };
                r["durationHistory"].as_array_mut().unwrap().push(json!({
                    "time": time,
                    "membershipSeconds": seconds,
                    "accelerationSeconds": acceleration,
                }));
            }
            r["message"] = json!(message);
            r["membershipEarned"] = json!(membership_message);
        })
        .await?;
        if let Some(summary) = membership_message {
            self.log(summary, "info").await?;
        }
        self.log(message, level).await?;
        Ok(complete)
    }

    async fn queue_membership(&self) -> Result<Option<i64>, String> {
        self.assert_running().await?;
        let membership = self.read_queue_membership().await?;
        self.assert_running().await?;
        Ok(membership.filter(|end| *end > now_ms()))
    }

    async fn read_queue_membership(&self) -> Result<Option<i64>, String> {
        let result = {
            let mut service = self.service.lock().await;
            let result = service.refresh_membership().await;
            self.publish(service.as_ref());
            result
        };
        match result {
            Ok(snapshot) => Ok(snapshot["expiresAt"].as_i64()),
            Err(error) => {
                self.log(
                    format!("会员状态刷新失败，未确认有效会员时长：{error}"),
                    "warn",
                )
                .await?;
                Ok(None)
            }
        }
    }

    async fn execute_pending(
        &self,
        pending: &mut Vec<Value>,
        mut click_tasks: VecDeque<Value>,
    ) -> Result<bool, String> {
        let mut completed = true;
        let mut membership = if pending.is_empty() {
            None
        } else {
            self.queue_membership().await?
        };
        let mut catalog = None;
        let mut access_by_game = HashMap::new();
        while !pending.is_empty() {
            self.assert_running().await?;
            if membership.is_some_and(|end| end <= now_ms()) {
                // 上一组可能已获得时长；旧的到期时间不能用来判断续期结果。
                membership = self.queue_membership().await?;
            }
            let choice = if let Some(end) = membership.filter(|end| *end > now_ms()) {
                Some((0, QueueAccess::Member(end)))
            } else {
                let catalog = match &catalog {
                    Some(ids) => ids,
                    None => {
                        let result = self.service.lock().await.free_catalog().await;
                        let ids = match result {
                            Ok(ids) => ids,
                            Err(error) => {
                                self.log(
                                    format!(
                                        "免费游戏库读取失败，仅尝试有明确限免时段的游戏：{error}"
                                    ),
                                    "warn",
                                )
                                .await?;
                                HashSet::new()
                            }
                        };
                        catalog.insert(ids)
                    }
                };
                for group in pending.iter() {
                    self.assert_running().await?;
                    let (id, platform) = group_game(group)?;
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        access_by_game.entry((id, platform))
                    {
                        let result = self
                            .service
                            .lock()
                            .await
                            .free_access(id, platform, catalog.contains(&id))
                            .await;
                        let access = match result {
                            Ok(access) => access,
                            Err(error) => {
                                self.log(
                                    format!(
                                        "无法确认 {} 的免费资格：{error}",
                                        group["gameName"].as_str().unwrap_or("游戏")
                                    ),
                                    "warn",
                                )
                                .await?;
                                FreeAccess::Unconfirmed
                            }
                        };
                        entry.insert(access);
                    }
                }
                let now = now_ms();
                let mut free = None;
                let mut limited = None;
                for (index, group) in pending.iter().enumerate() {
                    let access = access_by_game[&group_game(group)?];
                    let required = group["seconds"].as_f64().unwrap() + self.buffer;
                    match access.kind(now, required) {
                        Some("limited-free") => {
                            limited = Some((index, QueueAccess::Free(access)));
                            break;
                        }
                        Some("free-catalog") if free.is_none() => {
                            free = Some((index, QueueAccess::Free(access)))
                        }
                        _ => {}
                    }
                }
                limited.or(free)
            };
            let Some((index, access)) = choice else { break };
            let group = &mut pending[index];
            let (tasks, verified) = self.prepare_group(group).await?;
            completed &= verified;
            if !tasks.is_empty() {
                let seconds = group_seconds(&tasks);
                group["seconds"] = json!(seconds);
                let Some(kind) = access.kind(now_ms(), seconds + self.buffer) else {
                    // 刷新任务状态期间权益可能已经到期，重新排队而不是强行启动。
                    group["tasks"] = json!(tasks);
                    continue;
                };
                completed &= self
                    .execute_group(group, tasks, kind, &mut click_tasks)
                    .await?;
            }
            pending.remove(index);
            if matches!(access, QueueAccess::Free(_)) && !pending.is_empty() {
                let renewed = self.queue_membership().await?;
                if renewed.is_some() {
                    self.log("已确认账号有新的有效会员时长，继续执行剩余任务", "info")
                        .await?;
                }
                membership = renewed;
            }
        }
        for group in pending {
            let reason = match access_by_game[&group_game(group)?] {
                FreeAccess::Limited { start, end } if (start..end).contains(&now_ms()) => {
                    "限免剩余时间不足以完成任务和结算"
                }
                _ => "无已确认有效的会员时长或免费资格",
            };
            self.log(
                format!(
                    "{} 暂未执行：{reason}",
                    group["gameName"].as_str().unwrap_or("游戏")
                ),
                "warn",
            )
            .await?;
        }
        if !click_tasks.is_empty() {
            self.log(
                format!(
                    "本轮加速等待结束，尚有 {} 项点击任务未执行",
                    click_tasks.len()
                ),
                "warn",
            )
            .await?;
            return Ok(false);
        }
        Ok(completed)
    }

    async fn prepare_group(&self, group: &Value) -> Result<(Vec<Value>, bool), String> {
        let mut pending = Vec::new();
        let mut verified = true;
        for task in group["tasks"].as_array().ok_or("任务组格式无效")? {
            self.assert_running().await?;
            let id = text(task, "activityId")?;
            let activity = self.refresh(id).await?;
            let fresh = activity["tasks"]
                .as_array()
                .and_then(|ts| ts.iter().find(|t| t["id"] == task["taskId"]));
            match fresh {
                Some(t)
                    if crate::domain::mobile_task_reason(t).is_some()
                        || crate::domain::mobile_task_reason(task).is_some() =>
                {
                    verified = false;
                    self.log(
                        format!("跳过手机端任务：{}", t["title"].as_str().unwrap_or("")),
                        "warn",
                    )
                    .await?
                }
                Some(t) if t["status"] == 3 => self.draw_tickets(id, activity).await?,
                Some(t) if t["status"] == 2 => self.collect(task).await?,
                Some(t)
                    if t["status"] == 1 && (t["supported"] == true || task["manual"] == true) =>
                {
                    pending.push(task.clone())
                }
                _ => {
                    verified = false;
                    self.log(
                        format!("任务状态已变化：{}", task["title"].as_str().unwrap_or("")),
                        "warn",
                    )
                    .await?
                }
            }
        }
        Ok((pending, verified))
    }

    async fn execute_group(
        &self,
        group: &Value,
        pending: Vec<Value>,
        kind: &str,
        click_tasks: &mut VecDeque<Value>,
    ) -> Result<bool, String> {
        let result = self.accelerate(group, pending, kind, click_tasks).await;
        // 无论开始、领取还是计时失败，都仅清理本工具记录的游戏。
        self.stop_owned().await?;
        match result {
            Ok(completed) => Ok(completed),
            Err(error) => {
                if !self.run.lock().await["pending"].is_null()
                    || self.assert_running().await.is_err()
                {
                    return Err(error);
                }
                self.log(
                    format!(
                        "{} 已跳过：{error}",
                        group["gameName"].as_str().unwrap_or("游戏")
                    ),
                    "warn",
                )
                .await?;
                Ok(false)
            }
        }
    }
    async fn accelerate(
        &self,
        group: &Value,
        mut pending: Vec<Value>,
        kind: &str,
        click_tasks: &mut VecDeque<Value>,
    ) -> Result<bool, String> {
        self.assert_running().await?;
        let (id, platform) = group_game(group)?;
        let category = match kind {
            "limited-free" => "限免时段",
            "free-catalog" => "免费目录",
            _ => "会员有效",
        };
        self.log(
            format!(
                "开始加速 {}（{} · {category}）",
                group["gameName"].as_str().unwrap_or("游戏"),
                crate::domain::platform_name(platform)
            ),
            "info",
        )
        .await?;
        self.change(|r| {
            let mut active = group.clone();
            active["tasks"] = json!(pending);
            active["access"] = json!(kind);
            r["group"] = active;
            r["elapsed"] = json!(0);
            r["ownedGameId"] = json!(id);
        })
        .await?;
        let (previous, monitor) = {
            let mut service = self.service.lock().await;
            self.assert_running().await?;
            service
                .start_game(id, group["areaId"].as_i64(), platform)
                .await?
        };
        let area = group["areaId"]
            .as_i64()
            .or_else(|| previous["areaId"].as_i64());
        if !crate::domain::acceleration_matches(&previous, id, platform, area) {
            return Err("客户端返回的加速游戏、平台或区服与任务不符".to_owned());
        }
        let mut clock = AccelerationClock {
            monitor,
            id,
            platform,
            area,
            previous,
            wall: now_ms(),
            mono: Instant::now(),
            elapsed: 0.0,
            total_before: self.run.lock().await["acceleratedSecondsTotal"]
                .as_f64()
                .unwrap(),
        };
        let mut completed = true;
        while !pending.is_empty() {
            self.assert_running().await?;
            if let Some(task) = click_tasks.pop_front() {
                completed &= self.collect_during_acceleration(&task, &mut clock).await?;
            } else {
                tokio::select! { _ = tokio::time::sleep(self.tick.saturating_sub(clock.mono.elapsed())) => {}, _ = self.wake.notified() => {} }
            }
            self.sample_acceleration(&mut clock).await?;
            for i in (0..pending.len()).rev() {
                if clock.elapsed
                    < pending[i]["seconds"].as_f64().ok_or("任务时长无效")? + self.buffer
                {
                    continue;
                }
                if group["anniversary"] != true {
                    completed &= self
                        .collect_during_acceleration(&pending[i], &mut clock)
                        .await?;
                }
                pending.remove(i);
            }
        }
        Ok(completed)
    }
    async fn sample_acceleration(&self, clock: &mut AccelerationClock) -> Result<(), String> {
        self.assert_running().await?;
        let current = clock.monitor.read().await?;
        let wall = now_ms();
        let mono = Instant::now();
        if !crate::domain::acceleration_matches(&current, clock.id, clock.platform, clock.area) {
            return Err("加速中断或游戏、平台、区服已切换，停止累计时间".to_owned());
        }
        clock.elapsed += valid_interval(
            &clock.previous,
            &current,
            (wall - clock.wall) as f64,
            mono.duration_since(clock.mono).as_secs_f64() * 1000.0,
            clock.id,
            15000.0_f64.max(self.tick.as_secs_f64() * 2000.0),
        );
        clock.wall = wall;
        clock.mono = mono;
        clock.previous = current;
        self.change(|r| {
            r["elapsed"] = json!(clock.elapsed);
            r["acceleratedSecondsTotal"] = json!(clock.total_before + clock.elapsed);
        })
        .await
    }
    async fn collect_during_acceleration(
        &self,
        task: &Value,
        clock: &mut AccelerationClock,
    ) -> Result<bool, String> {
        // 采样独立于活动请求。停止时仍等已发出的请求完成核对，不能丢弃领取或抽奖的 future。
        let done = Notify::new();
        let collect = async {
            let result = self.collect(task).await;
            done.notify_one();
            result
        };
        let monitor = async {
            loop {
                tokio::select! {
                    _ = done.notified() => return Ok(()),
                    _ = tokio::time::sleep(self.tick.saturating_sub(clock.mono.elapsed())) => {}
                }
                if let Err(error) = self.sample_acceleration(clock).await {
                    self.cancelled.store(true, Ordering::SeqCst);
                    return Err(error);
                }
            }
        };
        let (result, monitored) = tokio::join!(collect, monitor);
        if result.is_err() && !self.run.lock().await["pending"].is_null() {
            return result.map(|_| true);
        }
        monitored?;
        let Err(error) = result else {
            return Ok(true);
        };
        if self.assert_running().await.is_err() {
            return Err(error);
        }
        self.log(
            format!(
                "任务领取失败：{}；{error}",
                task["title"].as_str().unwrap_or("")
            ),
            "warn",
        )
        .await?;
        Ok(false)
    }
    async fn mutation(&self, operation: Mutation, ids: Value) -> Result<Value, String> {
        self.assert_running().await?;
        let id = text(&ids, "activityId")?;
        let kind = match operation {
            Mutation::Claim => "claim",
            Mutation::Draw => "draw",
            Mutation::Anniversary { .. } => "anniversary",
        };
        let mut marker = ids.clone();
        marker["kind"] = json!(kind);
        marker["startedAt"] = json!(now_ms());
        {
            let mut run = self.run.lock().await;
            if !run["pending"].is_null() {
                return Err("存在结果待核对的操作，请先核对记录".to_owned());
            }
            let mut next = run.clone();
            next["pending"] = marker;
            self.commit_run(&mut run, next).await?;
        }
        let mut service = self.service.lock().await;
        // 写盘或等待客户端期间可能已经停止。此时请求尚未发出，可以安全清除标记。
        if let Err(error) = self.assert_running().await {
            drop(service);
            self.change(|run| run["pending"] = Value::Null).await?;
            return Err(error);
        }
        let result = match operation {
            Mutation::Claim => service.claim(id, &ids["taskId"]).await,
            Mutation::Draw => service.draw(id).await,
            Mutation::Anniversary { command, data } => service.anniversary_ipc(command, data).await,
        };
        self.publish(service.as_ref());
        drop(service);
        match result {
            Ok(value) => {
                if kind == "draw" {
                    let mut record = ids;
                    record["time"] = json!(now_ms());
                    record["inventoryDetailId"] = value["inventoryDetailId"].clone();
                    record["prizeName"] = json!(prize_name(&value));
                    record["result"] = value.clone();
                    self.change(|run| run["results"].as_array_mut().unwrap().push(record))
                        .await?;
                }
                // 调用方核验服务端状态后才清除 pending。
                Ok(value)
            }
            Err(error) => {
                if error.definitive {
                    self.change(|run| run["pending"] = Value::Null).await?;
                }
                Err(error.message)
            }
        }
    }
    async fn collect(&self, task: &Value) -> Result<(), String> {
        self.assert_running().await?;
        if let Some(reason) = crate::domain::mobile_task_reason(task) {
            return Err(reason.to_owned());
        }
        let id = text(task, "activityId")?;
        let mut activity = self.refresh(id).await?;
        check_activity(&activity)?;
        let current = activity["tasks"]
            .as_array()
            .and_then(|ts| ts.iter().find(|t| t["id"] == task["taskId"]))
            .cloned()
            .ok_or("任务已更新，请重新扫描")?;
        if let Some(reason) = crate::domain::mobile_task_reason(&current) {
            return Err(reason.to_owned());
        }
        if current["clickReward"] != task["clickReward"] {
            return Err("任务类型或抽奖奖励已变化，请重新扫描".to_owned());
        }
        if current["status"] != 3 {
            // 与旧 runner 一致，计时达标后允许报告仍处于 status=1 的任务；
            // 部分活动只有 reportTaskFinish 后才更新状态，不能强制等待 status=2。
            if current["status"] != 1 && current["status"] != 2 {
                return Err("任务状态已变化，请重新扫描".to_owned());
            }
            let before_tickets = tickets(&activity)?;
            self.mutation(
                Mutation::Claim,
                json!({"activityId":id,"taskId":task["taskId"]}),
            )
            .await?;
            let name = task["activityName"].as_str().unwrap_or(id);
            let title = current["title"].as_str().unwrap_or("");
            activity = self.refresh(id).await.map_err(|error| {
                format!("已提交「{title}」的领取请求，但核对失败：{error}。请在官方活动页核对结果")
            })?;
            let confirmed = activity["tasks"]
                .as_array()
                .and_then(|ts| ts.iter().find(|t| t["id"] == task["taskId"]));
            if !claim_confirmed(confirmed, &current, before_tickets, tickets(&activity)?) {
                self.change(|r| r["pending"] = json!({"kind":"claim-reconcile","activityId":id,"taskId":task["taskId"],"startedAt":now_ms()})).await?;
                return Err(format!(
                    "「{name}」的「{title}」领取后状态未更新，已暂停，请到官方页面核对"
                ));
            }
            self.change(|r| r["pending"] = Value::Null).await?;
            self.log(format!("已领取：{name} / {title}"), "info")
                .await?;
        }
        self.draw_tickets(id, activity).await
    }
    async fn draw_tickets(&self, id: &str, mut activity: Value) -> Result<(), String> {
        self.assert_running().await?;
        let budget = tickets(&activity)?.min(50);
        for _ in 0..budget {
            self.assert_running().await?;
            check_activity(&activity)?;
            let before = tickets(&activity)?;
            if before == 0 {
                break;
            }
            let draw = self
                .mutation(
                    Mutation::Draw,
                    json!({"activityId":id,"activityName":activity["name"],"beforeTickets":before}),
                )
                .await?;
            if !draw["inventoryDetailId"].is_null() {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let result = self
                    .service
                    .lock()
                    .await
                    .prize(id, &draw["inventoryDetailId"])
                    .await;
                match result {
                    Ok(detail) => {
                        self.change(|r| {
                            if let Some(record) =
                                r["results"].as_array_mut().and_then(|rs| rs.last_mut())
                            {
                                if !prize_name(&detail).is_empty() {
                                    record["prizeName"] = json!(prize_name(&detail));
                                }
                                record["detail"] = detail;
                            }
                        })
                        .await?
                    }
                    Err(_) => {
                        self.log(
                            "抽奖成功，奖品详情暂未返回，可到活动页“我的奖励”查看",
                            "warn",
                        )
                        .await?
                    }
                }
            }
            self.log(
                format!("完成抽奖：{}", activity["name"].as_str().unwrap_or(id)),
                "info",
            )
            .await?;
            // 刷新失败与次数未下降同样保守处理，避免下次开始重复花费未知次数。
            let refreshed = self.refresh(id).await;
            let verified = refreshed
                .as_ref()
                .ok()
                .and_then(|a| tickets(a).ok())
                .is_some_and(|n| n < before);
            if !verified {
                self.change(|r| r["pending"] = json!({"kind":"draw-reconcile","activityId":id,"beforeTickets":before,
                    "inventoryDetailId":draw["inventoryDetailId"],"startedAt":now_ms()})).await?;
                return Err(
                    "抽奖返回后剩余次数未确认，已暂停，请在官方页面核对奖品和次数".to_owned(),
                );
            }
            self.change(|r| r["pending"] = Value::Null).await?;
            activity = refreshed?;
        }
        Ok(())
    }

    async fn shutdown_command(&self, args: &'static [&'static str]) -> Result<(), String> {
        #[cfg(test)]
        {
            self.shutdown_commands.lock().unwrap().push(args);
            Ok(())
        }
        #[cfg(all(windows, not(test)))]
        {
            let system_root = std::env::var_os("SystemRoot").ok_or("无法定位 Windows 系统目录")?;
            let output = tokio::process::Command::new(
                std::path::PathBuf::from(system_root).join("System32/shutdown.exe"),
            )
            .args(args)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .output()
            .await
            .map_err(|e| format!("调用 shutdown.exe 失败：{e}"))?;
            if args == ["/a"]
                && output.status.code()
                    == Some(windows_sys::Win32::Foundation::ERROR_NO_SHUTDOWN_IN_PROGRESS as i32)
            {
                return Ok(());
            }
            if !output.status.success() {
                return Err(format!(
                    "shutdown.exe 返回 {}：{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Ok(())
        }
        #[cfg(all(not(windows), not(test)))]
        Err("自动关机仅支持 Windows".into())
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("参数 {key} 无效"))
}
fn group_seconds(tasks: &[Value]) -> f64 {
    tasks
        .iter()
        .map(|task| task["seconds"].as_f64().unwrap())
        .fold(0.0, f64::max)
}

fn group_game(group: &Value) -> Result<(i64, i64), String> {
    let id = group["gameId"].as_i64().ok_or("游戏编号无效")?;
    let platform = group["platformId"]
        .as_i64()
        .unwrap_or(crate::domain::PC_PLATFORM);
    Ok((id, platform))
}

fn tickets(activity: &Value) -> Result<u64, String> {
    activity["tickets"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= 1_000_000.0)
        .map(|n| n as u64)
        .ok_or_else(|| "抽奖次数格式异常，请在官方页面核对".to_owned())
}
fn check_activity(activity: &Value) -> Result<(), String> {
    // 与计划器共享日期转换，避免数字字符串在执行阶段绕过截止检查。
    let now = now_ms() as f64;
    if activity["isOver"] == true || crate::domain::js_number(activity.get("endTime")) <= now {
        return Err("活动已经结束".to_owned());
    }
    if crate::domain::js_number(activity.get("startTime")) > now {
        return Err("活动尚未开始".to_owned());
    }
    Ok(())
}
fn claim_confirmed(
    confirmed: Option<&Value>,
    previous: &Value,
    before_tickets: u64,
    after_tickets: u64,
) -> bool {
    let Some(confirmed) = confirmed else {
        return false;
    };
    confirmed["status"] == 3
        || after_tickets > before_tickets
        || previous["finishCount"]
            .as_u64()
            .zip(confirmed["finishCount"].as_u64())
            .is_some_and(|(before, after)| after > before)
}

fn prize_name(value: &Value) -> &str {
    ["rightsName", "awardName", "name", "prizeName"]
        .iter()
        .find_map(|key| value[key].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("")
}
fn membership_duration(seconds: i64) -> String {
    if seconds == 0 {
        return "0 小时".to_owned();
    }
    [
        (seconds / 86_400, "天"),
        (seconds / 3600 % 24, "小时"),
        (seconds / 60 % 60, "分钟"),
        (seconds % 60, "秒"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}"))
    .collect::<Vec<_>>()
    .join(" ")
}

fn membership_earned_seconds(before: i64, after: i64) -> i64 {
    after.saturating_sub(before).max(0).saturating_add(500) / 1000
}

fn membership_prize_seconds(result: &Value) -> Option<i64> {
    static DURATION: OnceLock<Regex> = OnceLock::new();
    let duration = DURATION.get_or_init(|| {
        Regex::new(r"(\d+)\s*(天|日|小时|时|分钟|分)").expect("会员奖品时长正则无效")
    });
    let name = result["prizeName"]
        .as_str()
        .filter(|name| name.contains("会员"))?;
    let seconds = duration
        .captures_iter(name)
        .try_fold(0_i64, |total, capture| {
            let value = capture[1].parse::<i64>().ok()?;
            let multiplier = match &capture[2] {
                "天" | "日" => 86_400,
                "小时" | "时" => 3_600,
                "分钟" | "分" => 60,
                _ => return None,
            };
            total.checked_add(value.checked_mul(multiplier)?)
        })?;
    (seconds > 0).then_some(seconds)
}

fn granted_id(result: &Value) -> Option<String> {
    let id = &result["inventoryDetailId"];
    (result["detail"]["grantStatus"] == 1
        && (id.is_number() || id.as_str().is_some_and(|s| !s.is_empty())))
    .then(|| crate::domain::value_id(id))
}

fn confirmed_prize_seconds(results: &[Value]) -> i64 {
    let mut ids = HashSet::new();
    results
        .iter()
        .filter(|result| {
            if result["activityId"] == "anniversary" {
                return true;
            }
            granted_id(result).is_some_and(|id| ids.insert(id))
        })
        .filter_map(membership_prize_seconds)
        .fold(0, i64::saturating_add)
}

fn import_legacy_membership_history(
    events: &[u8],
    results: &[Value],
    existing: &[Value],
) -> Vec<Value> {
    let prefix = "活动完成！你本次运行共获得 ";
    let suffix = " 小时会员时长";
    let mut history = Vec::new();
    let mut started = None;
    let mut gaps = Vec::new();
    for line in events.split(|&byte| byte == b'\n') {
        if line.is_empty() || line == b"\r" {
            continue;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            // 日志可能在断电时只写入半行，不能跨过损坏的记录推断轮次。
            started = None;
            continue;
        };
        let Some(message) = event["message"].as_str() else {
            continue;
        };
        let Some(time) = event["time"]
            .as_i64()
            .filter(|time| (0..=253_402_271_999_999).contains(time))
        else {
            continue;
        };
        // 旧版正常结束也可能没有时长摘要。只补有明确起止且没有结算记录的轮次。
        if message.starts_with("开始执行 ") && message.ends_with(" 组游戏任务") {
            started = Some(time);
        } else if message.starts_with(prefix) || message.starts_with("开始连接") {
            started = None;
        } else if event["level"] == "error" || message.starts_with("本轮执行结束") {
            if let Some(start) = started.take() {
                let span = start..=time;
                if !existing
                    .iter()
                    .any(|record| span.contains(&record["time"].as_i64().unwrap()))
                {
                    gaps.push(span);
                }
            }
        }
        if !existing.is_empty() {
            continue;
        }
        let Some(duration) = message
            .strip_prefix(prefix)
            .and_then(|text| text.strip_suffix(suffix))
        else {
            continue;
        };
        let (days, hours) = match duration.split_once(" 天 ") {
            Some((days, hours)) => (days.parse::<i64>().ok(), hours.parse::<i64>().ok()),
            None => (Some(0), duration.parse::<i64>().ok()),
        };
        let Some(seconds) = days
            .zip(hours)
            .filter(|(days, hours)| *days >= 0 && *hours >= 0 && (*days == 0 || *hours < 24))
            .and_then(|(days, hours)| days.checked_mul(24)?.checked_add(hours)?.checked_mul(3600))
        else {
            continue;
        };
        history.push(json!({
            "time": time,
            "membershipSeconds": seconds,
            "accelerationSeconds": null,
        }));
    }
    let legacy_prizes = history.is_empty() && existing.is_empty();
    if legacy_prizes || !gaps.is_empty() {
        let missing = |time| gaps.iter().any(|span| span.contains(&time));
        let mut seen: HashSet<_> = results
            .iter()
            .filter(|result| {
                !legacy_prizes && result["time"].as_i64().is_some_and(|time| !missing(time))
            })
            .filter_map(granted_id)
            .collect();
        for result in results {
            let Some(time) = result["time"]
                .as_i64()
                .filter(|time| (0..=253_402_271_999_999).contains(time))
            else {
                continue;
            };
            let Some(seconds) = membership_prize_seconds(result) else {
                continue;
            };
            if legacy_prizes {
                let grant = &result["detail"]["grantStatus"];
                if !grant.is_null() && *grant != 1 {
                    continue;
                }
                if let Some(id) = result.get("inventoryDetailId").filter(|v| !v.is_null()) {
                    if !seen.insert(crate::domain::value_id(id)) {
                        continue;
                    }
                }
            } else if !missing(time) || !granted_id(result).is_some_and(|id| seen.insert(id)) {
                continue;
            }
            history.push(json!({
                "time": time,
                "membershipSeconds": seconds,
                "accelerationSeconds": null,
            }));
        }
    }
    history
}

fn restore_run(saved: Value) -> Result<Value, String> {
    if !saved.is_object() {
        return Err("运行记录格式无效，请检查 run.json".to_owned());
    }
    let mut run = json!({"status":"idle","logs":[],"results":[],"durationHistory":[],"pending":null,"group":null,"elapsed":0,
        "acceleratedSecondsTotal":0,"ownedGameId":null,"cleanupError":null});
    run.as_object_mut()
        .unwrap()
        .extend(saved.as_object().unwrap().clone());
    if !run["ownedGameId"].is_null() {
        let id = crate::backend::positive_integer(&run["ownedGameId"])
            .or_else(|| {
                run["ownedGameId"]
                    .as_str()?
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
            })
            .ok_or("运行记录的遗留游戏编号无效，请检查 run.json 中的 ownedGameId")?;
        run["ownedGameId"] = json!(id);
    }
    if !run["logs"].is_array() || !run["results"].is_array() || !run["durationHistory"].is_array() {
        return Err("运行记录的日志、奖品或时长格式无效".to_owned());
    }
    let valid_seconds = |value: &Value| {
        value
            .as_f64()
            .is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0)
    };
    if !valid_seconds(&run["acceleratedSecondsTotal"])
        || !run["durationHistory"].as_array().is_some_and(|history| {
            history.iter().all(|record| {
                record["time"].as_i64().is_some()
                    && valid_seconds(&record["membershipSeconds"])
                    && (record["accelerationSeconds"].is_null()
                        || valid_seconds(&record["accelerationSeconds"]))
            })
        })
    {
        return Err("运行记录的时长数据无效".to_owned());
    }
    if matches!(
        run["status"].as_str(),
        Some("running" | "stopping" | "starting")
    ) {
        run["status"] = json!("interrupted");
        run["message"] = json!("上次运行中断；重新运行会核对服务器状态，并从零保守计时。");
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_contract_matches_rust_actions_and_payload_examples() {
        let actions: HashSet<_> = crate::ipc::ENGINE_ACTIONS
            .iter()
            .chain(crate::ipc::SERVICE_ACTIONS)
            .copied()
            .collect();
        let contract = ipc_contract().as_object().unwrap();
        assert_eq!(
            actions.len(),
            crate::ipc::ENGINE_ACTIONS.len() + crate::ipc::SERVICE_ACTIONS.len()
        );
        assert_eq!(actions, contract.keys().map(String::as_str).collect());
        for (action, schema) in contract {
            assert!(
                contract_valid(&schema["valid"], schema),
                "valid payload rejected for {action}"
            );
            assert!(
                !contract_valid(&schema["invalid"], schema),
                "invalid payload accepted for {action}"
            );
        }
    }

    #[test]
    fn completion_message_reports_only_confirmed_membership_extension() {
        let started_at = 1_000_000;
        let before = started_at + 10 * 86_400_000;
        for (delta, expected, text) in [
            (49 * 3_600_000, 49 * 3600, "2 天 1 小时"),
            (3_599_999, 3600, "1 小时"),
            (1_800_000, 1800, "30 分钟"),
            (5_400_000, 5400, "1 小时 30 分钟"),
            (-1_000, 0, "0 小时"),
        ] {
            let seconds = membership_earned_seconds(before, before + delta);
            assert_eq!(seconds, expected);
            assert_eq!(membership_duration(seconds), text);
        }
    }

    #[test]
    fn legacy_membership_logs_import_without_inventing_acceleration_time() {
        let events = [
            json!({"time":1_767_000_000_000_i64,"message":"活动完成！你本次运行共获得 2 天 1 小时会员时长"}).to_string(),
            json!({"time":1_767_000_000_100_i64,"message":"开始加速 测试游戏"}).to_string(),
            json!({"time":1_767_000_000_200_i64,"message":"活动完成！你本次运行共获得 0 小时会员时长"}).to_string(),
        ]
        .join("\n");
        assert_eq!(
            Value::Array(import_legacy_membership_history(
                events.as_bytes(),
                &[json!({"time":1_767_000_000_300_i64,"prizeName":"全平台会员99小时"})],
                &[],
            )),
            json!([
                {"time":1_767_000_000_000_i64,"membershipSeconds":49 * 3600,"accelerationSeconds":null},
                {"time":1_767_000_000_200_i64,"membershipSeconds":0,"accelerationSeconds":null}
            ])
        );
    }

    #[test]
    fn legacy_membership_prizes_are_used_when_completion_summaries_are_missing() {
        let results = [
            json!({"time":1_767_000_000_000_i64,"prizeName":"全平台会员3小时"}),
            json!({"time":1_767_000_000_100_i64,"prizeName":"3小时全平台会员"}),
            json!({"time":1_767_000_000_200_i64,"prizeName":"游戏道具1小时"}),
            json!({"time":1_767_000_000_300_i64,"prizeName":"会员权益"}),
            json!({"time":1_767_000_000_400_i64,"prizeName":"全平台会员3小时","detail":{"grantStatus":0}}),
        ];
        assert_eq!(
            Value::Array(import_legacy_membership_history(b"", &results, &[])),
            json!([
                {"time":1_767_000_000_000_i64,"membershipSeconds":10_800,"accelerationSeconds":null},
                {"time":1_767_000_000_100_i64,"membershipSeconds":10_800,"accelerationSeconds":null}
            ])
        );
    }

    #[tokio::test]
    async fn backfills_only_granted_rewards_for_unrecorded_rounds_once() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let reward = |time: i64, id: i64, status: i64| {
            json!({"time":time,"inventoryDetailId":id,
            "prizeName":"全平台会员3小时","detail":{"grantStatus":status}})
        };
        let history = json!([{"time":5,"membershipSeconds":10800,"accelerationSeconds":null},
            {"time":35,"membershipSeconds":7200,"accelerationSeconds":60.5}]);
        let pending = json!({"kind":"draw-reconcile","activityId":"a"});
        let results = json!([
            reward(5, 1, 1),
            reward(8, 7, 1),
            reward(11, 5, 1),
            reward(12, 1, 1),
            reward(13, 2, 1),
            reward(14, 2, 1),
            reward(15, 3, 0),
            reward(24, 4, 1),
            reward(33, 5, 1),
            reward(42, 6, 1)
        ]);
        storage
            .write(
                "run.json",
                &json!({"durationHistory":history,"pending":pending,"results":results}),
            )
            .await
            .unwrap();
        for (time, level, message) in [
            (1, "info", "开始执行 1 组游戏任务"),
            (6, "error", STOPPED),
            (7, "info", "开始执行 1 组游戏任务"),
            (9, "info", "本轮执行结束，请查看任务与奖品记录"),
            (10, "info", "开始执行 2 组游戏任务"),
            (16, "info", "应用更新（当前版本）：没有更新的正式版本"),
            (17, "error", STOPPED),
            (20, "info", "开始执行 3 组游戏任务"),
            (26, "error", "活动详情缺少 activeInfo"),
            (30, "info", "开始执行 1 组游戏任务"),
            (36, "info", "活动完成！你本次运行共获得 2 小时会员时长"),
            (40, "info", "开始执行 1 组游戏任务"),
        ] {
            storage
                .log(&json!({"time":time,"level":level,"message":message}))
                .await
                .unwrap();
        }
        let log_path = storage.dir().join("events.jsonl");
        let mut events = std::fs::read(&log_path).unwrap();
        events.extend_from_slice(b"{\"message\":\"\xe4");
        std::fs::write(&log_path, &events).unwrap();
        for _ in 0..2 {
            let engine = fixture(&Mock::new(3, 0), storage.clone()).await;
            let run = &engine.snapshot().await["run"];
            assert_eq!(run["pending"], pending);
            assert_eq!(run["results"], results);
            assert_eq!(
                run["durationHistory"],
                json!([history[0],
                {"time":8,"membershipSeconds":10800,"accelerationSeconds":null},
                {"time":13,"membershipSeconds":10800,"accelerationSeconds":null},
                {"time":24,"membershipSeconds":10800,"accelerationSeconds":null},history[1]])
            );
        }
        assert_eq!(std::fs::read(log_path).unwrap(), events);
    }

    #[tokio::test]
    async fn persists_empty_legacy_history_reconciliation() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 0);
        Engine::new(Box::new(MockService(mock)), storage.clone(), 0)
            .await
            .unwrap();
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["rewardHistoryReconciled"], true);
    }

    #[test]
    fn execution_dates_match_planner_numeric_string_semantics() {
        let now = now_ms();
        for string_dates in [false, true] {
            let date = |time: i64| {
                if string_dates {
                    json!(time.to_string())
                } else {
                    json!(time)
                }
            };
            assert!(check_activity(
                &json!({"startTime":date(now - 60_000),"endTime":date(now + 60_000)})
            )
            .is_ok());
            assert!(check_activity(
                &json!({"startTime":date(now + 60_000),"endTime":date(now + 120_000)})
            )
            .is_err());
            assert!(check_activity(&json!({"endTime":date(now - 60_000)})).is_err());
        }
        assert!(check_activity(&json!({})).is_ok());
        assert!(check_activity(&json!({"endTime":null})).is_err());
        assert!(check_activity(&json!({"endTime":"invalid date"})).is_ok());
        assert!(check_activity(&json!({"isOver":true})).is_err());
    }

    #[test]
    fn restores_saved_state_and_marks_interrupted_runs() {
        let saved = json!({
            "status":"running", "day":"2026-11-08", "pending":null,
            "ownedGameId":42, "logs":[], "results":[], "message":"执行中",
            "durationHistory":[{"time":1,"membershipSeconds":3600,"accelerationSeconds":12.5}],
            "acceleratedSecondsTotal":12.5
        });
        let restored = restore_run(saved).unwrap();
        assert_eq!(restored["status"], "interrupted");
        assert_eq!(restored["durationHistory"][0]["membershipSeconds"], 3600);
        assert_eq!(restored["acceleratedSecondsTotal"], 12.5);
        assert_eq!(restored["ownedGameId"], 42);
        assert_eq!(
            restore_run(json!({"ownedGameId":"42"})).unwrap()["ownedGameId"],
            42
        );
        assert!(restore_run(json!({"ownedGameId":42.5})).is_err());
        assert_eq!(
            restored["message"],
            "上次运行中断；重新运行会核对服务器状态，并从零保守计时。"
        );

        let stopped = restore_run(json!({"status":"stopping","logs":[],"results":[]})).unwrap();
        assert_eq!(stopped["status"], "interrupted");
        let completed = restore_run(json!({"status":"completed","logs":[],"results":[]})).unwrap();
        assert_eq!(completed["status"], "completed");
        assert!(restore_run(json!({"logs":[],"results":[],"durationHistory":null})).is_err());
        assert!(
            restore_run(json!({"logs":[],"results":[],"durationHistory":[{"time":1}]})).is_err()
        );
    }

    #[test]
    fn claim_requires_claimed_status_or_a_verified_increase() {
        let previous = json!({"finishCount":1});
        let confirmed = json!({"status":2,"finishCount":1});
        assert!(claim_confirmed(Some(&confirmed), &previous, 1, 2));
        assert!(!claim_confirmed(Some(&confirmed), &previous, 1, 1));
        assert!(!claim_confirmed(Some(&confirmed), &previous, 2, 1));
        assert!(!claim_confirmed(Some(&confirmed), &json!({}), 0, 0));
        assert!(claim_confirmed(
            Some(&json!({"status":2,"finishCount":2})),
            &previous,
            0,
            0
        ));
        assert!(claim_confirmed(Some(&json!({"status":3})), &previous, 0, 0));
        assert!(!claim_confirmed(
            Some(&json!({"status":2})),
            &json!({}),
            0,
            0
        ));
        assert!(!claim_confirmed(None, &previous, 0, 1));
    }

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
            Ok(serde_json::from_value(page).unwrap())
        }
        async fn anniversary_ipc(&mut self, command: &str, data: Value) -> Result<Value, ApiError> {
            let mut fixture = self.0.data.lock().unwrap();
            let api = data["api"].as_str().unwrap_or(command);
            fixture.events.push(api.to_owned());
            if api == "anniversaryV2.winterSale.task.claim" {
                assert_eq!(data["data"]["taskId"], "007");
            }
            if let Some(error) = &fixture.claim_error {
                return Err(error.clone());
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
            data.acceleration =
                json!({"active":true,"gameId":id,"areaId":area,"platformId":platform});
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
                data.activity["tickets"] = json!(0);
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
        engine
            .change(|r| r["day"] = json!(day_key(now_ms())))
            .await
            .unwrap();
        engine
    }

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
            pages.push_back(page.clone());
            page["winter"]["tasks"][0]["status"] = json!(3);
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
                "stop",
                "anniversaryV2.winterSale.task.claim",
                "anniversaryV2.winterSale.draw",
                "anniversaryV2.winterSale.draw",
                "membership",
                "membership",
                "membership"
            ]
        );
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
                AnniversaryOptions::parse(json!({"voice":"仅本次提交的文字","draw":false}))
                    .unwrap();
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
                let task = json!({"activityId":"a","taskId":"mobile-202","title":"旧队列任务",
                    "seconds":2,"status":status,"manual":true});
                let group =
                    json!({"gameId":42,"gameName":"Warframe","platformId":6,"tasks":[task]});
                let (pending, verified) = engine.prepare_group(&group).await.unwrap();
                assert!(pending.is_empty());
                assert!(!verified);
                assert_eq!(
                    engine.collect(&task).await.unwrap_err(),
                    "这是手机端加速任务，PC 客户端不计入"
                );
                let snapshot = engine.snapshot().await;
                assert_eq!(snapshot["run"]["elapsed"], 0);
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

    #[tokio::test]
    async fn pending_survives_legacy_cache_loading_and_blocks_resubmission() {
        for kind in ["claim", "claim-reconcile"] {
            let root = tempfile::tempdir().unwrap();
            let storage = Storage::new(root.path().to_owned()).unwrap();
            let pending =
                json!({"kind":kind,"activityId":"a","taskId":"mobile-202","startedAt":123});
            let saved = json!({"status":"running","day":day_key(now_ms()),"pending":pending,
                "ownedGameId":42,"logs":[{"message":"移动奖励结果待核对"}],
                "results":[{"prizeName":"旧 PC 奖品"}]});
            storage.write("run.json", &saved).await.unwrap();
            storage
                .write(
                    "activities.json",
                    &json!({"entries":[{"activeLink":crate::domain::public_url("a")}],
                    "activities":[{"id":"a","tickets":0,"tasks":[
                        {"id":"mobile-202","type":7,"status":2,"finishCount":4,"title":"旧奖励",
                            "supported":true,"seconds":2,"sharedAcceleration":"warframe-pc"}
                    ]}]}),
                )
                .await
                .unwrap();
            storage
                .write(
                    "mappings.json",
                    &json!({"a:mobile-202":{"gameId":42,"manual":true,"seconds":2}}),
                )
                .await
                .unwrap();
            let backend = Backend::new(storage.clone(), 9222, root.path().join("unused.exe"))
                .await
                .unwrap();
            let engine = Engine::new(Box::new(backend), storage.clone(), 0)
                .await
                .unwrap();
            let snapshot = engine.snapshot().await;
            assert_eq!(snapshot["activities"][0]["tasks"][0]["supported"], true);
            assert_eq!(
                snapshot["activities"][0]["tasks"][0]["sharedAcceleration"],
                "warframe-pc"
            );
            assert_eq!(snapshot["activities"][0]["tasks"][0]["id"], "mobile-202");
            assert_eq!(snapshot["activities"][0]["tasks"][0]["status"], 2);
            assert_eq!(snapshot["activities"][0]["tasks"][0]["finishCount"], 4);
            assert_eq!(snapshot["plan"]["groups"].as_array().unwrap().len(), 1);
            assert_eq!(snapshot["plan"]["totalSeconds"], 0);
            assert_eq!(snapshot["mappings"]["a:mobile-202"]["gameId"], 42);
            assert_eq!(snapshot["run"]["status"], "interrupted");
            assert_eq!(snapshot["run"]["pending"], pending);
            assert_eq!(snapshot["run"]["ownedGameId"], 42);
            assert_eq!(snapshot["run"]["logs"], saved["logs"]);
            assert_eq!(snapshot["run"]["results"], saved["results"]);
            assert!(engine
                .dispatch(
                    crate::ipc::START,
                    json!({"ids":["a"],"autoClickTasks":false}),
                )
                .await
                .unwrap_err()
                .contains("待核对"));
            assert_eq!(engine.snapshot().await["run"]["pending"], pending);
            let persisted = storage.read("run.json", Value::Null).await.unwrap();
            assert_eq!(persisted["status"], "interrupted");
            assert_eq!(persisted["pending"], pending);
            assert_eq!(persisted["rewardHistoryReconciled"], true);
        }
    }

    #[tokio::test]
    async fn repeated_connection_failures_are_visible_and_persisted_with_startup_phases() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let backend = Backend::new(storage.clone(), port, root.path().join("biubiu.exe"))
            .await
            .unwrap();
        let engine = Engine::new(Box::new(backend), storage.clone(), port)
            .await
            .unwrap();
        for _ in 0..2 {
            let error = engine.dispatch("connect", json!({})).await.unwrap_err();
            assert!(error.contains("请选择实际存在"), "{error}");
        }
        let snapshot = engine.snapshot().await;
        let logs = snapshot["run"]["logs"].as_array().unwrap();
        assert_eq!(
            logs.iter()
                .filter(|log| log["message"] == "开始连接 biubiu 客户端")
                .count(),
            2
        );
        assert_eq!(logs.iter().filter(|log| log["level"] == "error").count(), 2);
        assert_eq!(
            storage.read("run.json", Value::Null).await.unwrap()["logs"],
            snapshot["run"]["logs"]
        );
        let events = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
        let events: Vec<Value> = events
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| event["phase"] == "launch")
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["level"] == "error")
                .count(),
            2
        );
        assert!(!engine.has_operation());
    }

    #[tokio::test]
    async fn app_settings_save_while_running_without_changing_client_state_and_reload() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(2, 0);
        let engine = fixture(&mock, storage.clone()).await;
        assert_eq!(engine.close_behavior(), CloseBehavior::Background);
        assert_eq!(
            engine.snapshot().await["appSettings"]["shutdownAfterCompletion"],
            false
        );
        let client_settings = json!({"executablePath":"biubiu.exe","debugPort":9333});
        storage
            .write("settings.json", &client_settings)
            .await
            .unwrap();
        engine.busy.store(true, Ordering::SeqCst);
        let settings = json!({"shutdownAfterCompletion":true,"closeBehavior":"exit"});
        engine
            .dispatch("app-settings", settings.clone())
            .await
            .unwrap();
        assert_eq!(engine.snapshot().await["appSettings"], settings);
        assert_eq!(engine.close_behavior(), CloseBehavior::Exit);
        assert!(mock.events().is_empty());
        assert_eq!(
            storage.read("settings.json", Value::Null).await.unwrap(),
            client_settings
        );
        assert_eq!(
            storage
                .read("app-settings.json", Value::Null)
                .await
                .unwrap(),
            settings
        );
        for invalid in [
            json!({"shutdownAfterCompletion":"true","closeBehavior":"exit"}),
            json!({"shutdownAfterCompletion":true,"closeBehavior":"unknown"}),
        ] {
            assert!(engine.dispatch("app-settings", invalid).await.is_err());
            assert_eq!(engine.snapshot().await["appSettings"], settings);
        }
        let restored = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .unwrap();
        assert_eq!(restored.snapshot().await["appSettings"], settings);
        assert_eq!(restored.close_behavior(), CloseBehavior::Exit);
    }

    #[tokio::test]
    async fn cleanup_failure_does_not_report_successful_completion() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        mock.data.lock().unwrap().stop_failures = 1;
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        engine
            .change(|r| r["ownedGameId"] = json!(42))
            .await
            .unwrap();
        assert!(!execute(&engine).await);
        assert_eq!(engine.snapshot().await["run"]["status"], "error");
        assert_eq!(engine.snapshot().await["run"]["ownedGameId"], 42);
    }

    #[tokio::test]
    async fn settings_save_updates_snapshot_storage_and_the_task_lease_port() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("biubiu.exe");
        std::fs::write(&exe, b"fixture").unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage
            .write(
                "activities.json",
                &json!({"entries":[],"activities":[{"id":"a","tasks":[]}]}),
            )
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let old_port = if port == 9222 { 9223 } else { 9222 };
        storage
            .write(
                "run.json",
                &json!({"ownedGameId":42.0,"cleanupError":"旧端口失效","pending":{"kind":"claim"}}),
            )
            .await
            .unwrap();
        let backend = Backend::new(storage.clone(), old_port, exe.clone())
            .await
            .unwrap();
        let engine = Engine::new(Box::new(backend), storage.clone(), old_port)
            .await
            .unwrap();
        let payload = json!({"executablePath":exe,"debugPort":port});
        for input in [json!({"gameId":42}), json!({"gameId":43,"confirmed":true})] {
            assert!(engine.dispatch("release-owned", input).await.is_err());
        }
        engine
            .dispatch("release-owned", json!({"gameId":42,"confirmed":true}))
            .await
            .unwrap();
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert!(saved["ownedGameId"].is_null() && saved["cleanupError"].is_null());
        assert_eq!(saved["pending"]["kind"], "claim");
        assert!(engine
            .dispatch("client-settings", payload.clone())
            .await
            .is_err());
        engine
            .dispatch("reconcile", json!({"confirmed":true}))
            .await
            .unwrap();
        engine
            .dispatch("client-settings", payload.clone())
            .await
            .unwrap();
        assert_eq!(engine.port.load(Ordering::SeqCst), port);
        assert_eq!(engine.snapshot().await["clientSettings"], payload);
        assert_eq!(
            storage.read("settings.json", Value::Null).await.unwrap(),
            payload
        );
        let _lease = Lease::acquire(port).unwrap();
        let error = engine
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .unwrap_err();
        assert!(error.contains("另一份 AutoBiubiu"), "{error}");
        assert!(!engine.busy.load(Ordering::SeqCst));
        // 被租约拦截，未运行队列、连接端口或启动模拟可执行文件。
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn settings_cannot_change_during_running_pending_owned_or_another_operation() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let payload = json!({"executablePath":"missing.exe","debugPort":9333});
        engine.busy.store(true, Ordering::SeqCst);
        assert!(engine
            .dispatch("client-settings", payload.clone())
            .await
            .unwrap_err()
            .contains("请先停止任务"));
        engine.busy.store(false, Ordering::SeqCst);
        engine
            .change(|r| r["pending"] = json!({"kind":"claim"}))
            .await
            .unwrap();
        assert!(engine
            .dispatch("client-settings", payload.clone())
            .await
            .unwrap_err()
            .contains("请先核对"));
        engine
            .change(|r| {
                r["pending"] = Value::Null;
                r["ownedGameId"] = json!(42);
            })
            .await
            .unwrap();
        assert!(engine
            .dispatch("client-settings", payload.clone())
            .await
            .unwrap_err()
            .contains("请先核对"));
        engine
            .change(|r| r["ownedGameId"] = Value::Null)
            .await
            .unwrap();
        let _gate = engine.gate.lock().await;
        assert!(engine
            .dispatch("client-settings", payload)
            .await
            .unwrap_err()
            .contains("正在处理请求"));
        assert!(!root.path().join("settings.json").exists());
        assert_eq!(engine.port.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn delayed_prize_detail_preserves_the_draw_on_success_and_failure() {
        for success in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let storage = Storage::new(root.path().to_owned()).unwrap();
            let mock = Mock::new(3, 1);
            {
                let mut data = mock.data.lock().unwrap();
                data.membership = json!({"expiresAt":now_ms() - 600_000});
                data.renew_on_draw = Some(now_ms() + 3_600_000);
                data.prize_detail = Some(if success {
                    Ok(json!({"awardName":"会员1小时", "grantStatus":1}))
                } else {
                    Err("详情暂不可用".to_owned())
                });
            }
            let engine = fixture(&mock, storage.clone()).await;
            engine
                .change(|run| run["startedAt"] = json!(now_ms() - 300_000))
                .await
                .unwrap();
            let start = Instant::now();
            assert!(execute(&engine).await);
            assert!(start.elapsed() >= Duration::from_millis(1200));
            let saved = storage.read("run.json", Value::Null).await.unwrap();
            assert_eq!(
                saved["durationHistory"][0]["membershipSeconds"],
                if success { 3600 } else { 0 }
            );
            assert!(saved["pending"].is_null());
            assert_eq!(saved["results"].as_array().unwrap().len(), 1);
            let record = &saved["results"][0];
            assert_eq!(record["inventoryDetailId"], "0042");
            assert_eq!(
                record["prizeName"],
                if success {
                    "会员1小时"
                } else {
                    "测试奖品"
                }
            );
            assert_eq!(record["detail"]["grantStatus"] == 1, success);
            assert_eq!(mock.events().iter().filter(|e| *e == "prize").count(), 1);
        }
    }

    #[tokio::test]
    async fn stopping_before_send_removes_only_the_unsent_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(2, 0);
        let engine = fixture(&mock, storage.clone()).await;
        engine.busy.store(true, Ordering::SeqCst);
        let client = engine.service.lock().await;
        let claim = {
            let engine = engine.clone();
            tokio::spawn(async move {
                engine
                    .mutation(Mutation::Claim, json!({"activityId":"a","taskId":1}))
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while engine.run.lock().await["pending"].is_null() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        engine.dispatch("stop", json!({})).await.unwrap();
        drop(client);
        assert_eq!(claim.await.unwrap().unwrap_err(), STOPPED);
        assert!(mock.events().is_empty());
        assert!(engine.run.lock().await["pending"].is_null());
        assert!(storage.read("run.json", Value::Null).await.unwrap()["pending"].is_null());
    }

    #[tokio::test]
    async fn queue_claims_ready_task_draws_and_publishes_connection() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        assert!(execute(&engine).await);
        let snapshot = engine.snapshot().await;
        assert_eq!(snapshot["authenticated"], true);
        assert_eq!(snapshot["run"]["status"], "completed");
        assert!(snapshot["run"]["pending"].is_null());
        assert_eq!(snapshot["run"]["results"][0]["prizeName"], "测试奖品");
        assert_eq!(mock.events().iter().filter(|e| *e == "claim").count(), 1);
        assert_eq!(mock.events().iter().filter(|e| *e == "draw").count(), 1);
        assert!(!mock.events().iter().any(|e| e == "start"));
    }

    #[tokio::test]
    async fn claim_pending_requires_a_saved_request_and_survives_timeout_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(2, 0);
        mock.data.lock().unwrap().claim_error = Some(ApiError {
            message: "模拟领取超时".to_owned(),
            definitive: false,
        });
        let engine = fixture(&mock, storage.clone()).await;
        let path = root.path().join("run.json");
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();
        assert!(engine
            .mutation(Mutation::Claim, json!({"activityId":"a","taskId":1}))
            .await
            .is_err());
        assert!(engine.log("写入失败", "error").await.is_err());
        assert!(mock.events().is_empty());
        assert_eq!(
            engine.snapshot().await["run"],
            serde_json::from_slice::<Value>(&saved).unwrap()
        );
        std::fs::write(path, saved).unwrap();
        assert!(!execute(&engine).await);
        assert_eq!(engine.snapshot().await["run"]["pending"]["kind"], "claim");
        assert_eq!(
            storage.read("run.json", Value::Null).await.unwrap()["pending"]["kind"],
            "claim"
        );
        let restored = Engine::new(Box::new(MockService(mock.clone())), storage, 0)
            .await
            .unwrap();
        assert_eq!(restored.snapshot().await["run"]["pending"]["kind"], "claim");
        assert!(restored
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .is_err());
        assert!(!mock.events().iter().any(|e| e == "draw"));
    }

    #[tokio::test]
    async fn successful_claim_with_failed_refresh_is_still_pending() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        mock.data.lock().unwrap().refresh_after_claim_fails = true;
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        execute(&engine).await;
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["pending"]["kind"], "claim");
        assert!(run["message"].as_str().unwrap().contains("测试任务"));
        assert_eq!(mock.events().iter().filter(|e| *e == "claim").count(), 1);
        assert!(!mock.events().iter().any(|e| e == "draw"));
    }

    #[tokio::test]
    async fn unchanged_tickets_keeps_draw_result_and_blocks_repeat() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(3, 1);
        mock.data.lock().unwrap().unchanged_tickets = true;
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let engine = fixture(&mock, storage.clone()).await;
        execute(&engine).await;
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["pending"]["kind"], "draw-reconcile");
        assert_eq!(saved["results"].as_array().unwrap().len(), 1);
        assert_eq!(saved["results"][0]["result"]["rightsName"], "测试奖品");
        assert!(engine
            .dispatch(
                crate::ipc::START,
                json!({"ids":["a"],"autoClickTasks":false}),
            )
            .await
            .is_err());
        assert_eq!(mock.events().iter().filter(|e| *e == "draw").count(), 1);
    }

    #[tokio::test]
    async fn interrupted_acceleration_finishes_the_claim_before_cleanup() {
        for user_stop in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mock = Mock::new(1, 0);
            mock.hold_claim.store(true, Ordering::SeqCst);
            let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
            let test_engine = Arc::get_mut(&mut engine).unwrap();
            test_engine.tick = Duration::from_millis(25);
            test_engine.buffer = 0.0;
            engine.busy.store(true, Ordering::SeqCst);
            let worker = tokio::spawn({
                let engine = engine.clone();
                async move { execute(&engine).await }
            });
            tokio::time::timeout(Duration::from_secs(3), mock.claim_entered.notified())
                .await
                .unwrap();
            if user_stop {
                engine.stop().await.unwrap();
            } else {
                mock.data.lock().unwrap().acceleration["gameId"] = json!(43);
                tokio::time::timeout(Duration::from_secs(1), async {
                    while !engine.cancelled.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            }
            assert!(!worker.is_finished());
            mock.claim_release.notify_one();
            assert!(!worker.await.unwrap());
            let run = &engine.snapshot().await["run"];
            assert_eq!(run["status"], if user_stop { "stopped" } else { "error" });
            assert!(run["pending"].is_null() && run["ownedGameId"].is_null());
            assert!(!mock.events().iter().any(|e| e == "draw"));
        }
    }

    #[tokio::test]
    async fn acceleration_time_keeps_accumulating_during_a_slow_claim() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(1, 0);
        mock.hold_claim.store(true, Ordering::SeqCst);
        let mut engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let test_engine = Arc::get_mut(&mut engine).unwrap();
        test_engine.tick = Duration::from_secs(1);
        test_engine.buffer = 0.0;
        let worker = tokio::spawn({
            let engine = engine.clone();
            async move {
                tokio::time::timeout(
                    Duration::from_secs(35),
                    engine.run_worker(Queue::Activities(vec!["a".to_owned()])),
                )
                .await
                .unwrap()
            }
        });
        tokio::time::timeout(Duration::from_secs(5), mock.claim_entered.notified())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15_100)).await;
        mock.claim_release.notify_one();
        assert!(worker.await.unwrap());
        assert!(
            engine.snapshot().await["run"]["acceleratedSecondsTotal"]
                .as_f64()
                .unwrap()
                > 15.0
        );
    }

    #[tokio::test]
    async fn stopping_waits_for_claim_but_never_starts_a_draw() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(2, 0);
        mock.hold_claim.store(true, Ordering::SeqCst);
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        engine.busy.store(true, Ordering::SeqCst);
        let task = {
            let engine = engine.clone();
            tokio::spawn(async move { execute(&engine).await })
        };
        tokio::time::timeout(Duration::from_secs(3), mock.claim_entered.notified())
            .await
            .unwrap();
        engine.stop().await.unwrap();
        assert!(!task.is_finished());
        mock.claim_release.notify_one();
        assert!(!task.await.unwrap());
        assert_eq!(engine.snapshot().await["run"]["status"], "stopped");
        let run = &engine.snapshot().await["run"];
        assert_eq!(
            run["logs"].as_array().unwrap().last().unwrap()["level"],
            "info"
        );
        assert!(run["durationHistory"].as_array().unwrap().is_empty());
        assert!(!mock.events().iter().any(|e| e == "draw"));
    }

    #[tokio::test]
    async fn stopped_run_saves_verified_time_and_counts_its_membership_only_once() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(1, 1);
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mut engine = fixture(&mock, storage.clone()).await;
        {
            let mut data = mock.data.lock().unwrap();
            data.membership["expiresAt"] = json!(now_ms() + 2 * 86_400_000);
            data.renew_on_draw =
                Some(data.membership["expiresAt"].as_i64().unwrap() + 3 * 3_600_000);
        }
        Arc::get_mut(&mut engine).unwrap().tick = Duration::from_millis(20);
        engine.busy.store(true, Ordering::SeqCst);
        let worker = tokio::spawn({
            let engine = engine.clone();
            async move { execute(&engine).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.snapshot().await["run"]["elapsed"].as_f64().unwrap() == 0.0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        engine.stop().await.unwrap();
        assert!(!worker.await.unwrap());
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["status"], "stopped");
        assert!(saved["ownedGameId"].is_null());
        assert_eq!(saved["durationHistory"][0]["membershipSeconds"], 10800);
        assert_eq!(
            saved["durationHistory"][0]["accelerationSeconds"],
            saved["acceleratedSecondsTotal"]
        );
        let last = saved["logs"].as_array().unwrap().last().unwrap();
        assert_eq!(last["level"], "info");
        assert!(last["message"].as_str().unwrap().contains("本轮已核验加速"));
        let restored = fixture(&mock, storage).await;
        assert_eq!(
            restored.snapshot().await["run"]["durationHistory"],
            saved["durationHistory"]
        );
    }

    #[tokio::test]
    async fn failed_round_keeps_pending_and_only_uses_new_confirmed_prizes_when_offline() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(1, 0);
        mock.data.lock().unwrap().membership = crate::membership::unavailable();
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let yesterday = now_ms() - 86_400_000;
        engine
            .change(|run| {
                run["startedAt"] = json!(yesterday);
                run["results"] =
                    json!([{"activityId":"anniversary","prizeName":"全平台会员12小时"}]);
            })
            .await
            .unwrap();
        let start = engine.begin_run(Value::Null, "正在执行").await.unwrap();
        mock.data.lock().unwrap().membership = json!({"expiresAt":now_ms() + 86_400_000});
        engine.change(|run| {
            run["pending"] = json!({"kind":"draw-reconcile"});
            run["acceleratedSecondsTotal"] = json!(101.25);
            run["results"].as_array_mut().unwrap().extend([
                json!({"inventoryDetailId":42,"prizeName":"全平台会员3小时","detail":{"grantStatus":1}}),
                json!({"inventoryDetailId":"42","prizeName":"全平台会员3小时","detail":{"grantStatus":1}}),
                json!({"inventoryDetailId":43,"prizeName":"全平台会员1小时","detail":{"grantStatus":0}}),
            ]);
        }).await.unwrap();
        assert!(!engine
            .finish_run(Some(start), Err("活动核对失败".to_owned()))
            .await
            .unwrap());
        let run = &engine.snapshot().await["run"];
        assert_eq!(run["status"], "error");
        assert_eq!(run["pending"]["kind"], "draw-reconcile");
        assert_eq!(
            run["durationHistory"],
            json!([{"time":yesterday,"membershipSeconds":10800,"accelerationSeconds":101.25}])
        );
        assert_eq!(mock.events(), ["membership", "membership"]);
    }

    #[tokio::test]
    async fn shutdown_only_follows_a_successful_queue_and_cancel_runs_once() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        for successful in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let mock = Mock::new(2, 0);
            mock.data.lock().unwrap().refresh_after_claim_fails = !successful;
            let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
            engine
                .port
                .store(port.local_addr().unwrap().port(), Ordering::SeqCst);
            engine
                .dispatch(
                    "app-settings",
                    json!({"shutdownAfterCompletion":true,"closeBehavior":"background"}),
                )
                .await
                .unwrap();
            engine
                .dispatch(
                    crate::ipc::START,
                    json!({"ids":["a"],"autoClickTasks":false}),
                )
                .await
                .unwrap();
            engine.worker.lock().await.take().unwrap().await.unwrap();
            if !successful {
                assert!(engine.pending_shutdown().is_none());
                assert!(engine.shutdown_commands.lock().unwrap().is_empty());
                continue;
            }
            assert!(engine.pending_shutdown().unwrap() > now_ms());
            for action in ["start", "anniversary-start"] {
                assert_eq!(
                    engine
                        .dispatch(
                            action,
                            if action == crate::ipc::START {
                                json!({"ids":["a"],"autoClickTasks":false})
                            } else {
                                json!({"draw":false})
                            },
                        )
                        .await
                        .unwrap_err(),
                    "请先取消自动关机，再启动任务"
                );
            }
            engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
            engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
            assert!(engine.pending_shutdown().is_none());
            assert_eq!(
                *engine.shutdown_commands.lock().unwrap(),
                [&["/s", "/t", "30"][..], &["/a"][..]]
            );
        }
    }

    #[tokio::test]
    async fn expired_shutdown_clears_on_poll_and_cancellation_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let engine = fixture(
            &Mock::new(3, 0),
            Storage::new(root.path().to_owned()).unwrap(),
        )
        .await;
        let deadline = now_ms() + 30_000;
        *engine.shutdown_at.lock().unwrap() = Some(deadline);
        assert_eq!(engine.snapshot().await["shutdownAt"], deadline);
        *engine.shutdown_at.lock().unwrap() = Some(now_ms() - 1);
        assert!(engine.snapshot().await["shutdownAt"].is_null());
        assert!(engine.shutdown_at.lock().unwrap().is_none());
        engine.dispatch("cancel-shutdown", json!({})).await.unwrap();
    }

    #[tokio::test]
    async fn worker_panic_releases_busy_and_preserves_unconfirmed_claim() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(2, 0);
        mock.panic_on_claim.store(true, Ordering::SeqCst);
        let engine = fixture(&mock, storage.clone()).await;
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        engine
            .port
            .store(port.local_addr().unwrap().port(), Ordering::SeqCst);
        let payload = json!({"ids":["a"],"autoClickTasks":false});
        engine.dispatch("start", payload.clone()).await.unwrap();
        engine.worker.lock().await.take().unwrap().await.unwrap();
        assert!(!engine.busy.load(Ordering::SeqCst));
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["status"], "error");
        assert!(saved["message"].as_str().unwrap().contains("异常中断"));
        assert_eq!(saved["pending"]["kind"], "claim");
        assert!(engine
            .dispatch("start", payload)
            .await
            .unwrap_err()
            .contains("待核对"));
    }

    #[tokio::test]
    async fn stop_failure_preserves_owned_id_for_restart_and_retry() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mock = Mock::new(3, 0);
        mock.data.lock().unwrap().stop_failures = 1;
        let engine = fixture(&mock, storage.clone()).await;
        engine
            .change(|r| r["ownedGameId"] = json!(42))
            .await
            .unwrap();
        assert!(engine.dispatch("stop-owned", json!({})).await.is_err());
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["ownedGameId"], 42);
        assert_eq!(saved["cleanupError"], "模拟停止失败");
        let restored = Engine::new(Box::new(MockService(mock.clone())), storage.clone(), 0)
            .await
            .unwrap();
        restored.dispatch("stop-owned", json!({})).await.unwrap();
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert!(saved["ownedGameId"].is_null());
        assert!(saved["cleanupError"].is_null());
        assert!(restored.dispatch("stop-owned", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn shutdown_waits_for_existing_action_and_rejects_new_actions() {
        let root = tempfile::tempdir().unwrap();
        let mock = Mock::new(3, 0);
        mock.hold_action.store(true, Ordering::SeqCst);
        let engine = fixture(&mock, Storage::new(root.path().to_owned()).unwrap()).await;
        let action = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.dispatch("connect", json!({})).await })
        };
        tokio::time::timeout(Duration::from_secs(3), mock.action_entered.notified())
            .await
            .unwrap();
        let closing = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.shutdown().await })
        };
        while !engine.closing.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        assert!(!closing.is_finished());
        assert!(engine.dispatch("connect", json!({})).await.is_err());
        mock.action_release.notify_one();
        action.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(3), closing)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(mock.events(), vec!["action-start", "action-end"]);
    }
}
