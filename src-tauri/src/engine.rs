use crate::{
    backend::{AccelerationMonitor, AnniversaryProgress, ApiError, Backend, WinterSale},
    client_settings::{AppSettings, CloseBehavior},
    domain::{
        build_plan_from_cache, day_key, now_ms, valid_interval, AccessKind, MappingCache,
        OperationId, Plan, PlannedTask, RecordField, TaskGroup,
    },
    entitlement::{FreeAccess, SETTLEMENT_SECONDS},
    lease::Lease,
    storage::Storage,
};
use async_trait::async_trait;
use futures_util::FutureExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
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

mod acceleration;
mod anniversary;
mod contract;
mod dispatch;
mod mutations;
mod queue;
mod state;
use anniversary::{AnniversaryOptions, AnniversaryRequest};
use contract::validate_dispatch_contract;
#[cfg(test)]
use contract::{contract_valid, ipc_contract};
pub(crate) use state::RunStatus;
use state::{restore_run, DurationHistoryRecord, PrizeRecord, RecordTime, RunLog, RunState};

const ACCELERATION_CHANGED: &str = "加速中断或游戏、平台、区服已切换，停止累计时间";

tokio::task_local! {
    static SAMPLE_FAILED: std::cell::Cell<bool>;
}

const STOPPED: &str = "用户停止运行";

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

#[derive(PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PendingKind {
    Claim,
    Draw,
    Anniversary,
    ClaimReconcile,
    DrawReconcile,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingOperation {
    kind: PendingKind,
    // 旧记录可能只有 kind；保留缺失字段，仍需人工核对后才能重发。
    #[serde(skip_serializing_if = "Option::is_none")]
    activity_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activity_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<OperationId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_tickets: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory_detail_id: Option<OperationId>,
}

impl PendingOperation {
    fn new(kind: PendingKind, activity_id: &str) -> Self {
        Self {
            kind,
            activity_id: Some(activity_id.to_owned()),
            activity_name: None,
            task_id: None,
            task_name: None,
            started_at: Some(now_ms()),
            before_tickets: None,
            inventory_detail_id: None,
        }
    }
}

enum Mutation<'a> {
    Claim {
        activity_id: &'a str,
        task_id: OperationId,
    },
    Draw {
        activity_id: &'a str,
        activity_name: Option<&'a str>,
        before_tickets: u64,
    },
    Anniversary {
        request: AnniversaryRequest,
        task_id: OperationId,
        task_name: &'a str,
        before_tickets: Option<u64>,
    },
}

