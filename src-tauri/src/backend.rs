use crate::domain::{
    self, ActivityEntry, GameMapping, MappingCache, MappingRecord, RecordField, ORIGIN, ROUTE,
};
use crate::entitlement::{FreeAccess, SETTLEMENT_SECONDS};
use crate::storage::Storage;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout, Instant};
use url::Url;

mod actions;
mod anniversary;
mod catalog;
mod client;
mod mapping;
#[cfg(test)]
use anniversary::anniversary_data;
pub(crate) use anniversary::{AnniversaryProgress, AnniversaryTask, WinterSale, WinterTaskId};
#[cfg(test)]
use client::{api_data, local_websocket_url, percent_decode};
use client::{bounded_body, http_client, read_active_info, ActivitySession, Cdp};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
#[derive(Debug, Clone)]
pub struct ApiError {
    pub message: String,
    /// True only for a definite business rejection or a request not sent at all.
    /// Transport failures, redirects and malformed responses leave the result unknown.
    pub definitive: bool,
}

impl ApiError {
    pub(crate) fn known(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            definitive: true,
        }
    }
    pub(crate) fn unknown(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            definitive: false,
        }
    }
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for ApiError {}

#[async_trait::async_trait]
pub(crate) trait AccelerationMonitor: Send + Sync {
    async fn read(&self) -> Result<Value, String>;
}

#[async_trait::async_trait]
impl AccelerationMonitor for Mutex<Cdp> {
    async fn read(&self) -> Result<Value, String> {
        let raw = self.lock().await.evaluate(STATUS_QUERY).await?;
        normalize_status(&raw)
    }
}

const STATUS_QUERY: &str = r#"window.ipc.send({"command":"get-accelerate-data","data":{}})"#;

pub struct Backend {
    pub activities: Vec<Value>,
    pub(crate) mappings: MappingCache,
    pub authenticated: bool,
    pub updated_at: Value,
    pub connection: Value,
    pub membership: Value,
    pub(crate) anniversary: Value,
    storage: Storage,
    entries: Vec<ActivityEntry>,
    pub client_settings: crate::client_settings::ClientSettings,
    local_http: reqwest::Client,
    public_http: reqwest::Client,
    #[cfg(test)]
    request_base: Option<Url>,
    cdp: Option<Arc<Mutex<Cdp>>>,
    // Session credentials are deliberately neither serializable nor Debug.
    session: Option<ActivitySession>,
    owned_game_id: Option<i64>,
}

