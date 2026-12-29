use crate::{
    backend::{AccelerationMonitor, AnniversaryProgress, ApiError},
    client_settings::ClientSettings,
    domain,
    engine::Service,
    entitlement::FreeAccess,
    storage::Storage,
    Desktop,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tauri::{Manager, State};

pub(crate) fn service(storage: Storage, client_settings: ClientSettings) -> Box<dyn Service> {
    Box::new(SmokeService {
        storage,
        client_settings,
        authenticated: false,
        owned_game_id: None,
        claims: 0,
        draws: 0,
        activity: json!({
            "id":"smoke-activity","name":"桌面冒烟任务",
            "url":domain::public_url("smoke-activity"),
            "startTime":domain::now_ms()-60_000,"endTime":domain::now_ms()+3_600_000,
            "tickets":0,"tasks":[{"id":1,"type":7,"title":"加速「冒烟游戏」1 分钟",
                "status":2,"finishCount":0,"supported":true,"seconds":60,"platformId":6}]
        }),
        mappings: json!({
            "smoke-activity:1":{"gameId":42,"gameName":"冒烟游戏","platformId":6,"seconds":60,"manual":true}
        }),
    })
}

struct SmokeService {
    storage: Storage,
    client_settings: ClientSettings,
    authenticated: bool,
    owned_game_id: Option<i64>,
    claims: usize,
    draws: usize,
    activity: Value,
    mappings: Value,
}

#[async_trait]
impl Service for SmokeService {
    fn snapshot(&self) -> Value {
        json!({
            "activities":[self.activity],"mappings":self.mappings,
            "authenticated":self.authenticated,
            "connection":{"connected":self.authenticated,"loggedIn":self.authenticated},
            "membership":{"expiresAt":domain::now_ms()+30*86_400_000_i64,"kind":"full","checkedAt":domain::now_ms()},
            "clientSettings":self.client_settings,"anniversary":Value::Null,
            "smokeBusiness":{"claims":self.claims,"draws":self.draws}
        })
    }

    async fn action(&mut self, action: &str, payload: &Value) -> Result<Value, String> {
        match action {
            crate::ipc::CONNECT => {
                self.authenticated = true;
                Ok(json!({"ok":true}))
            }
            crate::ipc::ANNIVERSARY_REFRESH => Err("冒烟服务不模拟周年庆客户端".into()),
            crate::ipc::MEMBERSHIP => Ok(self.snapshot()["membership"].clone()),
            crate::ipc::CLIENT_SETTINGS => {
                if self.owned_game_id.is_some() {
                    return Err("请先停止工具遗留的加速，再修改客户端设置".into());
                }
                self.client_settings = ClientSettings::from_input(payload)?;
                self.storage
                    .write("settings.json", &json!(self.client_settings))
                    .await?;
                Ok(json!({"ok":true}))
            }
            crate::ipc::SCAN if payload["publicOnly"] == true => Ok(json!([self.activity.clone()])),
            crate::ipc::SCAN => Err("冒烟服务不连接真实客户端".into()),
            crate::ipc::IMPORT => Err("冒烟服务不请求活动网络".into()),
            crate::ipc::SEARCH => Ok(json!([])),
            crate::ipc::MAPPING => Ok(json!({"ok":true})),
            crate::ipc::OPEN => Ok(json!({"ok":true})),
            _ => Err("冒烟服务不支持此操作".into()),
        }
    }

    async fn connect_session(&mut self, _id: &str) -> Result<(), String> {
        self.authenticated = true;
        Ok(())
    }

    async fn refresh(&mut self, id: &str) -> Result<Value, String> {
        if self.activity["id"] != id {
            return Err("冒烟活动不存在".into());
        }
        Ok(self.activity.clone())
    }

    async fn refresh_anniversary(&mut self) -> Result<AnniversaryProgress, String> {
        Err("冒烟服务不模拟周年庆客户端".into())
    }

    async fn refresh_winter_sale(&mut self) -> Result<crate::backend::WinterSale, String> {
        Err("冒烟服务不模拟周年庆客户端".into())
    }

    async fn status(&mut self) -> Result<Value, String> {
        Ok(json!({"active":false}))
    }

    async fn refresh_membership(&mut self) -> Result<Value, String> {
        Ok(self.snapshot()["membership"].clone())
    }

    async fn free_catalog(&mut self) -> Result<HashSet<i64>, String> {
        Ok(HashSet::new())
    }

    async fn free_access(
        &mut self,
        _id: i64,
        _platform: i64,
        _in_free_catalog: bool,
    ) -> Result<FreeAccess, String> {
        Ok(FreeAccess::Unconfirmed)
    }

    async fn start_game(
        &mut self,
        _id: i64,
        _area: Option<i64>,
        _platform: i64,
    ) -> Result<(Value, std::sync::Arc<dyn AccelerationMonitor>), String> {
        Err("冒烟业务流程只执行已达标任务，不启动客户端".into())
    }

    async fn stop_game(&mut self, id: i64) -> Result<(), String> {
        if self.owned_game_id == Some(id) {
            self.owned_game_id = None;
        }
        Ok(())
    }

    fn set_owned_game(&mut self, id: Option<i64>) {
        self.owned_game_id = id;
    }

    async fn claim(&mut self, id: &str, task: &Value) -> Result<Value, ApiError> {
        if self.activity["id"] != id {
            return Err(ApiError::known("冒烟活动不存在"));
        }
        let current = self.activity["tasks"]
            .as_array_mut()
            .and_then(|tasks| tasks.iter_mut().find(|item| item["id"] == *task))
            .ok_or_else(|| ApiError::known("冒烟任务不存在"))?;
        current["status"] = json!(3);
        current["finishCount"] = json!(current["finishCount"].as_u64().unwrap_or(0) + 1);
        self.activity["tickets"] = json!(self.activity["tickets"].as_u64().unwrap_or(0) + 1);
        self.claims += 1;
        Ok(json!({"ok":true}))
    }

    async fn draw(&mut self, id: &str) -> Result<Value, ApiError> {
        if self.activity["id"] != id || self.activity["tickets"].as_u64().unwrap_or(0) == 0 {
            return Err(ApiError::known("冒烟抽奖次数不足"));
        }
        self.activity["tickets"] = json!(self.activity["tickets"].as_u64().unwrap() - 1);
        self.draws += 1;
        Ok(json!({"rightsName":"桌面冒烟奖品"}))
    }

    async fn anniversary_ipc(&mut self, _command: &str, _data: Value) -> Result<Value, ApiError> {
        Err(ApiError::known("冒烟服务不模拟周年庆客户端"))
    }

    async fn prize(&mut self, _id: &str, _inventory: &Value) -> Result<Value, String> {
        Err("冒烟奖品不需要额外详情".into())
    }
}

// 显式启动的隔离模式才允许测试命令，常规启动不开放测试权限。
pub struct Smoke {
    dir: Option<PathBuf>,
    phase: AtomicUsize,
    second: AtomicBool,
    exit_setting_seen: AtomicBool,
    pub directory_opens: AtomicUsize,
    checks: Mutex<Value>,
    shutdown_at: Mutex<Option<i64>>,
    shutdown_cancel_attempted: AtomicBool,
}

impl Smoke {
    pub fn from_args() -> Result<Self, String> {
        let dir =
            std::env::args().find_map(|arg| arg.strip_prefix("--smoke-test=").map(PathBuf::from));
        if let Some(dir) = &dir {
            if !dir.is_absolute() || !dir.is_dir() {
                return Err("冒烟测试目录须为已创建的绝对路径".into());
            }
            if std::fs::read_dir(dir)
                .map_err(|e| e.to_string())?
                .next()
                .is_some()
            {
                return Err("冒烟测试须使用新的空目录，以免覆盖已有记录".into());
            }
            let fixture = dir.join("client-fixture");
            std::fs::create_dir(&fixture).map_err(|e| e.to_string())?;
            // 仅用于路径存在性校验；连接命令在隔离模式中始终被阻止。
            std::fs::write(
                fixture.join("biubiu.exe"),
                b"AutoBiubiu settings test fixture; not executable",
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(Self {
            shutdown_at: Mutex::new(dir.as_ref().map(|_| crate::domain::now_ms() + 30_000)),
            shutdown_cancel_attempted: AtomicBool::new(false),
            dir,
            phase: AtomicUsize::new(0),
            second: AtomicBool::new(false),
            exit_setting_seen: AtomicBool::new(false),
            directory_opens: AtomicUsize::new(0),
            checks: Mutex::new(json!({})),
        })
    }
    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }
    pub fn second_instance(&self) {
        self.second.store(true, Ordering::SeqCst);
    }
    // 合成数据只用于显式隔离模式的界面检查，普通窗口始终返回真实快照。
    pub fn decorate_snapshot(&self, mut snapshot: Value) -> Value {
        if !self.enabled() {
            return snapshot;
        }
        snapshot["shutdownAt"] = json!(*self.shutdown_at.lock().unwrap());
        // 切换关闭方式期间，让下一次轮询带回一个后台操作，验证状态栏的中文提示。
        let exit = snapshot["appSettings"]["closeBehavior"] == "exit";
        if !self.exit_setting_seen.swap(exit, Ordering::SeqCst) && exit {
            snapshot["operation"] = json!("scan");
        }
        let names = [
            "周末游戏时光，加速领取限时好礼",
            "冬日联机计划，和好友一起出发",
            "新游体验季，开启下一段冒险",
            "每日加速打卡，积攒更多惊喜",
            "经典游戏回归，重温你的热爱",
            "本月会员福利，解锁专属礼遇",
        ];
        let mut activities: Vec<Value> = names.iter().enumerate().map(|(index, name)| {
            let id = format!("ui-fixture-{index}");
            let game = if index == 0 { "冒险游戏" } else { "联机游戏" };
            json!({
                "id":id, "name":name,
                "url":format!("https://www.biubiu001.com/activity/activityTemplate?activityUuid={id}"),
                "endTime":"2026-11-30T15:59:59Z", "tickets":0,
                "tasks":[
                    {"id":1,"type":7,"title":format!("加速「{game}」10 分钟"),"gameName":game,
                     "description":"在 PC 客户端保持加速，达到时长后核对任务状态。",
                     "supported":true,"status":0,"seconds":600,"awardNum":1},
                    {"id":2,"type":7,"title":"每日加速打卡","gameName":"冒险游戏",
                     "supported":true,"status":0,"seconds":300,"awardNum":1},
                    {"id":3,"type":11,"title":"邀请好友参与","description":"请在官方活动页手动完成。"}
                ]
            })
        }).collect();
        crate::domain::normalize_task_platforms(&mut activities);
        let groups: Vec<Value> = activities
            .iter()
            .enumerate()
            .map(|(index, activity)| {
                json!({
                    "id":format!("group-{index}"), "gameId":index + 1,
                    "gameName":activity["tasks"][0]["gameName"], "seconds":600,
                    "tasks":[{"key":format!("ui-fixture-{index}:1"),"activityId":activity["id"],
                        "taskId":1,"title":activity["tasks"][0]["title"],"seconds":600,"status":0}]
                })
            })
            .collect();
        snapshot["activities"] = json!(activities);
        snapshot["plan"] = json!({"groups":groups,"skipped":[],"totalSeconds":3600});
        snapshot["updatedAt"] = json!("2026-11-10T02:10:00Z");
        // 仅显式冒烟模式可启用会员展示夹具，不接入真实账号或客户端。
        if std::env::var("AUTOBIUBIU_SMOKE_MEMBERSHIP").as_deref() == Ok("1") {
            snapshot["connection"] = json!({"connected":true,"loggedIn":true});
            snapshot["membership"] = json!({
                "expiresAt":1794499199000_i64,"kind":"full","checkedAt":crate::domain::now_ms()
            });
            let now = crate::domain::now_ms();
            snapshot["anniversary"] = json!({
                "tasks":[
                    {"taskCode":"winterSaleBuy","name":"完成一次冬促心愿抽奖","status":"DONE","contributionDays":1},
                    {"taskCode":"anniversaryVoice","name":"种下一份周年心声","status":"TODO","contributionDays":3},
                    {"taskCode":"championLine","name":"提交任意冠军专线抽签信息","status":"TODO","contributionDays":3}
                ],
                "rounds":[{"dropDate":now+86_400_000,"status":"WAIT"},{"dropDate":now+172_800_000,"status":"WAIT"}],
                "shareCount":2,"pendingCount":0,"poolValue":123456,"countdownTargetTime":now+86_400_000,
                "championGames":[{"gameId":42,"gameName":"测试游戏"}],"winterGame":null,
                "winter":{"startTime":now-86_400_000,"endTime":now+172_800_000,"status":1,"lotteryTicket":1,"tasks":[]}
            });
        } else {
            // 业务流使用模拟登录；普通布局断言保持初始未连接状态。
            snapshot["connection"] = json!({"connected":false,"loggedIn":false});
            snapshot["authenticated"] = json!(false);
            snapshot["anniversary"] = Value::Null;
        }
        snapshot["run"]["logs"] = json!([
            {"time":"2026-11-10T02:09:58Z","level":"info","message":"界面测试数据已就绪，未连接客户端。"},
            {"time":"2026-11-10T02:10:00Z","level":"info","message":"已读取本机活动缓存，等待开始任务。"}
        ]);
        snapshot
    }
    pub fn cancel_shutdown(&self) -> Result<Value, String> {
        if !self.shutdown_cancel_attempted.swap(true, Ordering::SeqCst) {
            return Err("冒烟测试：模拟取消关机失败".to_owned());
        }
        *self.shutdown_at.lock().unwrap() = None;
        Ok(json!({"ok":true}))
    }
    pub fn ready(&self) -> Result<(), std::io::Error> {
        if let Some(dir) = &self.dir {
            std::fs::write(
                dir.join("ready.json"),
                json!({"pid":std::process::id()}).to_string(),
            )?;
        }
        Ok(())
    }
}

pub fn on_loaded(webview: &tauri::Webview) {
    let Some(state) = webview.app_handle().try_state::<Desktop>() else {
        return;
    };
    if state.smoke.enabled() {
        if let Err(error) = webview.eval(include_str!("smoke.js")) {
            eprintln!("冒烟界面检查失败：{error}");
        }
    }
}

#[tauri::command]
pub async fn smoke_report(
    app: tauri::AppHandle,
    state: State<'_, Desktop>,
    report: Value,
) -> Result<(), String> {
    if !state.smoke.enabled() {
        return Err("当前不是冒烟测试模式".into());
    }
    let result = inspect(&app, &state, &report).await;
    if let Err(error) = &result {
        let _ = finish(&app, &state, json!({"passed":false,"error":error}), 1).await;
    }
    result
}

async fn inspect(app: &tauri::AppHandle, state: &Desktop, report: &Value) -> Result<(), String> {
    if let Some(error) = report["error"].as_str() {
        return Err(error.to_owned());
    }
    let ui_checks = [
        "rendered",
        "ipc",
        "importValidation",
        "businessFlow",
        "navigation",
        "themeSwitch",
        "activityFilter",
        "activitySelection",
        "activityDetails",
        "anniversary",
        "windowControls",
        "desktopLayout",
        "membershipDisplay",
        "clientSettings",
        "releaseOwned",
        "settingsFailure",
        "appSettings",
        "manualUpdate",
        "operationLabel",
        "updateBanner",
        "shutdownBanner",
    ];
    if ui_checks.iter().any(|key| report[*key] != true) {
        return Err("冒烟报告缺少界面检查结果".into());
    }
    let phase = state.smoke.phase.fetch_add(1, Ordering::SeqCst);
    if phase == 0 {
        let window = app.get_webview_window("main").ok_or("主窗口缺失")?;
        if app.tray_by_id("main-tray").is_none() {
            return Err("托盘图标缺失".into());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetMenu, GetMenuItemID, GetSubMenu, PostMessageW, WM_COMMAND,
            };
            // 应用菜单和托盘共用全局监听。向隔离主窗口发送一次“应用 → 打开记录目录”。
            let hwnd = window.hwnd().map_err(|e| e.to_string())?.0;
            let command = unsafe { GetMenuItemID(GetSubMenu(GetMenu(hwnd), 0), 0) };
            if command == u32::MAX
                || unsafe { PostMessageW(hwnd, WM_COMMAND, command as usize, 0) } == 0
            {
                return Err("触发打开记录目录菜单失败".into());
            }
        }
        std::fs::write(
            state
                .smoke
                .dir()
                .ok_or("测试目录缺失")?
                .join("ui-ready.json"),
            "{}",
        )
        .map_err(|e| e.to_string())?;
        for _ in 0..300 {
            if state.smoke.second.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !state.smoke.second.load(Ordering::SeqCst) {
            return Err("未收到第二实例唤回事件".into());
        }
        window.close().map_err(|e| e.to_string())?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if window.is_visible().map_err(|e| e.to_string())? {
            return Err("关闭窗口未收起到托盘".into());
        }
        window.show().map_err(|e| e.to_string())?;
        window.set_focus().map_err(|e| e.to_string())?;
        let mut checks = json!({ "tray":true, "closeToTray":true, "singleInstance":true });
        for key in ui_checks {
            checks[key] = report[key].clone();
        }
        *state.smoke.checks.lock().map_err(|e| e.to_string())? = checks;
        // 第二轮在最小窗口尺寸重复交互检查，验证分栏不会被裁切。
        window
            .set_size(tauri::LogicalSize::new(900.0, 640.0))
            .map_err(|e| e.to_string())?;
        window
            .eval("window.location.reload()")
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if phase != 1 {
        return Err("冒烟检查重复提交".into());
    }
    let mut checks = state
        .smoke
        .checks
        .lock()
        .map_err(|e| e.to_string())?
        .clone();
    checks["reload"] = json!(true);
    #[cfg(windows)]
    {
        let opens = state.smoke.directory_opens.load(Ordering::SeqCst);
        if opens != 1 {
            return Err(format!("打开记录目录菜单触发了 {opens} 次，应为 1 次"));
        }
        checks["menuOnce"] = json!(true);
    }
    checks["smallWindow"] = report["desktopLayout"].clone();
    checks["shutdownBanner"] = report["shutdownBanner"].clone();
    checks["shutdownCancellation"] = report["shutdownCancellation"].clone();
    if checks["shutdownCancellation"] != true {
        return Err("关机取消交互未通过".to_owned());
    }
    finish(
        app,
        state,
        json!({"passed":true,"checks":checks,"version":env!("CARGO_PKG_VERSION")}),
        0,
    )
    .await
}

async fn finish(
    app: &tauri::AppHandle,
    state: &Desktop,
    mut report: Value,
    code: i32,
) -> Result<(), String> {
    state.engine.shutdown().await?;
    report["shutdown"] = json!(true);
    let dir = state.smoke.dir().ok_or("测试目录缺失")?;
    std::fs::write(
        dir.join("report.json"),
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    state.exit_allowed.store(true, Ordering::SeqCst);
    app.exit(code);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(dir: Option<PathBuf>) -> Smoke {
        Smoke {
            shutdown_at: Mutex::new(dir.as_ref().map(|_| crate::domain::now_ms() + 30_000)),
            shutdown_cancel_attempted: AtomicBool::new(false),
            dir,
            phase: AtomicUsize::new(0),
            second: AtomicBool::new(false),
            exit_setting_seen: AtomicBool::new(false),
            directory_opens: AtomicUsize::new(0),
            checks: Mutex::new(json!({})),
        }
    }

    #[test]
    fn normal_mode_preserves_the_real_snapshot() {
        let snapshot = json!({"activities":[{"id":"real"}],"run":{"status":"running"}});
        assert_eq!(mode(None).decorate_snapshot(snapshot.clone()), snapshot);
    }

    #[test]
    fn isolated_fixture_keeps_connection_and_run_status() {
        let snapshot = json!({
            "connection":{"connected":false,"loggedIn":false},
            "run":{"status":"idle","elapsed":0,"pending":null}
        });
        let fixture = mode(Some(PathBuf::from("fixture"))).decorate_snapshot(snapshot.clone());
        assert_eq!(fixture["activities"].as_array().unwrap().len(), 6);
        assert_eq!(fixture["plan"]["groups"].as_array().unwrap().len(), 6);
        assert_eq!(fixture["connection"], snapshot["connection"]);
        assert_eq!(fixture["run"]["status"], "idle");
        assert_eq!(fixture["run"]["elapsed"], 0);
        assert_eq!(fixture["run"]["pending"], Value::Null);
    }
}
