use super::*;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{
    HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, ORIGIN as ORIGIN_HEADER, REFERER, USER_AGENT,
};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};
use url::Host;

const CDP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 16 * 1024 * 1024;

impl Backend {
    pub(super) async fn targets(&self) -> Result<Vec<Value>, String> {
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

    pub(super) async fn attach_client(&mut self) -> Result<(), String> {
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

    pub(super) async fn ipc(&mut self, command: &str, data: Value) -> Result<Value, String> {
        let expression = format!(
            "window.ipc.send({})",
            json!({"command":command,"data":data})
        );
        self.evaluate_client(&expression).await
    }

    pub(super) async fn evaluate_client(&mut self, expression: &str) -> Result<Value, String> {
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

    pub(super) async fn logged_in(&mut self) -> Result<bool, String> {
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

    pub(super) async fn read_membership(&mut self, refresh: bool) -> Result<bool, String> {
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

    pub(super) async fn open_url(&mut self, url: &str, title: &str) -> Result<(), String> {
        let url = domain::public_url(&domain::activity_id(url)?);
        self.ipc(
            "open-webview",
            json!({"url":url,"title":title,"width":1200,"height":700}),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn obtain_session(&mut self, first_url: &str) -> Result<(), String> {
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

    pub(super) async fn request(&self, action: &str, mut data: Value) -> Result<Value, ApiError> {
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

    pub(super) async fn launch_client(&self) -> Result<(), String> {
        let executable = PathBuf::from(&self.client_settings.executable_path);
        let port = self.client_settings.debug_port;
        tokio::task::spawn_blocking(move || {
            crate::client_platform::launch_client(&executable, port)
        })
        .await
        .map_err(|e| format!("启动客户端任务失败：{e}"))?
    }
}

pub(super) struct Cdp {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl Cdp {
    pub(super) async fn connect(address: &str, port: u16) -> Result<Self, String> {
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

    pub(super) async fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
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

pub(super) fn http_client(
    duration: Duration,
    use_system_proxy: bool,
) -> Result<reqwest::Client, String> {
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

pub(super) async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, ApiError> {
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

pub(super) fn local_websocket_url(address: &str, port: u16) -> Result<Url, String> {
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

pub(super) fn is_renderer(page: &Value, exact: bool) -> bool {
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

pub(super) fn official_page(pages: &[Value], id: &str) -> Option<Value> {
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

pub(super) struct ActivitySession {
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
    pub(super) fn new(user_agent: &str, raw: &Value) -> Result<Self, String> {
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

    pub(super) fn headers(&self, url: &Url, id: &str) -> Result<HeaderMap, ApiError> {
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

pub(super) fn percent_decode(value: &str) -> Result<String, String> {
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
pub(super) async fn read_active_info<F>(mut read: impl FnMut() -> F) -> Result<Value, String>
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

pub(super) fn api_data(result: &Value) -> Result<Value, ApiError> {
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