impl Backend {
    /// Load cached data only. No socket, subprocess, login or acceleration on startup.
    pub async fn new(
        storage: Storage,
        debug_port: u16,
        executable_path: PathBuf,
    ) -> Result<Self, String> {
        if debug_port == 0 {
            return Err("客户端连接端口无效".to_owned());
        }
        let saved = storage
            .read(
                "activities.json",
                json!({"entries":[],"activities":[],"updatedAt":null}),
            )
            .await?;
        let entries = cached_array(&saved, "entries")?
            .iter()
            .map(|entry| {
                let mut clean = clean_entry(entry)?;
                // 旧版手动导入只保存链接和名称，来源不明的同形条目也予以保留。
                let manual = entry["manual"].as_bool().unwrap_or_else(|| {
                    ["activeCoverImg", "startTime", "endTime"]
                        .iter()
                        .all(|key| entry.get(key).is_none())
                });
                clean.manual = RecordField::Value(manual);
                Ok::<_, String>(clean)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let saved_activities = cached_array(&saved, "activities")?;
        let mut activities = saved_activities.clone();
        for activity in &activities {
            let id = activity["id"].as_str().ok_or("活动缓存缺少编号")?;
            validate_id(id)?;
            if !activity["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().all(Value::is_object))
            {
                return Err("活动缓存的任务列表格式无效".to_owned());
            }
        }
        domain::normalize_task_platforms(&mut activities);
        let saved_mappings = storage.read("mappings.json", json!({})).await?;
        let mut mappings: MappingCache = serde_json::from_value(saved_mappings.clone())
            .map_err(|_| "游戏映射缓存格式无效".to_owned())?;
        discard_mobile_mappings(&mut mappings, &activities);
        let local_http = http_client(Duration::from_secs(3), false)?;
        let public_http = http_client(HTTP_TIMEOUT, true)?;
        if json!(&mappings) != saved_mappings {
            storage.write("mappings.json", &json!(&mappings)).await?;
        }
        if activities != *saved_activities {
            let mut normalized = saved.clone();
            normalized["activities"] = json!(activities);
            storage.write("activities.json", &normalized).await?;
        }
        Ok(Self {
            activities,
            mappings,
            entries,
            authenticated: false,
            updated_at: saved["updatedAt"].clone(),
            connection: json!({"connected":false,"loggedIn":false}),
            membership: crate::membership::unavailable(),
            anniversary: Value::Null,
            storage,
            client_settings: crate::client_settings::ClientSettings {
                executable_path: executable_path.to_string_lossy().into_owned(),
                debug_port,
            },
            local_http,
            public_http,
            #[cfg(test)]
            request_base: None,
            cdp: None,
            session: None,
            owned_game_id: None,
        })
    }

    fn clear_connection(&mut self) {
        self.session = None;
        self.authenticated = false;
        self.cdp = None;
        self.connection = json!({"connected":false,"loggedIn":false});
        self.membership = crate::membership::unavailable();
        self.anniversary = Value::Null;
    }

    pub fn set_owned_game(&mut self, id: Option<i64>) {
        self.owned_game_id = id;
    }

    pub async fn save_client_settings(&mut self, payload: &Value) -> Result<Value, String> {
        if self.owned_game_id.is_some() {
            return Err("请先停止工具遗留的加速，再修改客户端设置".into());
        }
        let settings = crate::client_settings::ClientSettings::from_input(payload)?;
        let value = json!(settings);
        self.storage.write("settings.json", &value).await?;
        self.client_settings = settings;
        self.clear_connection();
        Ok(value)
    }

    async fn connection_trace(&self, phase: &str, message: String) -> Result<(), String> {
        self.storage
            .log(&json!({
                "time": domain::now_ms(), "level": "info", "action": "connect", "phase": phase,
                "port": self.client_settings.debug_port, "message": message,
            }))
            .await
    }

    // 只有用户显式连接时才启动客户端；保存配置和读取快照均不会启动进程。
    pub async fn connect(&mut self) -> Result<Value, String> {
        self.clear_connection();
        let port = self.client_settings.debug_port;
        let started = Instant::now();
        self.connection_trace("attach", format!("检查本机调试端口 {port}"))
            .await?;
        let mut waited_for_port = false;
        while let Err(error) = self.attach_client().await {
            self.connection_trace(
                "attach-unavailable",
                format!(
                    "已有调试连接未就绪（{} 毫秒）：{error}",
                    started.elapsed().as_millis()
                ),
            )
            .await?;
            // Windows 的 ConnectEx 可能在约 2 秒后才报告 ConnectionRefused。
            // 不再用更短的 TCP 超时判断空闲端口，否则根本到不了客户端启动步骤。
            // 临时绑定仅验证所选监听地址是否可用，立即释放后交给客户端。
            if let Err(e) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                // 客户端重启时旧端口可能还在释放，先给现有窗口一次就绪机会。
                if waited_for_port || e.kind() != std::io::ErrorKind::AddrInUse {
                    return Err(format!("端口 {port} 已被占用或不允许监听（{e}），未启动客户端。原连接错误：{error}。请检查客户端或更换端口。"));
                }
                waited_for_port = true;
                self.connection_trace(
                    "wait-port",
                    format!("端口 {port} 仍在使用，正在重新确认客户端状态"),
                )
                .await?;
                sleep(Duration::from_millis(500)).await;
                continue;
            }
            self.connection_trace(
                "launch",
                format!(
                    "端口可用，准备启动客户端：{}",
                    self.client_settings.executable_path
                ),
            )
            .await?;
            self.launch_client().await?;
            self.connection_trace("wait-renderer", "启动请求已完成，等待客户端调试页面".into())
                .await?;
            let mut last_error = String::new();
            timeout(Duration::from_secs(40), async {
                loop {
                    match self.attach_client().await {
                        Ok(()) => return,
                        Err(error) => last_error = error,
                    }
                    sleep(Duration::from_millis(500)).await;
                }
            }).await.map_err(|_| {
                format!("已发送 biubiu 启动请求，但端口 {port} 的调试页面未就绪：{last_error}。请检查客户端是否正常打开。")
            })?;
            break;
        }
        self.connection_trace(
            "renderer-ready",
            "客户端调试页面已连接，正在检查登录状态".into(),
        )
        .await?;
        let logged_in = self.logged_in().await?;
        self.connection = json!({"connected":true,"loggedIn":logged_in});
        Ok(self.connection.clone())
    }

    pub async fn connect_session(&mut self, id: &str) -> Result<(), String> {
        let entry = self.entry(id)?.clone();
        self.obtain_session(&entry.active_link).await
    }

    pub async fn refresh(&mut self, id: &str) -> Result<Value, String> {
        let entry = self.entry(id)?.clone();
        let activity = self.private_info(&entry).await?;
        let mut activities = self.activities.clone();
        if let Some(existing) = activities.iter_mut().find(|a| a["id"].as_str() == Some(id)) {
            *existing = activity.clone();
        } else {
            activities.push(activity.clone());
        }
        let entries = self.entries.clone();
        let updated_at = self.updated_at.clone();
        self.save_catalog(&entries, &activities, &updated_at)
            .await?;
        self.activities = activities;
        Ok(activity)
    }

    fn entry(&self, id: &str) -> Result<&ActivityEntry, String> {
        validate_id(id)?;
        self.entries
            .iter()
            .find(|entry| entry_id(entry).ok().as_deref() == Some(id))
            .ok_or_else(|| "活动不存在，请刷新".to_owned())
    }

    fn task_position(&self, key: &str) -> Option<(usize, usize)> {
        for (ai, activity) in self.activities.iter().enumerate() {
            for (ti, task) in activity["tasks"].as_array()?.iter().enumerate() {
                if format!(
                    "{}:{}",
                    domain::value_id(&activity["id"]),
                    domain::value_id(&task["id"])
                ) == key
                {
                    return Some((ai, ti));
                }
            }
        }
        None
    }

    async fn save_catalog(
        &mut self,
        entries: &[ActivityEntry],
        activities: &[Value],
        updated_at: &Value,
    ) -> Result<(), String> {
        let mut mappings = self.mappings.clone();
        // 新详情可能移除旧任务；先依据已有缓存清理，再依据刷新后的任务要求清理。
        discard_mobile_mappings(&mut mappings, &self.activities);
        discard_mobile_mappings(&mut mappings, activities);
        if json!(&mappings) != json!(&self.mappings) {
            self.storage
                .write("mappings.json", &json!(&mappings))
                .await?;
            self.mappings = mappings;
        }
        self.storage
            .write(
                "activities.json",
                &json!({"entries":entries,"activities":activities,"updatedAt":updated_at}),
            )
            .await
    }

    async fn public_info(&self, entry: &ActivityEntry) -> Result<Value, String> {
        let url = domain::public_url(&entry_id(entry)?);
        let response = self
            .public_http
            .get(url)
            .send()
            .await
            .map_err(|_| "活动页面连接失败或超时".to_owned())?;
        if !response.status().is_success() {
            return Err(format!("活动页面 HTTP {}", response.status().as_u16()));
        }
        let bytes = bounded_body(response).await.map_err(|e| e.message)?;
        let html = std::str::from_utf8(&bytes).map_err(|_| "活动页面编码无效".to_owned())?;
        let state = domain::parse_initial_state(html)?;
        domain::simplify_activity(&json!(entry), &state["actInfo"], &state["actConfig"])
    }

    async fn private_info(&self, entry: &ActivityEntry) -> Result<Value, String> {
        let id = entry_id(entry)?;
        let info = read_active_info(|| self.request("", json!({"activityUuid":id})))
            .await
            .map_err(|error| format!("{}（{id}）读取进度失败：{error}", &entry.active_name))?;
        let config = info["frontMaterial"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or(json!({}));
        domain::simplify_activity(&json!(entry), &info, &config)
    }
}

fn clean_entry(entry: &Value) -> Result<ActivityEntry, String> {
    let id = domain::activity_id(entry["activeLink"].as_str().ok_or("活动链接缺失")?)?;
    // Do not cache session-bearing query parameters or arbitrary account metadata.
    Ok(ActivityEntry {
        active_link: domain::public_url(&id),
        active_name: text(&entry["activeName"]).to_owned(),
        manual: RecordField::Missing,
        active_cover_img: record_field(entry.get("activeCoverImg")),
        start_time: record_field(entry.get("startTime")),
        end_time: record_field(entry.get("endTime")),
        extra: Default::default(),
    })
}

fn center_entries(result: &Value, cached: &[ActivityEntry]) -> Result<Vec<ActivityEntry>, String> {
    if result["success"] != true || !result["data"].is_object() {
        return Err("活动列表读取失败，请检查登录和网络".to_owned());
    }
    let mut entries = Vec::new();
    let mut seen = HashMap::new();
    for key in ["drawActiveList", "residentActiveList"] {
        if let Some(list) = result["data"].get(key).filter(|v| !v.is_null()) {
            for entry in list.as_array().ok_or("活动入口列表格式无效")? {
                // Other official campaign types are not template activities.
                if let Ok(mut entry) = clean_entry(entry) {
                    if seen.contains_key(&entry.active_link) {
                        continue;
                    }
                    seen.insert(entry.active_link.clone(), entries.len());
                    entry.manual = RecordField::Value(false);
                    entries.push(entry);
                }
            }
        }
    }
    for entry in cached
        .iter()
        .filter(|entry| entry.manual.value().copied().unwrap_or(false))
    {
        if let Some(&index) = seen.get(&entry.active_link) {
            entries[index].manual = RecordField::Value(true);
            continue;
        }
        seen.insert(entry.active_link.clone(), entries.len());
        entries.push(entry.clone());
    }
    Ok(entries)
}

fn cached_array<'a>(saved: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    saved
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("活动缓存字段 {key} 格式无效"))
}
fn entry_id(entry: &ActivityEntry) -> Result<String, String> {
    domain::activity_id(&entry.active_link)
}
fn record_field(value: Option<&Value>) -> RecordField<Value> {
    value.map_or(RecordField::Missing, |value| {
        if value.is_null() {
            RecordField::Null
        } else {
            RecordField::Value(value.clone())
        }
    })
}
fn validate_id(id: &str) -> Result<(), String> {
    domain::activity_id(&domain::public_url(id)).map(|_| ())
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}
pub(crate) fn positive_integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && v.fract() == 0.0 && *v < i64::MAX as f64)
                .map(|v| v as i64)
        })
        .filter(|v| *v > 0)
}
fn optional_area(value: &Value) -> Result<Option<i64>, String> {
    if value.is_null() || value.as_i64() == Some(0) {
        Ok(None)
    } else {
        positive_integer(value)
            .map(Some)
            .ok_or_else(|| "区服编号无效".to_owned())
    }
}
fn game_name(game: &Value) -> &str {
    let alias = text(&game["gameInfo"]["aliasName"]);
    if alias.is_empty() {
        text(&game["gameInfo"]["gameName"])
    } else {
        alias
    }
}
fn discard_mismatched_mapping(mappings: &mut MappingCache, key: &str, platform: i64) {
    if mappings
        .get(key)
        .is_some_and(|mapping| mapping.platform() != Some(platform))
    {
        mappings.remove(key);
    }
}

