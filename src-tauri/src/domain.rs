use chrono::{FixedOffset, TimeZone, Utc};
use regex::Regex;
use serde_json::{json, Number, Value};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

mod models;
mod planning;
pub(crate) use models::{
    AccessKind, ActivityEntry, CachedActivity, CachedTask, GameMapping, MappingCache,
    MappingRecord, OperationId, Plan, PlannedTask, RecordField, SkippedTask, TaskGroup,
};
pub use planning::build_plan;
pub(crate) use planning::build_plan_from_cache;

pub const ORIGIN: &str = "https://www.biubiu001.com";
pub const ROUTE: &str = "/activity/activityTemplate";

const MOBILE_REASON: &str = "这是手机端加速任务，PC 客户端不计入";
const REQUIREMENT_REASON: &str = "请在任务设置中指定游戏和加速分钟数";
// 英文单位可紧接中文说明，但不能截取版本号或游戏名中的字母。
const DURATION_UNIT: &str = r"(?:分钟|小时|秒钟?|(?:min(?:ute)?s?|hours?|h|seconds?|s)(?-u:\b))";
const CHINA_SERVER_MARKERS: &[&str] = &[
    "中国大陆服",
    "大陆服",
    "中国服",
    "国服",
    "mainlandchina",
    "chinaserver",
];
const INTERNATIONAL_SERVER_MARKERS: &[&str] = &[
    "国际服务器",
    "国际服",
    "国际版",
    "海外服",
    "internationalserver",
    "globalserver",
];

pub const PC_PLATFORM: i64 = 6;

pub fn supported_platform(platform: i64) -> bool {
    matches!(platform, 6..=10)
}

pub fn platform_name(platform: i64) -> &'static str {
    match platform {
        6 => "PC",
        7 => "Switch",
        8 => "PS",
        9 => "Xbox",
        10 => "Steam Deck",
        _ => "未知平台",
    }
}

pub fn task_platform(task: &Value) -> Result<i64, String> {
    let platform = match task.get("platformId").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_i64()
            .map(PlatformHint::Id)
            .unwrap_or(PlatformHint::Invalid),
        None => PlatformHint::Default,
    };
    task_platform_for(&task_text(task), platform)
}

#[derive(Clone, Copy)]
enum PlatformHint {
    Default,
    Id(i64),
    Invalid,
}

fn task_platform_for(source: &str, platform: PlatformHint) -> Result<i64, String> {
    let text: String = source
        .chars()
        .map(|c| match c {
            '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
            _ => c,
        })
        .collect();
    static GAME: OnceLock<Regex> = OnceLock::new();
    static PS_NOTE: OnceLock<Regex> = OnceLock::new();
    let hints = GAME
        .get_or_init(|| Regex::new(r"《[^》]*》").expect("游戏名正则表达式无效"))
        .replace_all(&text, " ");
    let text = PS_NOTE
        .get_or_init(|| Regex::new(r"(?i)(?-u:\b)PS\s*:").expect("备注正则表达式无效"))
        .replace_all(&hints, " ");
    static PLATFORMS: OnceLock<Vec<(i64, Regex)>> = OnceLock::new();
    let platforms = PLATFORMS.get_or_init(|| {
        [
            (7, r"(?i)Switch|任天堂"),
            (8, r"(?i)(?-u:\b)PS[45]?(?-u:\b)|PlayStation"),
            (9, r"(?i)Xbox"),
            (10, r"(?i)Steam[\s-]*Deck"),
        ]
        .into_iter()
        .map(|(id, pattern)| (id, Regex::new(pattern).expect("任务平台正则表达式无效")))
        .collect()
    });
    let matched: Vec<i64> = platforms
        .iter()
        .filter(|(_, pattern)| pattern.is_match(&text))
        .map(|(id, _)| *id)
        .collect();
    match matched.as_slice() {
        [platform] => Ok(*platform),
        [] if text.contains("主机") || text.contains("游戏机") => {
            Err("主机任务的平台不明确，请确认任务要求".to_owned())
        }
        // 旧缓存会把 PS 备注误记成 PlayStation 平台。
        [] if matches!(platform, PlatformHint::Id(8)) && text != hints => Ok(PC_PLATFORM),
        [] => match platform {
            PlatformHint::Id(platform) if supported_platform(platform) => Ok(platform),
            PlatformHint::Default => Ok(PC_PLATFORM),
            PlatformHint::Id(_) | PlatformHint::Invalid => {
                Err("任务平台无效，请刷新活动".to_owned())
            }
        },
        _ => Err("任务包含多个主机平台，无法合并计时，请确认任务要求".to_owned()),
    }
}

