use crate::domain::{self, ORIGIN, ROUTE};
use crate::entitlement::{FreeAccess, SETTLEMENT_SECONDS};
use crate::storage::Storage;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{
    HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, ORIGIN as ORIGIN_HEADER, REFERER, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};
use url::{Host, Url};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const CDP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 16 * 1024 * 1024;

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

fn anniversary_data(response: &Value) -> Result<&Value, ApiError> {
    let state = response["state"]["code"].as_u64();
    if response["code"] == 200 {
        if let Some(code) = state.filter(|code| *code > 0 && *code != 2_000_000) {
            return Err(ApiError::known(format!(
                "周年庆请求被拒绝（{code}），请在客户端查看活动状态"
            )));
        }
        if state == Some(2_000_000)
            && response["isSuccess"] != false
            && response["data"]["success"] != false
        {
            return Ok(&response["data"]);
        }
    }
    Err(ApiError::unknown(
        "周年庆请求结果不明，请在客户端核对活动状态",
    ))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryProgress {
    #[serde(flatten)]
    pub(crate) page: AnniversaryPage,
    pub(crate) winter: WinterSale,
    pub(crate) winter_game: Option<WinterGame>,
    pub(crate) champion_games: Vec<ChampionGame>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryPage {
    pub(crate) tasks: Vec<AnniversaryTask>,
    pub(crate) rounds: Vec<AnniversaryRound>,
    pub(crate) share_count: u64,
    pub(crate) pending_count: u64,
    pub(crate) pool_value: u64,
    pub(crate) countdown_target_time: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryTask {
    pub(crate) task_code: String,
    pub(crate) name: String,
    pub(crate) contribution_days: u64,
    pub(crate) status: String,
    #[serde(skip_serializing)]
    target_url: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnniversaryRound {
    pub(crate) drop_date: i64,
    pub(crate) status: String,
}

#[derive(Deserialize)]
struct ChampionGames {
    games: Vec<ChampionGame>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChampionGame {
    pub(crate) game_id: std::num::NonZeroU64,
    pub(crate) game_name: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterGame {
    pub(crate) game_id: i64,
    pub(crate) game_name: String,
    #[serde(skip_serializing)]
    pub(crate) seconds: f64,
    #[serde(skip_serializing)]
    pub(crate) expires_at: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterSale {
    pub(crate) lottery_ticket: u64,
    pub(crate) start_time: i64,
    pub(crate) end_time: i64,
    pub(crate) status: i64,
    pub(crate) tasks: Vec<WinterTask>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WinterTask {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<WinterTaskId>,
    #[serde(rename = "type")]
    pub(crate) kind: i64,
    pub(crate) status: i64,
    pub(crate) title: String,
    pub(crate) sub_title: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum WinterTaskId {
    Number(serde_json::Number),
    Text(#[serde(deserialize_with = "winter_task_id_text")] String),
}

fn winter_task_id_text<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let id = String::deserialize(input)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("冬促任务编号不能为空"));
    }
    Ok(id)
}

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
    pub mappings: Value,
    pub authenticated: bool,
    pub updated_at: Value,
    pub connection: Value,
    pub membership: Value,
    pub(crate) anniversary: Value,
    storage: Storage,
    entries: Vec<Value>,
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
                clean["manual"] = json!(entry["manual"].as_bool().unwrap_or_else(|| {
                    ["activeCoverImg", "startTime", "endTime"]
                        .iter()
                        .all(|key| entry.get(key).is_none())
                }));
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
        if !saved_mappings.is_object() {
            return Err("游戏映射缓存格式无效".to_owned());
        }
        let mut mappings = saved_mappings.clone();
        discard_mobile_mappings(&mut mappings, &activities);
        let local_http = http_client(Duration::from_secs(3), false)?;
        let public_http = http_client(HTTP_TIMEOUT, true)?;
        if mappings != saved_mappings {
            storage.write("mappings.json", &mappings).await?;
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

    pub async fn scan(&mut self, public_only: bool) -> Result<Value, String> {
        let entries = if public_only {
            self.entries.clone()
        } else {
            let center = self.ipc("get_active_center_info", json!({})).await?;
            let entries = center_entries(&center, &self.entries)?;
            if let Some(first) = entries.first() {
                self.obtain_session(first["activeLink"].as_str().ok_or("活动链接缺失")?)
                    .await?;
            }
            entries
        };
        if entries.is_empty() {
            return Err("首次使用请连接客户端读取活动列表，也可导入官方活动链接".to_owned());
        }
        let mut next = Vec::with_capacity(entries.len());
        for entry in &entries {
            let result = if public_only {
                self.public_info(entry).await
            } else {
                self.private_info(entry).await
            };
            match result {
                Ok(activity) => next.push(activity),
                Err(error) => {
                    let id = entry_id(entry)?;
                    next.push(json!({"id":id,"name":entry["activeName"],"url":domain::public_url(&id),"tasks":[],"error":error}));
                }
            }
        }
        let updated_at = json!(domain::now_ms());
        self.save_catalog(&entries, &next, &updated_at).await?;
        self.entries = entries;
        self.activities = next;
        self.updated_at = updated_at;
        if public_only {
            self.authenticated = false;
        } else {
            self.resolve_games().await?;
        }
        Ok(Value::Array(self.activities.clone()))
    }

    pub async fn add_url(&mut self, url: &str) -> Result<(), String> {
        let link = domain::public_url(&domain::activity_id(url)?);
        let mut entries = self.entries.clone();
        let mut activities = self.activities.clone();
        if let Some(entry) = entries.iter_mut().find(|entry| entry["activeLink"] == link) {
            if entry["manual"] == true {
                return Ok(());
            }
            entry["manual"] = json!(true);
        } else {
            let mut entry = json!({"activeLink":link,"activeName":"","manual":true});
            let activity = self.public_info(&entry).await?;
            entry["activeName"] = activity["name"].clone();
            entries.push(entry);
            activities.push(activity);
        }
        let updated_at = self.updated_at.clone();
        self.save_catalog(&entries, &activities, &updated_at)
            .await?;
        self.entries = entries;
        self.activities = activities;
        Ok(())
    }

    pub async fn search(&mut self, keyword: &str, platform: i64) -> Result<Vec<Value>, String> {
        Ok(self
            .search_raw(keyword, platform)
            .await?
            .iter()
            .map(ui_game)
            .collect())
    }

    pub async fn set_mapping(&mut self, payload: &Value) -> Result<(), String> {
        let key = payload["key"].as_str().ok_or("任务编号无效")?;
        let game_id = positive_integer(&payload["gameId"]).ok_or("游戏编号或时间无效")?;
        let seconds = payload["seconds"]
            .as_f64()
            .filter(|n| n.is_finite() && (1.0..=86400.0).contains(n))
            .ok_or("游戏编号或时间无效")?;
        let area_id = optional_area(&payload["areaId"])?;
        let (activity_index, task_index) = self.task_position(key).ok_or("任务不存在，请刷新")?;
        let task = self.activities[activity_index]["tasks"][task_index].clone();
        validate_manual_task(&task, seconds)?;
        let platform = domain::task_platform(&task)?;
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        let area = if let Some(id) = area_id {
            Some(
                game["areaList"]
                    .as_array()
                    .and_then(|areas| {
                        areas
                            .iter()
                            .find(|area| positive_integer(&area["areaId"]) == Some(id))
                    })
                    .ok_or("区服编号无效")?
                    .clone(),
            )
        } else {
            None
        };
        let mut mapping = json!({"gameId":game_id,"gameName":game_name(&game),"seconds":seconds,"manual":true,"platformId":platform});
        if let Some(area) = area {
            mapping["areaId"] = area["areaId"].clone();
            mapping["areaName"] = area["name"].clone();
        }
        let mut mappings = self.mappings.clone();
        mappings[key] = mapping;
        let mut activities = self.activities.clone();
        activities[activity_index]["tasks"][task_index]["supported"] = json!(true);
        activities[activity_index]["tasks"][task_index]["reason"] = json!("");
        self.storage.write("mappings.json", &mappings).await?;
        self.mappings = mappings;
        let entries = self.entries.clone();
        let updated_at = self.updated_at.clone();
        self.save_catalog(&entries, &activities, &updated_at)
            .await?;
        self.activities = activities;
        Ok(())
    }

    pub async fn connect_session(&mut self, id: &str) -> Result<(), String> {
        let entry = self.entry(id)?.clone();
        self.obtain_session(entry["activeLink"].as_str().ok_or("活动链接缺失")?)
            .await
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

    pub(crate) async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String> {
        self.anniversary = Value::Null;
        if self.connection["connected"] != true {
            return Err("请先连接客户端，再刷新周年庆活动".to_owned());
        }
        if !self.logged_in().await? {
            return Err("请先在 biubiu 客户端登录".to_owned());
        }
        let response = self.ipc("anniversary_drop_page_get", json!({})).await?;
        let page =
            AnniversaryPage::deserialize(anniversary_data(&response).map_err(|e| e.message)?)
                .map_err(|_| "周年庆任务或场次数据格式无效".to_owned())?;
        let champion: ChampionGames = self
            .anniversary_api("championline.lottery.game.list")
            .await?;
        let winter: WinterSale = self
            .anniversary_api("anniversaryV2.winterSale.page.get")
            .await?;
        let progress = AnniversaryProgress {
            winter_game: self.winter_game(&page.tasks).await?,
            page,
            winter,
            champion_games: champion.games,
        };
        self.anniversary = json!(progress);
        Ok(progress)
    }

    async fn anniversary_api<T: serde::de::DeserializeOwned>(
        &mut self,
        api: &str,
    ) -> Result<T, String> {
        let response = self
            .ipc("anniversary_api", json!({"api":api,"data":{}}))
            .await?;
        T::deserialize(&anniversary_data(&response).map_err(|e| e.message)?["data"])
            .map_err(|_| "周年庆子活动数据格式无效".to_owned())
    }

    pub(crate) async fn anniversary_ipc(
        &mut self,
        command: &str,
        data: Value,
    ) -> Result<Value, ApiError> {
        let response = self.ipc(command, data).await.map_err(ApiError::unknown)?;
        let data = anniversary_data(&response)?;
        Ok(data.get("data").unwrap_or(data).clone())
    }

    async fn winter_game(
        &mut self,
        tasks: &[AnniversaryTask],
    ) -> Result<Option<WinterGame>, String> {
        let Some(task) = tasks
            .iter()
            .find(|task| task.task_code == "winterFreeGame" && task.status == "TODO")
        else {
            return Ok(None);
        };
        let requirement = domain::task_requirement(&json!({"type":7,"title":task.name}));
        if requirement["supported"] != true || requirement["platformId"] != domain::PC_PLATFORM {
            return Ok(None);
        }
        let seconds = requirement["seconds"].as_f64().unwrap();
        let Some(link) = task
            .target_url
            .as_deref()
            .and_then(|url| Url::parse(url).ok())
        else {
            return Ok(None);
        };
        let Some(game_set_id) = link
            .query_pairs()
            .find(|(key, _)| key == "gameSetId")
            .and_then(|(_, id)| id.parse::<std::num::NonZeroU64>().ok())
        else {
            return Ok(None);
        };
        let mut seen = HashSet::new();
        let mut page = 1;
        loop {
            let response = self
                .ipc(
                    "get-game-set-by-ids",
                    json!({"gameSetId":game_set_id,"page":page}),
                )
                .await?;
            let games = response["list"].as_array().ok_or("冬促游戏列表格式无效")?;
            let before = seen.len();
            let now = domain::now_ms();
            for game in games {
                let info = &game["gameInfo"];
                let Some(game_id) = positive_integer(&info["gameId"]) else {
                    continue;
                };
                seen.insert(game_id);
                let access = FreeAccess::from_game(info, false);
                let FreeAccess::Limited { end, .. } = access else {
                    continue;
                };
                let name = game_name(game);
                if info["platformId"] == domain::PC_PLATFORM
                    && !name.is_empty()
                    && game["areaList"].get(0).is_some()
                    && game["speedupModelList"].get(0).is_some()
                    && access.kind(now, seconds + SETTLEMENT_SECONDS).is_some()
                {
                    return Ok(Some(WinterGame {
                        game_id,
                        game_name: name.to_owned(),
                        seconds,
                        expires_at: end,
                    }));
                }
            }
            if seen.len() == before {
                return Ok(None);
            }
            page += 1;
        }
    }

    pub async fn status(&mut self) -> Result<Value, String> {
        let raw = self.evaluate_client(STATUS_QUERY).await?;
        normalize_status(&raw)
    }

    pub async fn start_game(
        &mut self,
        game_id: i64,
        area_id: Option<i64>,
        platform: i64,
    ) -> Result<(Value, Arc<dyn AccelerationMonitor>), String> {
        if !domain::supported_platform(platform) {
            return Err("任务平台无效".to_owned());
        }
        if game_id <= 0 || area_id.is_some_and(|id| id <= 0) {
            return Err("游戏或区服编号无效".to_owned());
        }
        let current = self.status().await?;
        if current["active"] == true {
            if domain::acceleration_matches(&current, game_id, platform, area_id)
                && self.owned_game_id == Some(game_id)
            {
                return Ok((current, self.cdp.as_ref().unwrap().clone()));
            }
            return Err(format!(
                "正在加速 {}，请先停止当前加速",
                text(&current["gameName"])
            ));
        }
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        let local = self
            .ipc("get-local-game-config", json!({"gameId":game_id}))
            .await?;
        let payload = start_payload(&game, &local, area_id)?;
        let selected_area = positive_integer(&payload["gameAreaDto"]["area"]["areaId"]);
        // Avoid claiming a different acceleration started while metadata was loading.
        let current = self.status().await?;
        if current["active"] == true {
            return Err(format!(
                "正在加速 {}，请先停止当前加速",
                text(&current["gameName"])
            ));
        }
        self.owned_game_id = Some(game_id);
        let result = self.ipc("start-accelerate", payload).await?;
        if result == false {
            let status = self.status().await?;
            return Err(format!(
                "客户端未允许加速（{}）",
                status
                    .get("blockType")
                    .filter(|v| !v.is_null())
                    .or_else(|| status.get("code").filter(|v| !v.is_null()))
                    .map(domain::value_id)
                    .unwrap_or_else(|| "请查看客户端提示".to_owned())
            ));
        }
        let status = timeout(Duration::from_secs(50), async {
            for _ in 0..45 {
                sleep(Duration::from_secs(1)).await;
                let status = self.status().await?;
                if domain::acceleration_matches(&status, game_id, platform, selected_area) {
                    return Ok(status);
                }
                if status["code"].as_i64().is_some_and(|code| code != 0) {
                    return Err(format!(
                        "加速失败：{}",
                        if text(&status["message"]).is_empty() {
                            domain::value_id(&status["code"])
                        } else {
                            text(&status["message"]).to_owned()
                        }
                    ));
                }
            }
            Err("等待加速成功超时，请在客户端检查状态".to_owned())
        })
        .await
        .map_err(|_| "等待加速成功超时，请在客户端检查状态".to_owned())??;
        Ok((status, self.cdp.as_ref().unwrap().clone()))
    }

    pub async fn stop_game(&mut self, game_id: i64) -> Result<(), String> {
        if game_id <= 0 {
            return Err("游戏编号无效".to_owned());
        }
        // 启动时恢复旧记录。本轮引擎提前写入的启动意图不能证明客户端已收到启动请求。
        if self.owned_game_id != Some(game_id) {
            return Ok(());
        }
        let current = self.status().await?;
        if current["active"] != true || current["gameId"].as_i64() != Some(game_id) {
            self.owned_game_id = None;
            return Ok(());
        }
        // Check the ID and stop in the same renderer promise, narrowing the race
        // with a user manually switching games between separate CDP round trips.
        let expression = format!("(async()=>{{const s=await window.ipc.send({{command:'get-accelerate-data',data:{{}}}});if(s?.code===0&&s.gameId==={game_id}){{await window.ipc.send({{command:'stop-accelerate',data:{{}}}});return true;}}return false;}})()");
        self.evaluate_client(&expression).await?;
        let result = timeout(Duration::from_secs(12), async {
            for _ in 0..20 {
                let status = self.status().await?;
                if status["active"] != true || status["gameId"].as_i64() != Some(game_id) {
                    return Ok(());
                }
                sleep(Duration::from_millis(500)).await;
            }
            Err("停止加速后状态未确认".to_owned())
        })
        .await
        .map_err(|_| "停止加速后状态未确认".to_owned())?;
        if result.is_ok() {
            self.owned_game_id = None;
        }
        result
    }

    pub async fn open_activity(&mut self, id: &str) -> Result<(), String> {
        self.entry(id)?;
        self.open_url(&domain::public_url(id), "AutoBiubiu 活动")
            .await
    }

    pub async fn claim(&mut self, id: &str, task_id: &Value) -> Result<Value, ApiError> {
        self.entry(id).map_err(ApiError::known)?;
        if !(task_id.is_number() || task_id.as_str().is_some_and(|s| !s.is_empty())) {
            return Err(ApiError::known("任务编号无效"));
        }
        let task = self
            .activities
            .iter()
            .find(|activity| activity["id"] == id)
            .and_then(|activity| activity["tasks"].as_array())
            .and_then(|tasks| tasks.iter().find(|task| task["id"] == *task_id))
            .ok_or_else(|| ApiError::known("任务不存在，请刷新活动"))?;
        if let Some(reason) = domain::mobile_task_reason(task) {
            return Err(ApiError::known(reason));
        }
        self.request(
            "/reportTaskFinish",
            json!({"activityUuid":id,"taskId":task_id}),
        )
        .await
    }

    pub async fn draw(&mut self, id: &str) -> Result<Value, ApiError> {
        self.entry(id).map_err(ApiError::known)?;
        self.request("/draw", json!({"activityUuid":id})).await
    }

    pub async fn prize(&mut self, id: &str, inventory: &Value) -> Result<Value, String> {
        self.entry(id)?;
        if !(inventory.is_number() || inventory.as_str().is_some_and(|s| !s.is_empty())) {
            return Err("奖品记录编号无效".to_owned());
        }
        self.request(
            "/getActiveAwardDetail",
            json!({"activityUuid":id,"inventoryDetailId":inventory}),
        )
        .await
        .map_err(|error| error.message)
    }

    fn entry(&self, id: &str) -> Result<&Value, String> {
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
        entries: &[Value],
        activities: &[Value],
        updated_at: &Value,
    ) -> Result<(), String> {
        let mut mappings = self.mappings.clone();
        // 新详情可能移除旧任务；先依据已有缓存清理，再依据刷新后的任务要求清理。
        discard_mobile_mappings(&mut mappings, &self.activities);
        discard_mobile_mappings(&mut mappings, activities);
        if mappings != self.mappings {
            self.storage.write("mappings.json", &mappings).await?;
            self.mappings = mappings;
        }
        self.storage
            .write(
                "activities.json",
                &json!({"entries":entries,"activities":activities,"updatedAt":updated_at}),
            )
            .await
    }

    async fn public_info(&self, entry: &Value) -> Result<Value, String> {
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
        domain::simplify_activity(entry, &state["actInfo"], &state["actConfig"])
    }

    async fn private_info(&self, entry: &Value) -> Result<Value, String> {
        let id = entry_id(entry)?;
        let info = read_active_info(|| self.request("", json!({"activityUuid":id})))
            .await
            .map_err(|error| {
                format!(
                    "{}（{id}）读取进度失败：{error}",
                    text(&entry["activeName"])
                )
            })?;
        let config = info["frontMaterial"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or(json!({}));
        domain::simplify_activity(entry, &info, &config)
    }

    async fn search_raw(&mut self, keyword: &str, platform: i64) -> Result<Vec<Value>, String> {
        if keyword.trim().is_empty() || keyword.encode_utf16().count() > 80 {
            return Err("搜索词无效".to_owned());
        }
        if !domain::supported_platform(platform) {
            return Err("游戏搜索平台无效".to_owned());
        }
        let result = self.ipc("search-game-list-combine", json!({"keyword":keyword,"searchPlatformIds":[platform],"page":{"page":1,"size":30},"isLimitedFree":false})).await?;
        if result["success"] != true {
            return Err(format!("游戏搜索失败：{keyword}"));
        }
        let list = result["list"].as_array().ok_or("游戏搜索列表格式无效")?;
        let candidates = list
            .iter()
            .filter(|game| {
                game["gameInfo"]["platformId"].as_i64() == Some(platform)
                    && positive_integer(&game["gameInfo"]["gameId"]).is_some()
            })
            .cloned()
            .collect::<Vec<_>>();
        if candidates.is_empty() && !list.is_empty() {
            let raw_candidates = Value::Array(
                list.iter()
                    .map(|candidate| {
                        let game = &candidate["gameInfo"];
                        json!({
                            "gameId":game["gameId"],
                            "platformId":game["platformId"],
                            "aliasName":game["aliasName"],
                            "gameName":game["gameName"],
                            "originName":game["originName"],
                            "aliasSearchName":game["aliasSearchName"]
                        })
                    })
                    .collect(),
            );
            let _ = self
                .storage
                .log(&json!({
                    "time":domain::now_ms(),
                    "level":"debug",
                    "message":format!(
                        "游戏搜索原始响应全部被过滤：keyword={keyword:?} requestedPlatform={platform} rawCandidates={raw_candidates}"
                    )
                }))
                .await;
        }
        Ok(candidates)
    }

    pub(crate) async fn free_catalog(&mut self) -> Result<HashSet<i64>, String> {
        let response = self.ipc("get-free-game-library", json!({})).await?;
        free_catalog_ids(&response)
    }

    pub(crate) async fn free_access(
        &mut self,
        game_id: i64,
        platform: i64,
        in_free_catalog: bool,
    ) -> Result<FreeAccess, String> {
        let game = self.game(game_id).await?;
        validate_game_platform(&game, platform)?;
        Ok(FreeAccess::from_game(&game["gameInfo"], in_free_catalog))
    }

    async fn game(&mut self, game_id: i64) -> Result<Value, String> {
        let games = self.ipc("get-games-by-ids", json!([game_id])).await?;
        games
            .as_array()
            .and_then(|games| {
                games
                    .iter()
                    .find(|g| positive_integer(&g["gameInfo"]["gameId"]) == Some(game_id))
            })
            .cloned()
            .ok_or_else(|| format!("游戏已下架或不可用：{game_id}"))
    }

    async fn resolve_games(&mut self) -> Result<(), String> {
        let mut cache: HashMap<(String, i64), Vec<Value>> = HashMap::new();
        let mut mappings = self.mappings.clone();
        discard_mobile_mappings(&mut mappings, &self.activities);
        for activity in self.activities.clone() {
            for task in activity["tasks"].as_array().into_iter().flatten() {
                if domain::mobile_task_reason(task).is_some() {
                    continue;
                }
                let key = format!(
                    "{}:{}",
                    domain::value_id(&activity["id"]),
                    domain::value_id(&task["id"])
                );
                let platform = match domain::task_platform(task) {
                    Ok(platform) => platform,
                    Err(_) => continue,
                };
                discard_mismatched_mapping(&mut mappings, &key, platform);
                if task["supported"] != true || mappings[&key]["manual"] == true {
                    continue;
                }
                let query = match domain::normalize_name(text(&task["gameName"])).as_str() {
                    "apex" => "Apex英雄",
                    "pubg" => "绝地求生",
                    "cod" => "使命召唤系列",
                    _ => text(&task["gameName"]),
                }
                .to_owned();
                if query.is_empty() {
                    continue;
                }
                let mut matched_game = None;
                let mut search_diagnostics = Vec::new();
                for search_term in domain::game_search_terms(&query) {
                    let cache_key = (search_term.clone(), platform);
                    if !cache.contains_key(&cache_key) {
                        // 同名主机条目不能复用 PC 或另一主机平台的搜索结果。
                        match self.search_raw(&search_term, platform).await {
                            Ok(games) => {
                                cache.insert(cache_key.clone(), games);
                            }
                            Err(error) => {
                                search_diagnostics
                                    .push(format!("keyword={search_term:?} searchError={error:?}"));
                                cache.insert(cache_key.clone(), Vec::new());
                            }
                        }
                    }
                    let candidates = &cache[&cache_key];
                    search_diagnostics.push(format!(
                        "keyword={search_term:?} candidates={}",
                        Value::Array(
                            candidates
                                .iter()
                                .map(|candidate| {
                                    let game = &candidate["gameInfo"];
                                    json!({
                                        "gameId":game["gameId"],
                                        "platformId":game["platformId"],
                                        "aliasName":game["aliasName"],
                                        "gameName":game["gameName"],
                                        "originName":game["originName"],
                                        "aliasSearchName":game["aliasSearchName"]
                                    })
                                })
                                .collect()
                        )
                    ));
                    matched_game = domain::choose_game(&query, candidates);
                    if matched_game.is_some() {
                        break;
                    }
                }
                let Some(game) = matched_game else {
                    let _ = self
                        .storage
                        .log(&json!({
                            "time":domain::now_ms(),
                            "level":"debug",
                            "message":format!(
                                "游戏自动匹配未命中：activityId={} taskId={} gameName={query:?} platformId={platform}; {}",
                                domain::value_id(&activity["id"]),
                                domain::value_id(&task["id"]),
                                search_diagnostics.join("; ")
                            )
                        }))
                        .await;
                    continue;
                };
                let traditional = text(&task["title"]).contains("繁中");
                let area = if traditional {
                    game["areaList"]
                        .as_array()
                        .and_then(|areas| areas.iter().find(|a| text(&a["name"]).contains("繁中")))
                } else {
                    None
                };
                if traditional && area.is_none() {
                    continue;
                }
                let mut mapping = json!({"gameId":game["gameInfo"]["gameId"],"gameName":game_name(&game),"manual":false,"platformId":platform});
                if let Some(area) = area {
                    mapping["areaId"] = area["areaId"].clone();
                    mapping["areaName"] = area["name"].clone();
                }
                mappings[&key] = mapping;
            }
        }
        self.storage.write("mappings.json", &mappings).await?;
        self.mappings = mappings;
        Ok(())
    }

    async fn targets(&self) -> Result<Vec<Value>, String> {
        let response = self
            .local_http
            .get(format!(
                "http://127.0.0.1:{}/json/list",
                self.client_settings.debug_port
            ))
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    "本地调试端口响应超时".to_owned()
                } else {
                    "本地调试连接失败，请点击“连接客户端”".to_owned()
                }
            })?;
        if !response.status().is_success() {
            return Err("读取 biubiu 调试页面失败".to_owned());
        }
        let bytes = bounded_body(response).await.map_err(|e| e.message)?;
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .ok_or_else(|| "本地调试页面列表格式无效".to_owned())
    }

    async fn attach_client(&mut self) -> Result<(), String> {
        let pages = self.targets().await?;
        let target = pages
            .iter()
            .find(|page| is_renderer(page, true))
            .or_else(|| pages.iter().find(|page| is_renderer(page, false)))
            .ok_or("没有找到 biubiu 主页面，请点击“连接客户端”")?;
        let mut cdp = Cdp::connect(
            text(&target["webSocketDebuggerUrl"]),
            self.client_settings.debug_port,
        )
        .await?;
        if cdp.evaluate("!!window.ipc?.send").await? != true {
            return Err("客户端接口版本不兼容".to_owned());
        }
        self.cdp = Some(Arc::new(Mutex::new(cdp)));
        self.connection["connected"] = json!(true);
        Ok(())
    }

    async fn ipc(&mut self, command: &str, data: Value) -> Result<Value, String> {
        let expression = format!(
            "window.ipc.send({})",
            json!({"command":command,"data":data})
        );
        self.evaluate_client(&expression).await
    }

    async fn evaluate_client(&mut self, expression: &str) -> Result<Value, String> {
        if self.cdp.is_none() {
            self.attach_client().await?;
        }
        let result = self
            .cdp
            .as_ref()
            .ok_or("客户端尚未连接")?
            .lock()
            .await
            .evaluate(expression)
            .await;
        if result.is_err() {
            self.clear_connection();
        }
        result
    }

    async fn logged_in(&mut self) -> Result<bool, String> {
        self.read_membership(false).await
    }

    pub async fn refresh_membership(&mut self) -> Result<Value, String> {
        // 单独刷新不启动或重启客户端；沿用用户明确建立的连接。
        if self.connection["connected"] != true {
            return Err("请先连接客户端，再刷新会员信息".to_owned());
        }
        self.read_membership(true).await?;
        Ok(self.membership.clone())
    }

    async fn read_membership(&mut self, refresh: bool) -> Result<bool, String> {
        self.membership = crate::membership::unavailable();
        let expression = if refresh {
            format!(
                "(async()=>{{await window.ipc.send({{command:'update-user-info'}});return await {};}})()",
                crate::membership::READ_USER_MEMBERSHIP
            )
        } else {
            crate::membership::READ_USER_MEMBERSHIP.to_owned()
        };
        let user = self.evaluate_client(&expression).await?;
        let logged_in = user["loggedIn"] == true;
        self.connection["loggedIn"] = json!(logged_in);
        self.membership = crate::membership::normalize(&user, domain::now_ms());
        if !logged_in {
            self.session = None;
            self.authenticated = false;
            self.anniversary = Value::Null;
        }
        Ok(logged_in)
    }

    async fn open_url(&mut self, url: &str, title: &str) -> Result<(), String> {
        let url = domain::public_url(&domain::activity_id(url)?);
        self.ipc(
            "open-webview",
            json!({"url":url,"title":title,"width":1200,"height":700}),
        )
        .await?;
        Ok(())
    }

    async fn obtain_session(&mut self, first_url: &str) -> Result<(), String> {
        let id = domain::activity_id(first_url)?;
        self.session = None;
        self.authenticated = false;
        if !self.logged_in().await? {
            self.connection["loggedIn"] = json!(false);
            return Err("请先在 biubiu 客户端登录".to_owned());
        }
        let mut page = official_page(&self.targets().await?, &id);
        let opened = page.is_none();
        let session = async {
            if page.is_none() {
                self.open_url(&domain::public_url(&id), "AutoBiubiu 连接活动").await?;
                let deadline = Instant::now() + Duration::from_secs(20);
                while page.is_none() && Instant::now() < deadline {
                    sleep(Duration::from_millis(500)).await;
                    page = official_page(&self.targets().await?, &id);
                }
            }
            let page = page.ok_or("官方活动页未打开")?;
            let mut cdp = Cdp::connect(
                text(&page["webSocketDebuggerUrl"]),
                self.client_settings.debug_port,
            )
            .await?;
            let mut ready = false;
            timeout(Duration::from_secs(20), async {
                for _ in 0..30 {
                    // Recheck the live origin; a target may navigate after /json/list.
                    ready = cdp.evaluate(&format!("location.origin==={}&&location.pathname==={}&&!!window.__INITIAL_STATE__?.userInfo", json!(ORIGIN), json!(ROUTE))).await? == true;
                    if ready { break; }
                    sleep(Duration::from_millis(500)).await;
                }
                Ok::<(), String>(())
            }).await.map_err(|_| "活动页登录检查超时".to_owned())??;
            if !ready {
                return Err("活动页尚未登录，请在客户端重新打开活动".to_owned());
            }
            let user_agent = cdp.evaluate("navigator.userAgent").await?;
            let cookies = cdp
                .send(
                    "Network.getCookies",
                    json!({"urls":[format!("{ORIGIN}{ROUTE}")]}),
                )
                .await?;
            ActivitySession::new(
                text(&user_agent),
                &cookies["cookies"],
            )
        }
        .await;
        // BrowserView 的关闭不会释放原生外壳及主窗口遮罩，必须关闭本次打开的外壳。
        let closed = async {
            if !opened {
                return Ok(());
            }
            for frame in self
                .targets()
                .await?
                .iter()
                .filter(|target| text(&target["url"]).ends_with("/renderer/webview.html"))
            {
                let mut cdp = Cdp::connect(
                    text(&frame["webSocketDebuggerUrl"]),
                    self.client_settings.debug_port,
                )
                .await?;
                if cdp
                    .evaluate("(document.body?.innerText||'').includes('AutoBiubiu 连接活动')")
                    .await?
                    == true
                {
                    if let Err(error) = cdp.evaluate("window.windowManager.close()").await {
                        if !matches!(
                            error.as_str(),
                            "biubiu 连接已断开" | "biubiu 调试连接读取失败"
                        ) {
                            return Err(error);
                        }
                    }
                }
            }
            Ok::<(), String>(())
        }
        .await;
        let session = session?;
        closed?;
        self.session = Some(session);
        self.authenticated = true;
        self.connection = json!({"connected":true,"loggedIn":true});
        Ok(())
    }

    async fn request(&self, action: &str, mut data: Value) -> Result<Value, ApiError> {
        if !matches!(
            action,
            "" | "/reportTaskFinish"
                | "/draw"
                | "/getActiveAwardDetail"
                | "/myprizes"
                | "/claimFreeGift"
        ) {
            return Err(ApiError::known("未知活动操作"));
        }
        let id = data["activityUuid"]
            .as_str()
            .ok_or_else(|| ApiError::known("活动编号无效"))?
            .to_owned();
        validate_id(&id).map_err(ApiError::known)?;
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| ApiError::known("活动登录态尚未连接"))?;
        let url = Url::parse(&format!("{ORIGIN}{ROUTE}{action}"))
            .map_err(|_| ApiError::known("活动地址无效"))?;
        let headers = session.headers(&url, &id)?;
        #[cfg(test)]
        let request_url = self
            .request_base
            .as_ref()
            .map(|base| base.join(&format!("{ROUTE}{action}")))
            .transpose()
            .map_err(|_| ApiError::known("测试活动地址无效"))?
            .unwrap_or_else(|| url.clone());
        #[cfg(not(test))]
        let request_url = url.clone();
        data["actId"] = Value::Null;
        // No application-level retries: the queue must reconcile any unknown result.
        let response = self
            .public_http
            .post(request_url)
            .headers(headers)
            .json(&data)
            .send()
            .await
            .map_err(|_| ApiError::unknown("活动接口连接失败或超时，操作结果待核对"))?;
        let status = response.status();
        let bytes = bounded_body(response).await?;
        // 与旧实现一致，非成功 HTTP 响应不作为确定的业务拒绝；代理错误页也可能带 code。
        if !status.is_success() {
            return Err(ApiError::unknown(format!(
                "活动接口 HTTP {}，操作结果待核对",
                status.as_u16()
            )));
        }
        let parsed = serde_json::from_slice::<Value>(&bytes)
            .map_err(|_| ApiError::unknown("活动接口响应不是有效 JSON，操作结果待核对"))?;
        api_data(&parsed)
    }

    async fn launch_client(&self) -> Result<(), String> {
        let executable = PathBuf::from(&self.client_settings.executable_path);
        let port = self.client_settings.debug_port;
        tokio::task::spawn_blocking(move || {
            crate::client_platform::launch_client(&executable, port)
        })
        .await
        .map_err(|e| format!("启动客户端任务失败：{e}"))?
    }
}

struct Cdp {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl Cdp {
    async fn connect(address: &str, port: u16) -> Result<Self, String> {
        let address = local_websocket_url(address, port)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_BODY))
            .max_frame_size(Some(MAX_BODY));
        let (socket, _) = timeout(
            Duration::from_secs(5),
            connect_async_with_config(address.as_str(), Some(config), false),
        )
        .await
        .map_err(|_| "本地调试连接超时".to_owned())?
        .map_err(|_| "本地调试连接失败".to_owned())?;
        Ok(Self { socket, next_id: 0 })
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        timeout(CDP_TIMEOUT, async {
            self.socket
                .send(Message::Text(
                    json!({"id":id,"method":method,"params":params})
                        .to_string()
                        .into(),
                ))
                .await
                .map_err(|_| "biubiu 连接已断开".to_owned())?;
            while let Some(frame) = self.socket.next().await {
                let frame = frame.map_err(|_| "biubiu 调试连接读取失败".to_owned())?;
                let bytes = match frame {
                    Message::Text(text) => text.as_bytes().to_vec(),
                    Message::Binary(bytes) => bytes.to_vec(),
                    Message::Ping(bytes) => {
                        self.socket
                            .send(Message::Pong(bytes))
                            .await
                            .map_err(|_| "biubiu 连接已断开".to_owned())?;
                        continue;
                    }
                    Message::Close(_) => return Err("biubiu 连接已断开".to_owned()),
                    _ => continue,
                };
                let message: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| "本地调试响应格式无效".to_owned())?;
                if message["id"].as_u64() != Some(id) {
                    continue;
                }
                if message.get("error").is_some() {
                    return Err(format!("客户端调试命令 {method} 失败"));
                }
                return message
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "本地调试响应缺少结果".to_owned());
            }
            Err("biubiu 连接已断开".to_owned())
        })
        .await
        .map_err(|_| format!("{method} 超时，操作结果待核对"))?
    }

    async fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
        let result = self
            .send(
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err("客户端接口执行失败，请检查客户端状态".to_owned());
        }
        // JavaScript undefined is intentionally represented as JSON null.
        let remote = result
            .get("result")
            .filter(|v| v.is_object())
            .ok_or("客户端接口结果格式无效")?;
        if remote.get("value").is_none() && remote["type"] != "undefined" {
            return Err("客户端接口未返回可读取的数据".to_owned());
        }
        Ok(remote["value"].clone())
    }
}

fn http_client(duration: Duration, use_system_proxy: bool) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5).min(duration))
        .timeout(duration)
        .http1_only();
    if !use_system_proxy {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|_| "建立网络客户端失败".to_owned())
}