#[async_trait]
pub(crate) trait Service: Send {
    fn snapshot(&self) -> Value;
    async fn action(&mut self, action: &str, payload: &Value) -> Result<Value, String>;
    async fn connect_session(&mut self, id: &str) -> Result<(), String>;
    async fn refresh(&mut self, id: &str) -> Result<Value, String>;
    async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String>;
    async fn refresh_winter_sale(&mut self) -> Result<WinterSale, String>;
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
    async fn refresh_winter_sale(&mut self) -> Result<WinterSale, String> {
        Backend::refresh_winter_sale(self).await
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
    run: Mutex<RunState>,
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
    fn kind(self, now: i64, required_seconds: f64) -> Option<AccessKind> {
        match self {
            Self::Member(expires_at) => (expires_at > now).then_some(AccessKind::Member),
            Self::Free(access) => access.kind(now, required_seconds).map(|kind| match kind {
                "limited-free" => AccessKind::LimitedFree,
                _ => AccessKind::FreeCatalog,
            }),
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
        service.set_owned_game(run.owned_game_id);
        run.load_archive(&storage).await?;
        let reconcile = !run.reward_history_reconciled;
        if reconcile {
            let events = storage.read_events().await?;
            let history =
                import_legacy_membership_history(&events, &run.results, &run.duration_history);
            run.reward_history_reconciled = true;
            let imported = !history.is_empty();
            if imported {
                let records = &mut run.duration_history;
                records.extend(history);
                records.sort_by_key(|record| record.time);
            }
        }
        if run.archive_history(&storage).await? || reconcile {
            storage.write("run.json", &json!(run)).await?;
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
        let mappings: MappingCache =
            serde_json::from_value(value["mappings"].clone()).unwrap_or_default();
        value["plan"] = json!(build_plan_from_cache(
            value["activities"].as_array().unwrap_or(&Vec::new()),
            &mappings,
            None,
            now_ms(),
        ));
        value["appSettings"] = json!(*self.app_settings.lock().unwrap());
        value["shutdownAt"] = json!(self.pending_shutdown());
        value["operation"] = json!(*self.operation.lock().unwrap());
        value["run"] = self.run.lock().await.snapshot();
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
    pub(crate) async fn change(&self, update: impl FnOnce(&mut RunState)) -> Result<(), String> {
        let mut run = self.run.lock().await;
        let mut next = run.clone();
        update(&mut next);
        self.commit_run(&mut run, next).await
    }
    async fn commit_run(&self, run: &mut RunState, mut next: RunState) -> Result<(), String> {
        if matches!(
            next.status,
            RunStatus::Completed | RunStatus::Stopped | RunStatus::Error
        ) && next.pending.is_none()
        {
            next.archive_history(&self.storage).await?;
        }
        // 写入失败时保留原内存状态，尤其不能提前忘记 pending 或加速归属。
        self.storage.write("run.json", &json!(next)).await?;
        *run = next;
        Ok(())
    }
    pub(crate) async fn log(&self, message: impl Into<String>, level: &str) -> Result<(), String> {
        let event = RunLog {
            time: RecordField::Value(RecordTime::Milliseconds(now_ms())),
            level: RecordField::Value(level.to_owned()),
            message: RecordField::Value(message.into()),
            extra: Default::default(),
        };
        let mut run = self.run.lock().await;
        self.storage.log(&json!(event)).await?;
        let buffered = run.status == RunStatus::Running && level == "info";
        let mut next = (!buffered).then(|| run.clone());
        let logs = &mut next.as_mut().unwrap_or(&mut run).logs;
        logs.push(event);
        if logs.len() > 200 {
            logs.drain(..logs.len() - 200);
        }
        if let Some(next) = next {
            self.commit_run(&mut run, next).await?;
        }
        Ok(())
    }
    async fn assert_running(&self) -> Result<(), String> {
        let run = self.run.lock().await;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(STOPPED.to_owned());
        }
        if SAMPLE_FAILED
            .try_with(std::cell::Cell::get)
            .unwrap_or(false)
        {
            return Err("加速采样已中断".to_owned());
        }
        if run.day != day_key(now_ms()) {
            return Err("已跨过活动每日重置时间，请刷新活动后重新开始".to_owned());
        }
        Ok(())
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("参数 {key} 无效"))
}
fn group_seconds(tasks: &[PlannedTask]) -> f64 {
    tasks
        .iter()
        .map(|task| task.seconds.as_f64().unwrap())
        .fold(0.0, f64::max)
}

fn group_game(group: &TaskGroup) -> (i64, i64) {
    (
        group.game_id,
        group
            .platform_id
            .value()
            .copied()
            .unwrap_or(crate::domain::PC_PLATFORM),
    )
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

fn membership_prize_seconds(result: &PrizeRecord) -> Option<i64> {
    static DURATION: OnceLock<Regex> = OnceLock::new();
    let duration = DURATION.get_or_init(|| {
        Regex::new(r"(\d+)\s*(天|日|小时|时|分钟|分)").expect("会员奖品时长正则无效")
    });
    let name = result
        .prize_name
        .value()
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

fn granted_id(result: &PrizeRecord) -> Option<String> {
    if result.detail.value()?["grantStatus"] != 1 {
        return None;
    }
    match result.inventory_detail_id.value()? {
        OperationId::Number(id) => Some(crate::domain::value_id(&json!(id))),
        OperationId::Text(id) => (!id.is_empty()).then(|| id.clone()),
    }
}

fn confirmed_prize_seconds(results: &[PrizeRecord]) -> i64 {
    let mut ids = HashSet::new();
    results
        .iter()
        .filter(|result| {
            if result
                .activity_id
                .value()
                .is_some_and(|id| id == "anniversary")
            {
                return true;
            }
            granted_id(result).is_some_and(|id| ids.insert(id))
        })
        .filter_map(membership_prize_seconds)
        .fold(0, i64::saturating_add)
}

fn import_legacy_membership_history(
    events: &[u8],
    results: &[PrizeRecord],
    existing: &[DurationHistoryRecord],
) -> Vec<DurationHistoryRecord> {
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
                if !existing.iter().any(|record| span.contains(&record.time)) {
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
        history.push(DurationHistoryRecord {
            time,
            membership_seconds: seconds.into(),
            acceleration_seconds: RecordField::Null,
            extra: Default::default(),
        });
    }
    let legacy_prizes = history.is_empty() && existing.is_empty();
    if legacy_prizes || !gaps.is_empty() {
        let missing = |time| gaps.iter().any(|span| span.contains(&time));
        let mut seen: HashSet<_> = results
            .iter()
            .filter(|result| {
                !legacy_prizes && matches!(result.time.value(), Some(RecordTime::Milliseconds(time)) if !missing(*time))
            })
            .filter_map(granted_id)
            .collect();
        for result in results {
            let Some(RecordTime::Milliseconds(time)) = result.time.value() else {
                continue;
            };
            if !(0..=253_402_271_999_999).contains(time) {
                continue;
            }
            let Some(seconds) = membership_prize_seconds(result) else {
                continue;
            };
            if legacy_prizes {
                let grant = &result.detail.value().unwrap_or(&Value::Null)["grantStatus"];
                if !grant.is_null() && *grant != 1 {
                    continue;
                }
                if let Some(id) = result.inventory_detail_id.value() {
                    let id = match id {
                        OperationId::Number(id) => crate::domain::value_id(&json!(id)),
                        OperationId::Text(id) => id.clone(),
                    };
                    if !seen.insert(id) {
                        continue;
                    }
                }
            } else if !missing(*time) || !granted_id(result).is_some_and(|id| seen.insert(id)) {
                continue;
            }
            history.push(DurationHistoryRecord {
                time: *time,
                membership_seconds: seconds.into(),
                acceleration_seconds: RecordField::Null,
                extra: Default::default(),
            });
        }
    }
    history
}

#[cfg(test)]
#[path = "engine/tests.rs"]
mod tests;