fn cached_task_platform(task: &CachedTask) -> Result<i64, String> {
    let platform = match task.platform_id.value() {
        Some(value) => value
            .as_i64()
            .map(PlatformHint::Id)
            .unwrap_or(PlatformHint::Invalid),
        None => PlatformHint::Default,
    };
    task_platform_for(
        &format!(
            "{} {}",
            task.title.value().map(String::as_str).unwrap_or(""),
            task.description.value().map(String::as_str).unwrap_or("")
        ),
        platform,
    )
}

pub fn normalize_task_platforms(activities: &mut [Value]) {
    for task in activities.iter_mut().flat_map(|activity| {
        activity
            .get_mut("tasks")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
    }) {
        if !number_is(task.get("type"), 7) {
            task["canConfigure"] = json!(false);
            continue;
        }
        let mut requirement = task_requirement(task);
        task["canConfigure"] = json!(!requirement["platformId"].is_null());
        if requirement["platformId"].is_null() {
            task["supported"] = json!(false);
            task["reason"] = requirement["reason"].take();
            continue;
        }
        task["platformId"] = requirement["platformId"].take();
        if requirement["supported"] == true {
            task["gameName"] = requirement["gameName"].take();
            task["seconds"] = requirement["seconds"].take();
        }
    }
}

pub fn activity_id(url: &str) -> Result<String, String> {
    let parsed = Url::parse(url).map_err(|_| "不支持的活动页面".to_owned())?;
    // URL 解析器可能消去空的 userinfo，原文中的 @ 也需要检查。
    let before_query = url.split(['?', '#']).next().unwrap_or(url);
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("www.biubiu001.com")
        || parsed.port_or_known_default() != Some(443)
        || parsed.path() != ROUTE
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || before_query.contains('@')
    {
        return Err("不支持的活动页面".to_owned());
    }
    let id = parsed
        .query_pairs()
        .find(|(key, _)| key == "activityUuid")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| "活动编号无效".to_owned())?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err("活动编号无效".to_owned());
    }
    Ok(id)
}

pub fn public_url(id: &str) -> String {
    // 对齐 encodeURIComponent，而不是把空格编码为 + 的表单编码。
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    format!("{ORIGIN}{ROUTE}?activityUuid={encoded}")
}

pub fn parse_initial_state(html: &str) -> Result<Value, String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"window\.__INITIAL_STATE__\s*=\s*([\s\S]*?);\s*</script>")
            .expect("初始数据正则表达式无效")
    });
    let capture = pattern
        .captures(html)
        .ok_or_else(|| "活动页面格式已变化，未找到初始数据".to_owned())?;
    // 只解析 JSON，不执行脚本，也不对脚本表达式做求值。
    serde_json::from_str(&capture[1]).map_err(|error| format!("活动初始数据不是有效 JSON：{error}"))
}

fn task_text(task: &Value) -> String {
    format!(
        "{} {} {}",
        text_or_empty(task.get("title")),
        text_or_empty(task.get("subTitle")),
        text_or_empty(task.get("description"))
    )
}