async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, ApiError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY as u64)
    {
        return Err(ApiError::unknown("接口响应过大，操作结果待核对"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ApiError::unknown("接口响应读取失败或超时，操作结果待核对"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(ApiError::unknown("接口响应过大，操作结果待核对"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn local_websocket_url(address: &str, port: u16) -> Result<Url, String> {
    let mut url = Url::parse(address).map_err(|_| "本地调试地址无效".to_owned())?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(host)) => host == "localhost",
        None => false,
    };
    if !local
        || url.scheme() != "ws"
        || url.port_or_known_default() != Some(port)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
        || !url.path().starts_with("/devtools/page/")
    {
        return Err("调试地址必须指向指定端口的本机页面".to_owned());
    }
    // Never resolve a name returned by a debug endpoint through DNS.
    if url.host_str() == Some("localhost") {
        url.set_host(Some("127.0.0.1"))
            .map_err(|_| "本地调试地址无效".to_owned())?;
    }
    Ok(url)
}

fn is_renderer(page: &Value, exact: bool) -> bool {
    let url = text(&page["url"]);
    if page["type"].as_str().is_some_and(|kind| kind != "page") {
        return false;
    }
    if exact {
        url.ends_with("/renderer/index.html")
    } else {
        url.contains("/renderer/index.html") && !url.contains("background")
    }
}

fn official_page(pages: &[Value], id: &str) -> Option<Value> {
    pages
        .iter()
        .find(|p| domain::activity_id(text(&p["url"])).ok().as_deref() == Some(id))
        .or_else(|| {
            pages
                .iter()
                .find(|p| domain::activity_id(text(&p["url"])).is_ok())
        })
        .cloned()
}

struct ActivitySession {
    user_agent: HeaderValue,
    cookies: Vec<SessionCookie>,
}
struct SessionCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: Option<f64>,
    secure: bool,
}

impl ActivitySession {
    fn new(user_agent: &str, raw: &Value) -> Result<Self, String> {
        let user_agent = HeaderValue::from_str(user_agent)
            .map_err(|_| "客户端 User-Agent 格式无效".to_owned())?;
        let mut cookies = Vec::new();
        for cookie in raw.as_array().ok_or("客户端 Cookie 列表格式无效")? {
            let name = text(&cookie["name"]);
            let value = text(&cookie["value"]);
            let domain = text(&cookie["domain"]).to_ascii_lowercase();
            if !matches!(
                domain.trim_start_matches('.'),
                "www.biubiu001.com" | "biubiu001.com"
            ) {
                continue;
            }
            // CDP 返回的是 Chromium 已保存的原始值，不局限于 RFC 的 cookie-octet。
            // 保留逗号、空格、引号、反斜杠和 UTF-8；转义会改变登录态或签名。
            // 仍拦截控制字符与 Cookie 分隔符，避免改变请求头或注入额外 Cookie。
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || value.bytes().any(|b| b.is_ascii_control() || b == b';')
            {
                return Err("客户端 Cookie 格式无效".to_owned());
            }
            cookies.push(SessionCookie {
                name: name.to_owned(),
                value: value.to_owned(),
                domain,
                path: cookie["path"].as_str().unwrap_or("/").to_owned(),
                expires: cookie["expires"].as_f64(),
                secure: cookie["secure"].as_bool().unwrap_or(false),
            });
        }
        if cookies.is_empty() {
            return Err("活动登录态尚未连接".to_owned());
        }
        Ok(Self {
            user_agent,
            cookies,
        })
    }

    fn headers(&self, url: &Url, id: &str) -> Result<HeaderMap, ApiError> {
        if url.origin().ascii_serialization() != ORIGIN || !url.path().starts_with(ROUTE) {
            return Err(ApiError::known("会话请求地址无效"));
        }
        let mut cookies: Vec<_> = self
            .cookies
            .iter()
            .filter(|cookie| cookie.matches(url, domain::now_ms() as f64 / 1000.0))
            .collect();
        cookies.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        if cookies.is_empty() {
            return Err(ApiError::known("活动登录态已过期，请重新连接"));
        }
        let csrf = cookies
            .iter()
            .find(|cookie| cookie.name == "csrfToken")
            .map(|c| percent_decode(&c.value))
            .transpose()
            .map_err(ApiError::known)?
            .unwrap_or_default();
        let cookie = cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ");
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert(USER_AGENT, self.user_agent.clone());
        headers.insert(ORIGIN_HEADER, HeaderValue::from_static(ORIGIN));
        headers.insert(
            REFERER,
            HeaderValue::from_str(&domain::public_url(id))
                .map_err(|_| ApiError::known("活动地址无效"))?,
        );
        let mut cookie =
            HeaderValue::from_str(&cookie).map_err(|_| ApiError::known("活动 Cookie 格式无效"))?;
        cookie.set_sensitive(true);
        let mut csrf =
            HeaderValue::from_str(&csrf).map_err(|_| ApiError::known("活动 CSRF 字段格式无效"))?;
        csrf.set_sensitive(true);
        headers.insert(COOKIE, cookie);
        headers.insert("x-csrf-token", csrf);
        headers.insert("x-app-code", HeaderValue::from_static(""));
        Ok(headers)
    }
}

impl SessionCookie {
    fn matches(&self, url: &Url, now: f64) -> bool {
        if self.secure && url.scheme() != "https" {
            return false;
        }
        if self.expires.is_some_and(|time| time > 0.0 && time <= now) {
            return false;
        }
        let host = url.host_str().unwrap_or("");
        let domain = self.domain.trim_start_matches('.');
        let domain_matches = host == domain
            || (self.domain.starts_with('.') && host.ends_with(&format!(".{domain}")));
        let path_matches = url.path() == self.path
            || (url.path().starts_with(&self.path)
                && (self.path.ends_with('/')
                    || url.path().as_bytes().get(self.path.len()) == Some(&b'/')));
        domain_matches && path_matches
    }
}

fn percent_decode(value: &str) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(value.len());
    let source = value.as_bytes();
    let mut index = 0;
    while index < source.len() {
        if source[index] == b'%' {
            let pair = source
                .get(index + 1..index + 3)
                .ok_or("活动 CSRF 编码无效")?;
            let high = char::from(pair[0])
                .to_digit(16)
                .ok_or("活动 CSRF 编码无效")?;
            let low = char::from(pair[1])
                .to_digit(16)
                .ok_or("活动 CSRF 编码无效")?;
            bytes.push((high * 16 + low) as u8);
            index += 3;
        } else {
            bytes.push(source[index]);
            index += 1;
        }
    }
    String::from_utf8(bytes).map_err(|_| "活动 CSRF 编码无效".to_owned())
}

// 领取后的详情可能短暂缺失。只补读活动详情，领取和抽奖请求不能重发。
async fn read_active_info<F>(mut read: impl FnMut() -> F) -> Result<Value, String>
where
    F: std::future::Future<Output = Result<Value, ApiError>>,
{
    for attempt in 0..2 {
        if attempt > 0 {
            sleep(Duration::from_secs(1)).await;
        }
        let mut data = read().await.map_err(|error| error.message)?;
        if data["activeInfo"].is_object() {
            return Ok(data["activeInfo"].take());
        }
    }
    Err("连续两次未返回有效的活动详情（activeInfo）".to_owned())
}

fn api_data(result: &Value) -> Result<Value, ApiError> {
    if !result.is_object() {
        return Err(ApiError::unknown("活动接口响应格式无效，操作结果待核对"));
    }
    let state = result.get("state").filter(|v| !v.is_null()).or_else(|| {
        result
            .get("data")
            .and_then(|d| d.get("state"))
            .filter(|v| !v.is_null())
    });
    let mut success_state = false;
    if let Some(state) = state {
        let code = state
            .get("code")
            .filter(|v| v.is_number() || v.is_string())
            .ok_or_else(|| ApiError::unknown("活动接口状态格式无效，操作结果待核对"))?;
        let code = domain::value_id(code);
        if code != "200" && code != "2000000" {
            let message = state["msg"]
                .as_str()
                .or_else(|| state["message"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("活动操作失败");
            return Err(ApiError::known(format!("{message}（{code}）")));
        }
        success_state = true;
    }
    if result["success"] == false || result["data"]["success"] == false {
        // 只有明确业务状态码才允许队列清除 pending，裸 success=false 不足以核对结果。
        return Err(ApiError::unknown("活动接口报告操作失败，操作结果待核对"));
    }
    if let Some(data) = result.get("data") {
        if data.is_object() || data.is_array() || success_state || result["success"] == true {
            return Ok(data.clone());
        }
    }
    if success_state || result["success"] == true {
        return Ok(Value::Null);
    }
    Err(ApiError::unknown(
        "活动接口响应缺少业务结果，操作结果待核对",
    ))
}

fn clean_entry(entry: &Value) -> Result<Value, String> {
    let id = entry_id(entry)?;
    // Do not cache session-bearing query parameters or arbitrary account metadata.
    let mut clean =
        json!({"activeLink":domain::public_url(&id),"activeName":text(&entry["activeName"])});
    for key in ["activeCoverImg", "startTime", "endTime"] {
        if let Some(value) = entry.get(key) {
            clean[key] = value.clone();
        }
    }
    Ok(clean)
}

fn center_entries(result: &Value, cached: &[Value]) -> Result<Vec<Value>, String> {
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
                    let link = entry["activeLink"].as_str().unwrap();
                    if seen.contains_key(link) {
                        continue;
                    }
                    seen.insert(link.to_owned(), entries.len());
                    entry["manual"] = json!(false);
                    entries.push(entry);
                }
            }
        }
    }
    for entry in cached.iter().filter(|entry| entry["manual"] == true) {
        let link = entry["activeLink"].as_str().unwrap();
        if let Some(&index) = seen.get(link) {
            entries[index]["manual"] = json!(true);
            continue;
        }
        seen.insert(link.to_owned(), entries.len());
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
fn entry_id(entry: &Value) -> Result<String, String> {
    domain::activity_id(entry["activeLink"].as_str().ok_or("活动链接缺失")?)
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
fn discard_mismatched_mapping(mappings: &mut Value, key: &str, platform: i64) {
    let saved_platform = mappings[key]
        .get("platformId")
        .filter(|value| !value.is_null())
        .map_or(Some(domain::PC_PLATFORM), Value::as_i64);
    if saved_platform != Some(platform) {
        if let Some(mappings) = mappings.as_object_mut() {
            mappings.remove(key);
        }
    }
}

fn discard_mobile_mappings(mappings: &mut Value, activities: &[Value]) {
    let Some(mappings) = mappings.as_object_mut() else {
        return;
    };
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
    if task["type"].as_i64() != Some(7)
        || plan["groups"]
            .as_array()
            .is_none_or(|groups| groups.is_empty())
    {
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
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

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
            let session = ActivitySession::new("fixture", &json!([
                {"name":"csrfToken","value":"test-token","domain":"www.biubiu001.com","path":"/"},
                {"name":"browserValue","value":value,"domain":".biubiu001.com","path":"/"}
            ]))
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
            entries[0],
            json!({"activeLink":domain::public_url("a"),"activeName":"A","manual":false})
        );
        let manual = json!({"activeLink":domain::public_url("b"),"activeName":"B","manual":true});
        let merged = center_entries(
            &result,
            &[
                json!({"activeLink":domain::public_url("a"),"activeName":"旧名称","manual":true}),
                manual.clone(),
                json!({"activeLink":domain::public_url("c"),"manual":false}),
            ],
        )
        .unwrap();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["activeName"], "A");
        assert_eq!(merged[0]["manual"], true);
        assert_eq!(merged[1], manual);
        assert_eq!(
            center_entries(&json!({"success":true,"data":{}}), &merged).unwrap(),
            merged
        );
    }

    #[test]
    fn game_payload_preserves_pc_protocol_and_explicit_area() {
        let game = json!({"gameInfo":{"gameId":1,"platformId":6,"aliasName":"Game","gameName":"English"},
            "areaList":[{"areaId":10,"name":"一区"},{"areaId":20,"name":"二区"}],"speedupModelList":[{"speedupModelId":3},{"speedupModelId":4}]});
        let payload = start_payload(&game, &json!({"area":"20","accMode":4}), None).unwrap();
        assert_eq!(payload["gameAreaDto"]["area"]["areaId"], 20);
        assert_eq!(payload["gameAreaDto"]["accMode"]["speedupModelId"], 4);
        assert_eq!(payload["gameAreaDto"]["accPod"]["id"], "auto");
        assert_eq!(payload["useGiftVip"], false);
        assert!(start_payload(&game, &json!({}), Some(99)).is_err());
        assert_eq!(ui_game(&game)["english"], "English");
    }

    #[test]
    fn console_payloads_preserve_platform_and_catalog_acceleration_mode() {
        for platform in [7, 8, 9, 10] {
            let game = json!({"gameInfo":{"gameId":42,"platformId":platform,"aliasName":"主机游戏"},
                "areaList":[{"areaId":1251,"name":"全球服"}],"speedupModelList":[{"speedupModelId":4}]});
            validate_game_platform(&game, platform).unwrap();
            assert!(validate_game_platform(&game, 6).is_err());
            let payload = start_payload(&game, &json!({"accMode":3}), None).unwrap();
            assert_eq!(payload["gameData"]["gameInfo"]["platformId"], platform);
            assert_eq!(payload["gameAreaDto"]["accMode"]["speedupModelId"], 4);
            assert_eq!(ui_game(&game)["platformId"], platform);
            assert_eq!(
                normalize_status(&json!({"code":0,"gameId":42,"gameData":game})).unwrap()
                    ["platformId"],
                platform
            );
        }
    }

    #[test]
    fn stale_console_mappings_are_removed_without_discarding_pc_or_valid_manual_choices() {
        let mut mappings = json!({
            "legacy":{"gameId":11001121,"manual":true},
            "wrong":{"gameId":11001121,"platformId":6},
            "valid":{"gameId":42,"platformId":8,"manual":true},
            "pc":{"gameId":1,"manual":true}
        });
        for key in ["legacy", "wrong", "valid"] {
            discard_mismatched_mapping(&mut mappings, key, 8);
        }
        discard_mismatched_mapping(&mut mappings, "pc", 6);
        assert!(mappings.get("legacy").is_none());
        assert!(mappings.get("wrong").is_none());
        assert_eq!(mappings["valid"]["gameId"], 42);
        assert_eq!(mappings["pc"]["gameId"], 1);
        assert!(validate_manual_task(
            &json!({"id":1,"type":7,"title":"加速《GTA6》PS端10min"}),
            600.0
        )
        .is_ok());
        assert!(validate_manual_task(
            &json!({"id":2,"type":7,"title":"加速《GTA6》Xbox端10min"}),
            600.0
        )
        .is_ok());
    }

    #[tokio::test]
    async fn console_start_verifies_platform_and_stop_respects_a_game_switch() {
        for platform in [8, 9] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let game = json!({"gameInfo":{"gameId":42,"platformId":platform,"aliasName":"GTA6"},
                    "areaList":[{"areaId":7,"name":"全球服"}],"speedupModelList":[{"speedupModelId":4}]});
                let commands = [
                    "get-accelerate-data",
                    "get-games-by-ids",
                    "get-local-game-config",
                    "get-accelerate-data",
                    "start-accelerate",
                    "get-accelerate-data",
                ];
                for (step, command) in commands.iter().enumerate() {
                    let request: Value = serde_json::from_str(
                        &ws.next().await.unwrap().unwrap().into_text().unwrap(),
                    )
                    .unwrap();
                    let expression = text(&request["params"]["expression"]);
                    let call: Value = serde_json::from_str(
                        expression
                            .strip_prefix("window.ipc.send(")
                            .unwrap()
                            .strip_suffix(')')
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(call["command"], *command);
                    let value = match step {
                        1 => json!([game]),
                        2 => json!({"area":7,"accMode":3}),
                        4 => {
                            assert_eq!(
                                call["data"]["gameData"]["gameInfo"]["platformId"],
                                platform
                            );
                            assert_eq!(call["data"]["gameAreaDto"]["area"]["areaId"], 7);
                            assert_eq!(call["data"]["gameAreaDto"]["accMode"]["speedupModelId"], 4);
                            json!(true)
                        }
                        5 => json!({"code":0,"gameId":42,"gameData":game,"area":{"areaId":7}}),
                        _ => json!({"bytes":0,"msg":""}),
                    };
                    ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":value}}}).to_string().into())).await.unwrap();
                }
                let switched = platform == 9;
                let replies = if switched {
                    vec![json!({"code":0,"gameId":99})]
                } else {
                    vec![
                        json!({"code":0,"gameId":42}),
                        json!(true),
                        json!({"bytes":0,"msg":""}),
                    ]
                };
                for (index, value) in replies.into_iter().enumerate() {
                    let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
                    let request: Value = serde_json::from_str(&message).unwrap();
                    let expression = text(&request["params"]["expression"]);
                    if index == 1 {
                        assert!(expression.contains("s.gameId===42"));
                        assert!(expression.contains("stop-accelerate"));
                    } else {
                        assert_eq!(expression, STATUS_QUERY);
                    }
                    let result = json!({"id":request["id"],"result":{"result":{"value":value}}});
                    ws.send(Message::Text(result.to_string().into()))
                        .await
                        .unwrap();
                }
            });
            let root = tempfile::tempdir().unwrap();
            let storage = Storage::new(root.path().to_owned()).unwrap();
            let mut backend = Backend::new(storage, port, root.path().join("unused.exe"))
                .await
                .unwrap();
            backend.cdp = Some(Arc::new(Mutex::new(
                Cdp::connect(
                    &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                    port,
                )
                .await
                .unwrap(),
            )));
            let (status, _) = backend.start_game(42, Some(7), platform).await.unwrap();
            assert!(domain::acceleration_matches(&status, 42, platform, Some(7)));
            assert_eq!(backend.owned_game_id, Some(42));
            backend.stop_game(42).await.unwrap();
            assert!(backend.owned_game_id.is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn console_resolution_searches_each_platform_and_replaces_legacy_pc_ids() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            for platform in [8, 9] {
                let request: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let expression = text(&request["params"]["expression"]);
                let call: Value = serde_json::from_str(
                    expression
                        .strip_prefix("window.ipc.send(")
                        .unwrap()
                        .strip_suffix(')')
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(call["command"], "search-game-list-combine");
                assert_eq!(call["data"]["searchPlatformIds"], json!([platform]));
                let games = [6, 8, 9].map(
                    |id| json!({"gameInfo":{"gameId":id * 100,"platformId":id,"aliasName":"GTA6"}}),
                );
                ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"success":true,"list":games}}}}).to_string().into())).await.unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage.write("activities.json", &json!({"entries":[],"activities":[{"id":"gta","tasks":[
            {"id":1,"type":7,"supported":true,"status":1,"seconds":600,"gameName":"GTA6","title":"加速《GTA6》PS端10min"},
            {"id":2,"type":7,"supported":true,"status":1,"seconds":600,"gameName":"GTA6","title":"加速《GTA6》Xbox端10min"}
        ]}]})).await.unwrap();
        storage
            .write(
                "mappings.json",
                &json!({"gta:1":{"gameId":11001121,"manual":true},"gta:2":{"gameId":11001121}}),
            )
            .await
            .unwrap();
        let mut backend = Backend::new(storage.clone(), port, root.path().join("unused.exe"))
            .await
            .unwrap();
        assert_eq!(backend.activities[0]["tasks"][0]["platformId"], 8);
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));
        backend.resolve_games().await.unwrap();
        assert_eq!(backend.mappings["gta:1"]["gameId"], 800);
        assert_eq!(backend.mappings["gta:1"]["platformId"], 8);
        assert_eq!(backend.mappings["gta:2"]["gameId"], 900);
        assert_eq!(backend.mappings["gta:2"]["platformId"], 9);
        assert_eq!(
            storage.read("mappings.json", Value::Null).await.unwrap(),
            backend.mappings
        );
        let plan = domain::build_plan(
            &backend.activities,
            &backend.mappings,
            None,
            domain::now_ms(),
        );
        assert_eq!(plan["groups"].as_array().unwrap().len(), 2);
        assert_eq!(plan["totalSeconds"], 1200);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn resolution_expands_server_labeled_queries_and_rejects_conflicting_editions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let international = json!({"gameInfo":{"gameId":100,"platformId":6,
                "aliasName":"示例游戏国际服","gameName":"Example Game",
                "aliasSearchName":"示例游戏"}});
            let generic = json!({"gameInfo":{"gameId":200,"platformId":6,
                "aliasName":"示例游戏：新篇","gameName":"Example Game",
                "aliasSearchName":"示例游戏"}});
            let conflicting = json!({"gameInfo":{"gameId":300,"platformId":8,
                "aliasName":"不存在的游戏国际服","gameName":"Example Game",
                "aliasSearchName":"不存在的游戏"}});
            for (expected_keyword, games) in [
                ("示例游戏国服", vec![international.clone()]),
                ("示例游戏", vec![international, generic]),
                ("不存在的游戏国服", vec![conflicting.clone()]),
                ("不存在的游戏", vec![conflicting]),
            ] {
                let request: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let expression = text(&request["params"]["expression"]);
                let call: Value = serde_json::from_str(
                    expression
                        .strip_prefix("window.ipc.send(")
                        .unwrap()
                        .strip_suffix(')')
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(call["command"], "search-game-list-combine");
                assert_eq!(call["data"]["keyword"], expected_keyword);
                assert_eq!(call["data"]["searchPlatformIds"], json!([6]));
                ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"success":true,"list":games}}}}).to_string().into())).await.unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage
            .write(
                "activities.json",
                &json!({"entries":[],"activities":[{"id":"example","tasks":[
                    {"id":1,"type":7,"supported":true,"status":1,"seconds":600,
                     "gameName":"示例游戏国服","platformId":6,"title":"加速《示例游戏国服》10min"},
                    {"id":2,"type":7,"supported":true,"status":1,"seconds":600,
                     "gameName":"不存在的游戏国服","platformId":6,"title":"加速《不存在的游戏国服》10min"}
                ]}]}),
            )
            .await
            .unwrap();
        storage.write("mappings.json", &json!({})).await.unwrap();
        let mut backend = Backend::new(storage.clone(), port, root.path().join("unused.exe"))
            .await
            .unwrap();
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));
        backend.resolve_games().await.unwrap();
        assert_eq!(backend.mappings["example:1"]["gameId"], 200);
        assert_eq!(backend.mappings["example:1"]["platformId"], 6);
        assert!(backend.mappings["example:2"].is_null());
        let events = String::from_utf8(storage.read_events().await.unwrap()).unwrap();
        let diagnostic = events
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| {
                text(&event["message"]).contains("游戏自动匹配未命中：activityId=example taskId=2")
            })
            .unwrap();
        assert!(text(&diagnostic["message"]).contains("keyword=\"不存在的游戏国服\""));
        let filtered_response = events
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| text(&event["message"]).contains("游戏搜索原始响应全部被过滤"))
            .unwrap();
        assert!(text(&filtered_response["message"]).contains("\"gameId\":300"));
        assert!(text(&filtered_response["message"]).contains("\"platformId\":8"));
        server.await.unwrap();
    }

    #[test]
    fn manual_mapping_uses_domain_mobile_exclusion() {
        assert!(validate_manual_task(&json!({"id":1,"type":7,"title":"自定任务"}), 60.0).is_ok());
        for field in ["title", "description", "subTitle"] {
            for hint in ["手机端", "移动端", "安卓", "iOS", "手游"] {
                let mut task = json!({"id":1,"type":7,"status":2,"supported":true});
                task[field] = json!(format!("加速《Warframe》{hint}10分钟"));
                assert_eq!(
                    validate_manual_task(&task, 60.0).unwrap_err(),
                    "这是手机端加速任务，PC 客户端不计入"
                );
            }
        }
        assert!(validate_manual_task(
            &json!({"id":1,"type":7,"status":2,"supported":true,"sharedAcceleration":"warframe-pc"}),
            60.0,
        )
        .is_ok());
        for hint in ["PC端", "PS端", "Xbox端", "Switch端", "Steam Deck端"] {
            assert!(validate_manual_task(
                &json!({"id":1,"type":7,"title":format!("加速《Warframe》{hint}10分钟")}),
                600.0,
            )
            .is_ok());
        }
    }

    #[tokio::test]
    async fn cached_tasks_use_generic_rules_without_changing_ids_counts_or_pending() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let pc = json!({"id":101,"type":7,"status":2,"finishCount":1,
            "title":"加速《星际战甲》PC端5分钟","supported":true,"gameName":"星际战甲",
            "seconds":300,"platformId":6});
        let activities = json!([{"id":"a","tasks":[pc,
            {"id":"mobile-202","type":7,"status":2,"finishCount":3,"supported":true,
                "title":"加速《Warframe》移动端10分钟","seconds":600,"gameName":"Warframe",
                "platformId":6,"sharedAcceleration":"warframe-pc"},
            {"id":"00202","type":7,"status":1,"finishCount":"4","title":"每日奖励",
                "supported":true,"seconds":600,"sharedAcceleration":"warframe-pc"}
        ]}]);
        let mappings = json!({
            "a:101":{"gameId":42,"platformId":6,"manual":true,"seconds":300},
            "a:mobile-202":{"gameId":42,"platformId":6,"manual":true,"seconds":600},
            "a:00202":{"gameId":42,"platformId":6,"manual":false},
            "ps:1":{"gameId":8,"platformId":8,"manual":true},
            "xbox:1":{"gameId":9,"platformId":9},
            "switch:1":{"gameId":7,"platformId":7},
            "deck:1":{"gameId":10,"platformId":10}
        });
        let run = json!({"status":"interrupted","ownedGameId":42,
            "pending":{"kind":"claim-reconcile","activityId":"a","taskId":"mobile-202","startedAt":123},
            "logs":[{"message":"旧领取待核对"}],"results":[{"prizeName":"旧奖品"}]});
        storage
            .write(
                "activities.json",
                &json!({"entries":[{"activeLink":domain::public_url("a")}],
            "activities":activities,"updatedAt":123,"legacyMetadata":"keep"}),
            )
            .await
            .unwrap();
        storage.write("mappings.json", &mappings).await.unwrap();
        storage.write("run.json", &run).await.unwrap();
        let run_bytes = std::fs::read(root.path().join("run.json")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = Backend::new(
            storage.clone(),
            listener.local_addr().unwrap().port(),
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        let mut normalized_pc = pc;
        normalized_pc["canConfigure"] = json!(true);
        assert_eq!(backend.activities[0]["tasks"][0], normalized_pc);
        for index in [1, 2] {
            let task = &backend.activities[0]["tasks"][index];
            let previous = &activities[0]["tasks"][index];
            for field in ["id", "status", "finishCount"] {
                assert_eq!(task[field], previous[field]);
            }
            assert_eq!(task["sharedAcceleration"], "warframe-pc");
        }
        let mobile = &backend.activities[0]["tasks"][1];
        assert_eq!(mobile["canConfigure"], false);
        assert_eq!(mobile["supported"], false);
        assert_eq!(mobile["reason"], "这是手机端加速任务，PC 客户端不计入");
        let generic = &backend.activities[0]["tasks"][2];
        assert_eq!(generic["canConfigure"], true);
        assert_eq!(generic["supported"], true);
        assert!(generic.get("reason").is_none());
        assert_eq!(generic["platformId"], 6);
        assert!(backend.mappings.get("a:mobile-202").is_none());
        for key in ["a:101", "a:00202", "ps:1", "xbox:1", "switch:1", "deck:1"] {
            assert_eq!(backend.mappings[key], mappings[key]);
        }
        let saved = storage.read("activities.json", Value::Null).await.unwrap();
        assert_eq!(saved["activities"], json!(backend.activities));
        assert_eq!(saved["legacyMetadata"], "keep");
        assert_eq!(saved["updatedAt"], 123);
        assert_eq!(
            storage.read("mappings.json", Value::Null).await.unwrap(),
            backend.mappings
        );
        assert_eq!(
            std::fs::read(root.path().join("run.json")).unwrap(),
            run_bytes
        );
        assert_eq!(backend.owned_game_id, None);
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn mobile_mapping_and_claim_are_rejected_before_any_client_request() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut backend = Backend::new(
            storage.clone(),
            listener.local_addr().unwrap().port(),
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        backend.entries = vec![json!({"activeLink":domain::public_url("a")})];
        for name in ["Warframe", "其他游戏"] {
            let task = json!({"id":"mobile-202","type":7,"status":2,"finishCount":4,"supported":true,
                "title":format!("加速《{name}》手机端10分钟"),
                "seconds":600,"platformId":6});
            backend.activities = vec![json!({"id":"a","tasks":[task]})];
            let before = backend.activities.clone();
            let error = backend
                .set_mapping(&json!({"key":"a:mobile-202","gameId":42,
                "seconds":600,"platformId":6,"manual":true}))
                .await
                .unwrap_err();
            assert_eq!(error, "这是手机端加速任务，PC 客户端不计入");
            assert_eq!(backend.activities, before);
            assert_eq!(backend.mappings, json!({}));
            let error = backend.claim("a", &json!("mobile-202")).await.unwrap_err();
            assert!(error.definitive);
            assert_eq!(error.message, "这是手机端加速任务，PC 客户端不计入");
        }
        assert!(!root.path().join("mappings.json").exists());
        assert!(!root.path().join("activities.json").exists());
        assert!(!root.path().join("run.json").exists());
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn catalog_refresh_cleans_mobile_mappings_but_preserves_generic_legacy_tasks() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let mut backend = Backend::new(storage.clone(), 9222, root.path().join("unused.exe"))
            .await
            .unwrap();
        backend.activities = vec![json!({"id":"a","tasks":[
            {"id":"old-mobile","type":7,"title":"旧奖励","sharedAcceleration":"warframe-pc"},
            {"id":"new-mobile","type":7,"title":"加速《Warframe》PC端10分钟"}
        ]})];
        backend.mappings = json!({
            "a:old-mobile":{"gameId":42,"platformId":6,"manual":true},
            "a:new-mobile":{"gameId":42,"platformId":6,"manual":true},
            "a:101":{"gameId":42,"platformId":6,"manual":true},
            "a:ps":{"gameId":8,"platformId":8,"manual":true},
            "a:xbox":{"gameId":9,"platformId":9},
            "a:switch":{"gameId":7,"platformId":7},
            "a:deck":{"gameId":10,"platformId":10}
        });
        storage
            .write("mappings.json", &backend.mappings)
            .await
            .unwrap();
        let run = json!({"pending":{"kind":"claim","activityId":"a","taskId":"old-mobile"}});
        storage.write("run.json", &run).await.unwrap();
        let refreshed = domain::simplify_activity(
            &json!({"activeLink":domain::public_url("a")}),
            &json!({"tasks":[
                {"taskId":"new-mobile","type":7,"status":2,"finishCount":5,
                    "title":"加速《Warframe》手游10分钟"},
                {"taskId":101,"type":7,"status":1,"title":"加速《Warframe》PC端10分钟"}
            ]}),
            &json!({}),
        )
        .unwrap();
        backend
            .save_catalog(&[], std::slice::from_ref(&refreshed), &json!(456))
            .await
            .unwrap();
        assert!(backend.mappings.get("a:new-mobile").is_none());
        for key in [
            "a:old-mobile",
            "a:101",
            "a:ps",
            "a:xbox",
            "a:switch",
            "a:deck",
        ] {
            assert!(backend.mappings.get(key).is_some());
        }
        assert_eq!(
            storage.read("mappings.json", Value::Null).await.unwrap(),
            backend.mappings
        );
        let saved = storage.read("activities.json", Value::Null).await.unwrap();
        assert_eq!(saved["activities"], json!([refreshed]));
        assert_eq!(saved["activities"][0]["tasks"][0]["status"], 2);
        assert_eq!(saved["activities"][0]["tasks"][0]["finishCount"], 5);
        assert_eq!(saved["activities"][0]["tasks"][0]["supported"], false);
        assert_eq!(storage.read("run.json", Value::Null).await.unwrap(), run);
    }

    #[tokio::test]
    async fn resolution_removes_mobile_mappings_without_searching() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut backend = Backend::new(
            storage.clone(),
            listener.local_addr().unwrap().port(),
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        backend.activities = vec![json!({"id":"a","tasks":[
            {"id":"mobile-202","type":7,"status":2,"title":"加速《Warframe》安卓端10分钟",
                "supported":true,"gameName":"Warframe","seconds":600,"sharedAcceleration":"warframe-pc"},
            {"id":101,"type":7,"status":1,"title":"加速《Warframe》PC端10分钟",
                "supported":true,"gameName":"Warframe","seconds":600,"platformId":6}
        ]})];
        backend.mappings = json!({
            "a:mobile-202":{"gameId":42,"manual":true},
            "a:101":{"gameId":42,"manual":true,"platformId":6}
        });
        backend.resolve_games().await.unwrap();
        assert!(backend.mappings.get("a:mobile-202").is_none());
        assert_eq!(backend.mappings["a:101"]["gameId"], 42);
        assert_eq!(
            storage.read("mappings.json", Value::Null).await.unwrap(),
            backend.mappings
        );
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn settings_are_saved_before_connection_and_membership_are_cleared() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let exe = root.path().join("biubiu.exe");
        std::fs::write(&exe, b"fixture").unwrap();
        let mut backend = Backend::new(storage.clone(), 9222, exe.clone())
            .await
            .unwrap();
        backend.connection = json!({"connected":true,"loggedIn":true});
        backend.authenticated = true;
        backend.membership = json!({"expiresAt":1794499199000_i64});
        let old = backend.client_settings.clone();
        assert!(backend
            .save_client_settings(&json!({"executablePath":exe,"debugPort":0}))
            .await
            .is_err());
        assert_eq!(backend.client_settings, old);
        assert_eq!(backend.connection["connected"], true);
        std::fs::write(root.path().join("settings.json"), b"broken json").unwrap();
        let payload = json!({"executablePath":exe,"debugPort":9333});
        assert!(backend.save_client_settings(&payload).await.is_err());
        assert_eq!(backend.client_settings, old);
        assert!(backend.authenticated);
        // 只修复临时夹具，验证正常落盘后才切换内存设置。
        std::fs::write(
            root.path().join("settings.json"),
            serde_json::to_vec(&old).unwrap(),
        )
        .unwrap();
        backend.save_client_settings(&payload).await.unwrap();
        assert_eq!(backend.client_settings.debug_port, 9333);
        assert_eq!(backend.connection["connected"], false);
        assert!(!backend.authenticated);
        assert_eq!(backend.membership, crate::membership::unavailable());
        assert_eq!(
            crate::client_settings::ClientSettings::load(&storage, 9222, false)
                .await
                .unwrap(),
            backend.client_settings
        );
    }

    #[tokio::test]
    async fn closed_port_reaches_launcher_validation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let root = tempfile::tempdir().unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            port,
            root.path().join("biubiu.exe"),
        )
        .await
        .unwrap();
        let started = Instant::now();
        let error = backend.connect().await.unwrap_err();
        eprintln!("closed-port connect: {:?}: {error}", started.elapsed());
        assert!(
            error.contains("请选择实际存在"),
            "连接流程在启动前被截断：{error}"
        );
    }

    #[tokio::test]
    async fn occupied_port_without_a_client_page_never_launches_an_executable() {
        let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let listener = listener.clone();
            async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_request_headers(&mut socket).await;
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
                    )
                    .await
                    .unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            port,
            root.path().join("missing.exe"),
        )
        .await
        .unwrap();
        let error = backend.connect().await.unwrap_err();
        assert!(error.contains("已被占用"), "{error}");
        assert_eq!(backend.connection["connected"], false);
        let trace = String::from_utf8(backend.storage.read_events().await.unwrap()).unwrap();
        assert_eq!(trace.matches("wait-port").count(), 1);
        assert_eq!(trace.matches("attach-unavailable").count(), 2);
        assert!(!trace.contains("准备启动客户端"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn new_loads_cache_without_opening_debug_socket_or_saving_credentials() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        storage.write("activities.json", &json!({"entries":[
            {"activeLink":domain::public_url("a"),"activeName":"旧版导入"},
            {"activeLink":domain::public_url("b"),"startTime":123},
            {"activeLink":domain::public_url("c"),"manual":false}
        ],"activities":[{"id":"a","tasks":[]},{"id":"b","tasks":[]},{"id":"c","tasks":[]}],"updatedAt":123})).await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut backend = Backend::new(
            storage.clone(),
            listener.local_addr().unwrap().port(),
            root.path().join("missing.exe"),
        )
        .await
        .unwrap();
        assert_eq!(backend.entries[0]["manual"], true);
        assert_eq!(backend.entries[1]["manual"], false);
        assert_eq!(backend.entries[2]["manual"], false);
        backend.add_url(&domain::public_url("b")).await.unwrap();
        let saved = storage.read("activities.json", Value::Null).await.unwrap();
        assert_eq!(saved["entries"][1]["manual"], true);
        assert_eq!(saved["entries"].as_array().unwrap().len(), 3);
        assert!(!backend.authenticated);
        assert_eq!(backend.updated_at, 123);
        assert!(backend.session.is_none());
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn unowned_stop_is_a_noop_without_network() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut backend = Backend::new(
            storage.clone(),
            listener.local_addr().unwrap().port(),
            root.path().join("missing.exe"),
        )
        .await
        .unwrap();
        backend.stop_game(42).await.unwrap();
        storage
            .write("run.json", &json!({"ownedGameId":42}))
            .await
            .unwrap();
        backend.stop_game(42).await.unwrap();
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn membership_refresh_requires_an_explicit_connection() {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            listener.local_addr().unwrap().port(),
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        assert!(backend.refresh_membership().await.is_err());
        assert_eq!(backend.membership, crate::membership::unavailable());
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn membership_reads_expiry_and_clears_it_on_logout_or_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            for (index, value) in [
                json!({"loggedIn":true,"expiresAt":1794499199000_i64,"memberStatus":1}),
                json!({"loggedIn":false,"expiresAt":1794499199000_i64,"memberStatus":1}),
            ]
            .into_iter()
            .enumerate()
            {
                let request: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let expression = text(&request["params"]["expression"]);
                assert!(expression.contains(crate::membership::READ_USER_MEMBERSHIP));
                assert_eq!(expression.contains("update-user-info"), index == 0);
                ws.send(Message::Text(
                    json!({
                        "id":request["id"], "result":{"result":{"type":"object","value":value}}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
            let _ = ws.next().await;
            ws.close(None).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            port,
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));
        backend.connection = json!({"connected":true,"loggedIn":true});
        let membership = backend.refresh_membership().await.unwrap();
        assert_eq!(membership["expiresAt"], 1794499199000_i64);
        assert_eq!(membership["kind"], "full");
        assert!(membership["checkedAt"].as_i64().unwrap() > 0);
        backend.authenticated = true;
        assert!(!backend.logged_in().await.unwrap());
        assert_eq!(backend.membership, crate::membership::unavailable());
        assert!(!backend.authenticated);
        backend.membership = membership;
        backend.authenticated = true;
        backend.anniversary = json!({"tasks":[]});
        assert!(backend.logged_in().await.is_err());
        assert_eq!(backend.membership, crate::membership::unavailable());
        assert_eq!(backend.connection["connected"], false);
        assert!(!backend.authenticated);
        assert!(backend.anniversary.is_null());
        server.await.unwrap();
        assert!(!root.path().join("membership.json").exists());
    }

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
                assert!(
                    request.starts_with(&format!("POST /activity/activityTemplate{path} HTTP/1.1"))
                );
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
        backend.entries = vec![json!({"activeLink":domain::public_url("a")})];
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

    #[tokio::test]
    async fn winter_game_searches_next_page_and_stops_on_repeated_results() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let now = domain::now_ms();
            let free = json!({"gameInfo":{"gameId":42,"platformId":6,"gameName":"限免游戏",
                "limitFreeInfo":{"startTime":now - 1000,"endTime":now + 60_000}},
                "areaList":[{}],"speedupModelList":[{}]});
            let mut unavailable = free.clone();
            unavailable["gameInfo"]["gameId"] = json!(10);
            unavailable["gameInfo"]["limitFreeInfo"]["endTime"] = json!(now + 12_000);
            for (page, game) in [
                (1, &unavailable),
                (2, &free),
                (1, &unavailable),
                (2, &unavailable),
            ] {
                let request: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let expression = text(&request["params"]["expression"]);
                assert!(expression.contains("get-game-set-by-ids"));
                assert!(expression.contains(&format!(r#""page":{page}"#)));
                ws.send(Message::Text(
                    json!({"id":request["id"],
                    "result":{"result":{"value":{"list":[game]}}}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            port,
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));
        let tasks: Vec<AnniversaryTask> = serde_json::from_value(json!([{
            "taskCode":"winterFreeGame","name":"加速任一冬促限免游戏满 10 秒","contributionDays":1,
            "status":"TODO","targetUrl":"biubiu:command://jump_game_set?gameSetId=12"
        }]))
        .unwrap();
        assert_eq!(
            backend.winter_game(&tasks).await.unwrap().unwrap().game_id,
            42
        );
        assert!(backend.winter_game(&tasks).await.unwrap().is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn status_reads_idle_starting_success_failure_and_reset_through_cdp() {
        let snapshots = [
            json!({"bytes":0,"msg":""}),
            json!({"bytes":0,"msg":"","checkSpeedUpInfo":{"canSpeedup":true}}),
            json!({"bytes":1024,"code":0,"msg":"","gameId":42,"area":{"areaId":7}}),
            json!({"bytes":0,"code":200115,"msg":"节点暂时不可用"}),
            json!({"bytes":0,"msg":""}),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            for raw in snapshots {
                let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let request: Value = serde_json::from_str(&request).unwrap();
                assert_eq!(request["method"], "Runtime.evaluate");
                assert!(text(&request["params"]["expression"]).contains("get-accelerate-data"));
                ws.send(Message::Text(
                    json!({
                        "id":request["id"],
                        "result":{"result":{"type":"object","value":raw}}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let mut backend = Backend::new(
            Storage::new(root.path().to_owned()).unwrap(),
            port,
            root.path().join("unused.exe"),
        )
        .await
        .unwrap();
        backend.cdp = Some(Arc::new(Mutex::new(
            Cdp::connect(
                &format!("ws://127.0.0.1:{port}/devtools/page/fixture"),
                port,
            )
            .await
            .unwrap(),
        )));

        let monitor: Arc<dyn AccelerationMonitor> = backend.cdp.as_ref().unwrap().clone();
        for (active, code, game_id) in [
            (false, Value::Null, Value::Null),
            (false, Value::Null, Value::Null),
            (true, json!(0), json!(42)),
            (false, json!(200115), Value::Null),
            (false, Value::Null, Value::Null),
        ] {
            let status = monitor.read().await.unwrap();
            assert_eq!(status["active"], active);
            assert_eq!(status["code"], code);
            assert_eq!(status["gameId"], game_id);
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cdp_matches_ids_ignores_events_and_preserves_json_values() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            ws.send(Message::Text(
                json!({"method":"Runtime.consoleAPICalled","params":{}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(json!({"id":request["id"],"result":{"result":{"type":"object","value":{"ok":true,"id":"001"}}}}).to_string().into())).await.unwrap();
        });
        let mut cdp = Cdp::connect(&format!("ws://127.0.0.1:{port}/devtools/page/test"), port)
            .await
            .unwrap();
        assert_eq!(
            cdp.evaluate("fixture()").await.unwrap(),
            json!({"ok":true,"id":"001"})
        );
        server.await.unwrap();
    }
}