fn discard_mobile_mappings(mappings: &mut MappingCache, activities: &[Value]) {
    for activity in activities {
        for task in activity["tasks"].as_array().into_iter().flatten() {
            if domain::mobile_task_reason(task).is_some() {
                let key = format!(
                    "{}:{}",
                    domain::value_id(&activity["id"]),
                    domain::value_id(&task["id"])
                );
                mappings.remove(&key);
            }
        }
    }
}

fn validate_game_platform(game: &Value, platform: i64) -> Result<(), String> {
    if !domain::supported_platform(platform)
        || game["gameInfo"]["platformId"].as_i64() != Some(platform)
    {
        return Err(format!(
            "游戏平台与任务要求不符，请选择 {} 游戏",
            domain::platform_name(platform)
        ));
    }
    Ok(())
}

fn free_catalog_ids(response: &Value) -> Result<HashSet<i64>, String> {
    let sections = response["data"]["data"]
        .as_array()
        .ok_or("免费游戏库格式无效")?;
    Ok(sections
        .iter()
        .flat_map(|section| section["gameList"].as_array().into_iter().flatten())
        .filter_map(|entry| positive_integer(&entry["gameInfo"]["gameId"]))
        .collect())
}

fn ui_game(game: &Value) -> Value {
    json!({"id":game["gameInfo"]["gameId"],"name":game_name(game),"english":game["gameInfo"]["gameName"],"platformId":game["gameInfo"]["platformId"],"areas":game["areaList"].as_array().cloned().unwrap_or_default()})
}
fn normalize_status(raw: &Value) -> Result<Value, String> {
    let code = raw["code"].as_i64();
    // code 是引擎结果，不是 IPC 成功码。空闲、启动中和停止后的基础对象
    // 为 {bytes:0, code:undefined, msg:""}；CDP 会省略 undefined 字段。
    // 缺失结果必须保持 null，不能补成 0，否则会把未确认状态计为加速成功。
    let awaiting_result =
        raw["code"].is_null() && raw["bytes"].is_number() && raw["msg"].is_string();
    if !raw.is_object() || (code.is_none() && !awaiting_result) {
        return Err("客户端加速状态格式无效，请检查客户端".to_owned());
    }
    let game_id = positive_integer(&raw["gameId"]);
    Ok(
        json!({"active":code == Some(0) && game_id.is_some(),"gameId":game_id,
        "gameName":game_name(&raw["gameData"]),"platformId":positive_integer(&raw["gameData"]["gameInfo"]["platformId"]),"areaId":positive_integer(&raw["area"]["areaId"]),
        "code":code,"message":text(&raw["msg"]),"allowed":raw["checkSpeedUpInfo"]["canSpeedup"],"blockType":raw["checkSpeedUpInfo"]["blockType"]}),
    )
}
fn validate_manual_task(task: &Value, seconds: f64) -> Result<(), String> {
    if let Some(reason) = domain::mobile_task_reason(task) {
        return Err(reason.to_owned());
    }
    let activity = json!({"id":"check","tasks":[task]});
    let key = format!("check:{}", domain::value_id(&task["id"]));
    let platform = domain::task_platform(task)?;
    let mappings = json!({key:{"gameId":1,"seconds":seconds,"manual":true,"platformId":platform}});
    let plan = domain::build_plan(&[activity], &mappings, None, domain::now_ms());
    if task["type"].as_i64() != Some(7) || plan.groups.is_empty() {
        return Err("这不是可设置的客户端加速任务".to_owned());
    }
    Ok(())
}
fn start_payload(
    game: &Value,
    local: &Value,
    requested_area: Option<i64>,
) -> Result<Value, String> {
    let areas = game["areaList"].as_array().ok_or("该游戏没有可用区服")?;
    let area = if let Some(id) = requested_area {
        areas
            .iter()
            .find(|area| positive_integer(&area["areaId"]) == Some(id))
            .ok_or("区服编号无效")?
    } else {
        let preferred =
            positive_integer(&local["area"]).or_else(|| text(&local["area"]).parse::<i64>().ok());
        areas
            .iter()
            .find(|area| positive_integer(&area["areaId"]) == preferred && preferred.is_some())
            .or_else(|| areas.first())
            .ok_or("该游戏没有可用区服")?
    };
    let modes = game["speedupModelList"].as_array();
    let mode = modes.and_then(|modes| {
        modes
            .iter()
            .find(|mode| mode["speedupModelId"] == local["accMode"])
            .or_else(|| modes.first())
    });
    let mut dto = json!({"area":area,"accPod":{"id":"auto","displayName":"智能节点","type":1},"rememberPod":false});
    if let Some(mode) = mode {
        dto["accMode"] = mode.clone();
    }
    Ok(json!({"gameData":game,"gameAreaDto":dto,"useGiftVip":false}))
}

#[cfg(test)]
#[path = "backend/tests.rs"]
mod tests;