fn task_game_name(task: &Value) -> Option<String> {
    let title = text_or_empty(task.get("title"));
    let text = task_text(task);
    static QUOTED_NAME: OnceLock<Regex> = OnceLock::new();
    static PLAIN_NAME: OnceLock<Regex> = OnceLock::new();
    static CLEAN_NAME: OnceLock<Regex> = OnceLock::new();
    let quoted_name = QUOTED_NAME
        .get_or_init(|| Regex::new(r"《([^》]+)》").expect("书名号游戏名正则表达式无效"));
    let plain_name = PLAIN_NAME.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)加速\s*(.+?)(?:超|超过|满|达到|[0-9]+(?:\.[0-9]+)?\s*{DURATION_UNIT})"
        ))
        .expect("游戏名正则表达式无效")
    });
    let clean_name = CLEAN_NAME.get_or_init(|| {
        Regex::new(
            r"(?i)(?:PC端|电脑端|PS[45]?端|Xbox端|Switch端|Steam\s*Deck端|手机端|移动端|安卓端|iOS端|手游端|游戏|系列游戏|累计|时长)",
        )
        .expect("游戏名清理正则表达式无效")
    });
    quoted_name
        .captures(&title)
        .map(|capture| capture[1].to_owned())
        .or_else(|| {
            plain_name.captures(&title).and_then(|capture| {
                let cleaned = clean_name.replace_all(&capture[1], "");
                let cleaned = cleaned.strip_suffix("系列").unwrap_or(&cleaned);
                let cleaned = cleaned.trim_matches(js_whitespace);
                // 无游戏名的“加速10分钟”可能把数字拆成名称，继续从说明提取。
                (!cleaned.is_empty() && cleaned.parse::<f64>().is_err()).then(|| cleaned.to_owned())
            })
        })
        .or_else(|| {
            quoted_name
                .captures(&text)
                .map(|capture| capture[1].to_owned())
        })
}

pub(crate) fn mobile_task_reason(task: &Value) -> Option<&'static str> {
    // 保留缓存中的手机端原因，避免说明缺失时被手动映射重新启用。
    mobile_task_reason_for(&task_text(task), task.get("reason").and_then(Value::as_str))
}

fn mobile_task_reason_for(text: &str, reason: Option<&str>) -> Option<&'static str> {
    (is_mobile(text) || reason == Some(MOBILE_REASON)).then_some(MOBILE_REASON)
}

pub fn task_requirement(task: &Value) -> Value {
    if number_is(task.get("type"), 9)
        && !task["taskId"].is_null()
        && task["awardNum"].as_u64().is_some_and(|count| count > 0)
    {
        return json!({"supported": false, "clickReward": true, "reason": "加速时可自动完成此点击任务并抽奖"});
    }
    if !number_is(task.get("type"), 7) {
        return json!({"supported": false, "reason": "此任务需要分享、邀请、绑定账号或其他操作"});
    }
    if let Some(reason) = mobile_task_reason(task) {
        return json!({"supported": false, "reason": reason});
    }
    let text = task_text(task);
    let platform = match task_platform(task) {
        Ok(platform) => platform,
        Err(reason) => return json!({"supported": false, "reason": reason}),
    };

    static DURATION: OnceLock<Regex> = OnceLock::new();
    let duration = DURATION.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)(?:累计)?加速[^。\n]*?([+-]?[0-9]+(?:\.[0-9]+)?)\s*({DURATION_UNIT})"
        ))
        .expect("任务时长正则表达式无效")
    });

    // 必须从“加速”之后匹配时长，避免将游戏版本、日期和抽奖次数当作时长。
    let mut seconds: Option<f64> = None;
    for capture in duration.captures_iter(&text) {
        let number = capture[1].parse::<f64>().unwrap_or(f64::INFINITY);
        let unit = capture[2].to_lowercase();
        let multiplier = if unit == "小时" || unit.starts_with('h') {
            3600.0
        } else if unit.starts_with('秒') || unit.starts_with('s') {
            1.0
        } else {
            60.0
        };
        let value = number * multiplier;
        seconds = Some(seconds.map_or(value, |previous| previous.max(value)));
    }
    let name = task_game_name(task);
    let valid_seconds = seconds
        .map(|value| value.is_finite() && value > 0.0 && value <= 86400.0)
        .unwrap_or(false);
    let mut requirement = json!({
        "supported": valid_seconds && name.is_some(),
        "gameName": name, "seconds": seconds.map(number_value), "platformId": platform
    });
    if !valid_seconds || name.is_none() {
        requirement["reason"] = json!(REQUIREMENT_REASON);
    }
    requirement
}

pub fn simplify_activity(entry: &Value, info: &Value, config: &Value) -> Result<Value, String> {
    let link = entry
        .get("activeLink")
        .and_then(Value::as_str)
        .ok_or_else(|| "不支持的活动页面".to_owned())?;
    let id = activity_id(link)?;
    let name = truthy_field(entry, "activeName")
        .or_else(|| truthy_field(config, "pageTitle"))
        .cloned()
        .unwrap_or_else(|| Value::String(id.clone()));
    let mut result = json!({
        "id": id, "name": name, "url": public_url(&id),
        "cover": truthy_field(entry, "activeCoverImg")
            .or_else(|| truthy_field(info, "activeCoverImg")).cloned().unwrap_or(json!("")),
        "isOver": truthy(info.get("isOver")),
        "tickets": number_value(truthy_field(info, "lotteryTicket").map(|value| js_number(Some(value))).unwrap_or(0.0)),
        "rules": truthy_field(config, "ruleContent").cloned().unwrap_or(json!([])),
        "freeGiftModule": truthy_field(info, "freeGiftModule").cloned().unwrap_or(Value::Null),
        "tasks": []
    });
    // 缺少字段与显式 null 不同：省略缺失时间，防止缓存错误活动被误判为过期。
    insert_present(
        &mut result,
        "startTime",
        truthy_field(info, "startTime").or_else(|| entry.get("startTime")),
    );
    insert_present(
        &mut result,
        "endTime",
        truthy_field(info, "endTime").or_else(|| entry.get("endTime")),
    );
    let mut tasks = Vec::new();
    if let Some(raw_tasks) = truthy_field(info, "tasks") {
        let raw_tasks = raw_tasks
            .as_array()
            .ok_or_else(|| "活动任务列表格式无效".to_owned())?;
        for task in raw_tasks {
            if !task.is_object() {
                return Err("活动任务数据格式无效".to_owned());
            }
            let task_id = task
                .get("taskId")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!(format!("type-{}", optional_id(task.get("type")))));
            // 保留所有说明文字，避免解析成功后在缓存、规划阶段丢失游戏名或移动端要求。
            let description = if truthy_field(task, "description").is_some() {
                json!(format!(
                    "{} {}",
                    text_or_empty(task.get("subTitle")),
                    text_or_empty(task.get("description"))
                )
                .trim_matches(js_whitespace))
            } else {
                truthy_field(task, "subTitle").cloned().unwrap_or(json!(""))
            };
            let mut simplified = json!({
                "id": task_id,
                "title": truthy_field(task, "title").cloned().unwrap_or(json!("")),
                "description": description
            });
            // 缺失计数不能作为领取前的零基线。
            let count = &task["finishCount"];
            if let Some(count) = count
                .as_u64()
                .or_else(|| count.as_str()?.trim().parse::<u64>().ok())
            {
                simplified["finishCount"] = json!(count);
            }
            for key in ["type", "status", "awardNum"] {
                insert_present(&mut simplified, key, task.get(key));
            }
            if let (Some(output), Value::Object(requirement)) =
                (simplified.as_object_mut(), task_requirement(task))
            {
                output.extend(requirement);
                output.insert(
                    "canConfigure".into(),
                    json!(output.contains_key("platformId")),
                );
            }
            tasks.push(simplified);
        }
    }
    result["tasks"] = Value::Array(tasks);
    Ok(result)
}

pub fn choose_game(name: &str, candidates: &[Value]) -> Option<Value> {
    let target = normalize_name(name);
    let base_target = strip_server_edition(name);
    let primary: Vec<&Value> = candidates
        .iter()
        .filter(|candidate| {
            let game = &candidate["gameInfo"];
            let display_names = format!(
                "{} {} {}",
                text_or_empty(game.get("aliasName")),
                text_or_empty(game.get("gameName")),
                text_or_empty(game.get("originName"))
            );
            !server_edition_conflicts(name, &display_names)
                && ["aliasName", "gameName", "originName"].iter().any(|key| {
                    let candidate_name = text_or_empty(game.get(*key));
                    let candidate_normalized = normalize_name(&candidate_name);
                    candidate_normalized == target
                        || (base_target != target
                            && strip_server_edition(&candidate_name) == base_target)
                })
        })
        .collect();
    if primary.len() == 1 {
        return Some(primary[0].clone());
    }
    let exact: Vec<&Value> = candidates
        .iter()
        .filter(|candidate| {
            let game = &candidate["gameInfo"];
            let display_names = format!(
                "{} {} {}",
                text_or_empty(game.get("aliasName")),
                text_or_empty(game.get("gameName")),
                text_or_empty(game.get("originName"))
            );
            if server_edition_conflicts(name, &display_names) {
                return false;
            }
            text_or_empty(candidate["gameInfo"].get("aliasSearchName"))
                .split(',')
                .any(|alias| {
                    normalize_name(alias) == target
                        || (base_target != target && strip_server_edition(alias) == base_target)
                })
        })
        .collect();
    if exact.len() == 1 {
        return Some(exact[0].clone());
    }
    None
}

pub fn game_search_terms(name: &str) -> Vec<String> {
    let base = strip_server_edition(name);
    if base.is_empty() || base == normalize_name(name) {
        return vec![name.to_owned()];
    }
    vec![name.to_owned(), base]
}

fn strip_server_edition(name: &str) -> String {
    let mut normalized = normalize_name(name);
    for marker in CHINA_SERVER_MARKERS
        .iter()
        .chain(INTERNATIONAL_SERVER_MARKERS.iter())
    {
        normalized = normalized.replace(marker, "");
    }
    normalized
}

fn server_edition_conflicts(requested: &str, candidate: &str) -> bool {
    let requested = normalize_name(requested);
    let candidate = normalize_name(candidate);
    (CHINA_SERVER_MARKERS
        .iter()
        .any(|marker| requested.contains(marker))
        && INTERNATIONAL_SERVER_MARKERS
            .iter()
            .any(|marker| candidate.contains(marker)))
        || (INTERNATIONAL_SERVER_MARKERS
            .iter()
            .any(|marker| requested.contains(marker))
            && CHINA_SERVER_MARKERS
                .iter()
                .any(|marker| candidate.contains(marker)))
}

pub fn normalize_name(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|&c| {
            !js_whitespace(c)
                && !matches!(
                    c,
                    '：' | '《' | '》' | ':' | '(' | ')' | '（' | '）' | '·' | '-'
                )
        })
        .collect()
}

pub fn day_key(time: i64) -> String {
    let shanghai = FixedOffset::east_opt(8 * 3600).expect("上海时区偏移无效");
    Utc.timestamp_millis_opt(time)
        .single()
        .map(|date| date.with_timezone(&shanghai).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub fn acceleration_matches(
    status: &Value,
    game_id: i64,
    platform: i64,
    area_id: Option<i64>,
) -> bool {
    let actual_platform = status
        .get("platformId")
        .filter(|value| !value.is_null())
        .map_or(Some(PC_PLATFORM), Value::as_i64);
    status["active"] == true
        && number_is(status.get("gameId"), game_id)
        && actual_platform == Some(platform)
        && area_id.is_none_or(|area| number_is(status.get("areaId"), area))
}

pub fn valid_interval(
    previous: &Value,
    current: &Value,
    wall_delta_ms: f64,
    monotonic_delta_ms: f64,
    game_id: i64,
    max_gap: f64,
) -> f64 {
    if !truthy(previous.get("active"))
        || !truthy(current.get("active"))
        || !number_is(previous.get("gameId"), game_id)
        || !number_is(current.get("gameId"), game_id)
        || !wall_delta_ms.is_finite()
        || !monotonic_delta_ms.is_finite()
        || !max_gap.is_finite()
        || wall_delta_ms < 0.0
        || monotonic_delta_ms < 0.0
        || max_gap < 0.0
        || wall_delta_ms > max_gap
        || monotonic_delta_ms > max_gap
    {
        return 0.0;
    }
    wall_delta_ms.min(monotonic_delta_ms) / 1000.0
}

pub fn value_id(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                value.to_string()
            } else if let Some(value) = value.as_u64() {
                value.to_string()
            } else {
                let value = value.as_f64().unwrap_or(0.0);
                if value == 0.0 {
                    "0".to_owned()
                } else {
                    value.to_string()
                }
            }
        }
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    value_id(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

pub fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

fn is_mobile(text: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r"手机端|移动端|安卓|手游|iOS(?:$|[^a-zA-Z])|(?i:(?:^|[^a-z])ios(?:$|[^a-z])|ios(?:端|版|平台))")
                .expect("手机任务正则表达式无效")
        })
        .is_match(text)
}

fn js_whitespace(c: char) -> bool {
    // ECMAScript 的空白包含 BOM，不包含 Unicode 的 NEL。
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}'
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn truthy_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|value| truthy(Some(value)))
}

fn optional_id(value: Option<&Value>) -> String {
    value
        .map(value_id)
        .unwrap_or_else(|| "undefined".to_owned())
}

fn text_or_empty(value: Option<&Value>) -> String {
    if truthy(value) {
        optional_id(value)
    } else {
        String::new()
    }
}

fn insert_present(output: &mut Value, key: &str, value: Option<&Value>) {
    if let Some(value) = value {
        output[key] = value.clone();
    }
}

fn number_is(value: Option<&Value>, expected: i64) -> bool {
    match value {
        Some(Value::Number(value)) => number_is_number(value, expected),
        _ => false,
    }
}

fn number_is_number(value: &serde_json::Number, expected: i64) -> bool {
    if let Some(integer) = value.as_i64() {
        return integer == expected;
    }
    if let Some(integer) = value.as_u64() {
        return expected >= 0 && integer == expected as u64;
    }
    value.as_f64() == Some(expected as f64)
}

fn number_value(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 {
        if value >= i64::MIN as f64 && value < i64::MAX as f64 {
            return Value::from(value as i64);
        }
        if value >= 0.0 && value < u64::MAX as f64 {
            return Value::from(value as u64);
        }
    }
    Value::from(value)
}

pub(crate) fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(value)) => {
            if *value {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(value)) => value.as_f64().unwrap_or(f64::NAN),
        Some(value @ Value::String(_)) | Some(value @ Value::Array(_)) => {
            let text = value_id(value);
            let text = text.trim_matches(js_whitespace);
            if text.is_empty() {
                return 0.0;
            }
            for (prefixes, radix) in [(["0x", "0X"], 16), (["0b", "0B"], 2), (["0o", "0O"], 8)] {
                if let Some(digits) = prefixes
                    .iter()
                    .find_map(|prefix| text.strip_prefix(*prefix))
                {
                    if digits.is_empty() {
                        return f64::NAN;
                    }
                    return digits
                        .chars()
                        .try_fold(0.0, |number, c| {
                            c.to_digit(radix)
                                .map(|digit| number * f64::from(radix) + f64::from(digit))
                        })
                        .unwrap_or(f64::NAN);
                }
            }
            match text {
                "Infinity" | "+Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                _ => {
                    static DECIMAL: OnceLock<Regex> = OnceLock::new();
                    let pattern = DECIMAL.get_or_init(|| {
                        Regex::new(r"^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$")
                            .expect("数值格式正则表达式无效")
                    });
                    if pattern.is_match(text) {
                        text.parse::<f64>().unwrap_or(f64::NAN)
                    } else {
                        f64::NAN
                    }
                }
            }
        }
        Some(Value::Object(_)) => f64::NAN,
    }
}

fn deadline(group: &TaskGroup) -> f64 {
    let mut earliest = f64::INFINITY;
    for task in &group.tasks {
        let time = js_number(task.end_time.value());
        if time.is_nan() {
            return f64::NAN;
        }
        earliest = earliest.min(time);
    }
    earliest
}

#[cfg(test)]
#[path = "domain/tests.rs"]
mod tests;
