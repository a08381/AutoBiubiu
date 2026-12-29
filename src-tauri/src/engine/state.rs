use super::PendingOperation;
use crate::domain::{OperationId, Plan, RecordField, TaskGroup};
use crate::storage::Storage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::sync::Arc;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Archive {
    results: Vec<PrizeRecord>,
    duration_history: Vec<DurationHistoryRecord>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum RecordTime {
    Milliseconds(i64),
    Text(String),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct RunLog {
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub time: RecordField<RecordTime>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub level: RecordField<String>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub message: RecordField<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct PrizeRecord {
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub time: RecordField<RecordTime>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub activity_id: RecordField<String>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub activity_name: RecordField<String>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub inventory_detail_id: RecordField<OperationId>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub before_tickets: RecordField<u64>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub prize_name: RecordField<String>,
    // 服务端奖品正文作为证据原样保留，不参与本地记录结构的推断。
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub result: RecordField<Value>,
    #[serde(skip_serializing_if = "RecordField::is_missing")]
    pub detail: RecordField<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DurationHistoryRecord {
    pub time: i64,
    // 保留旧记录中的整数或小数表示，避免重写历史记录的数值格式。
    pub membership_seconds: Number,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub acceleration_seconds: RecordField<Number>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RunStatus {
    #[default]
    Idle,
    Starting,
    Running,
    Stopping,
    Stopped,
    Completed,
    Error,
    Interrupted,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct RunState {
    pub status: RunStatus,
    #[serde(skip)]
    archive: Arc<Archive>,
    archived_results: usize,
    archived_durations: usize,
    pub(super) logs: Vec<RunLog>,
    pub(super) results: Vec<PrizeRecord>,
    pub(super) duration_history: Vec<DurationHistoryRecord>,
    // 待核对内容是操作证据，恢复时保留原字段（包括显式 null 和旧扩展字段）。
    pub pending: Option<Value>,
    pub group: Option<TaskGroup>,
    pub elapsed: f64,
    pub accelerated_seconds_total: f64,
    pub owned_game_id: Option<i64>,
    pub cleanup_error: Option<String>,
    pub message: String,
    pub day: String,
    pub plan: Option<Plan>,
    pub membership_earned: Option<String>,
    pub started_at: Option<i64>,
    pub selected_ids: Vec<String>,
    pub auto_click_tasks: bool,
    pub anniversary: bool,
    pub reward_history_reconciled: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl RunState {
    pub(super) async fn load_archive(&mut self, storage: &Storage) -> Result<(), String> {
        if self.archived_results == 0 && self.archived_durations == 0 {
            return Ok(());
        }
        let mut archive: Archive =
            serde_json::from_value(storage.read("run-history.json", Value::Null).await?)
                .map_err(|error| format!("读取历史归档失败：{error}"))?;
        if archive.results.len() < self.archived_results
            || archive.duration_history.len() < self.archived_durations
        {
            return Err("历史归档不完整，请检查 run-history.json".into());
        }
        // 归档先写，run.json 后提交。断电后只取已提交的前缀，避免重复计入。
        archive.results.truncate(self.archived_results);
        archive.duration_history.truncate(self.archived_durations);
        self.archive = Arc::new(archive);
        Ok(())
    }

    pub(super) async fn archive_history(&mut self, storage: &Storage) -> Result<bool, String> {
        const LIMIT: usize = 512;
        if self.results.len() <= LIMIT && self.duration_history.len() <= LIMIT {
            return Ok(false);
        }
        let archive = Arc::make_mut(&mut self.archive);
        if self.results.len() > LIMIT {
            archive
                .results
                .extend(self.results.drain(..self.results.len() - LIMIT / 2));
        }
        if self.duration_history.len() > LIMIT {
            archive.duration_history.extend(
                self.duration_history
                    .drain(..self.duration_history.len() - LIMIT / 2),
            );
        }
        storage.write("run-history.json", &json!(archive)).await?;
        self.archived_results = archive.results.len();
        self.archived_durations = archive.duration_history.len();
        Ok(true)
    }

    pub(super) fn snapshot(&self) -> Value {
        let mut value = json!(self);
        if self.archived_results > 0 {
            value["results"]
                .as_array_mut()
                .unwrap()
                .splice(..0, self.archive.results.iter().map(|record| json!(record)));
        }
        if self.archived_durations > 0 {
            value["durationHistory"].as_array_mut().unwrap().splice(
                ..0,
                self.archive
                    .duration_history
                    .iter()
                    .map(|record| json!(record)),
            );
        }
        value
    }
}

pub(super) fn restore_run(mut saved: Value) -> Result<RunState, String> {
    if !saved.is_object() {
        return Err("运行记录格式无效，请检查 run.json".to_owned());
    }
    serde_json::from_value::<Option<PendingOperation>>(saved["pending"].clone())
        .map_err(|_| "运行记录的待核对操作格式无效，请检查 run.json 中的 pending")?;
    if !saved["ownedGameId"].is_null() {
        let id = crate::backend::positive_integer(&saved["ownedGameId"])
            .or_else(|| {
                saved["ownedGameId"]
                    .as_str()?
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
            })
            .ok_or("运行记录的遗留游戏编号无效，请检查 run.json 中的 ownedGameId")?;
        saved["ownedGameId"] = json!(id);
    }
    let mut run: RunState = serde_json::from_value(saved)
        .map_err(|error| format!("运行记录格式无效，请检查 run.json：{error}"))?;
    let valid_seconds = |value: &Number| {
        value
            .as_f64()
            .is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0)
    };
    if run.elapsed < 0.0
        || run.accelerated_seconds_total < 0.0
        || !run.duration_history.iter().all(|record| {
            valid_seconds(&record.membership_seconds)
                && record
                    .acceleration_seconds
                    .value()
                    .is_none_or(valid_seconds)
        })
    {
        return Err("运行记录的时长数据无效".to_owned());
    }
    if run
        .plan
        .iter()
        .any(|plan| !valid_seconds(&plan.total_seconds))
        || run
            .plan
            .iter()
            .flat_map(|plan| &plan.groups)
            .chain(run.group.iter())
            .any(|group| {
                group.game_id <= 0
                    || !crate::domain::supported_platform(
                        group
                            .platform_id
                            .value()
                            .copied()
                            .unwrap_or(crate::domain::PC_PLATFORM),
                    )
                    || group.area_id.value().is_some_and(|area| *area < 0)
                    || !(0.0..=86400.0).contains(&group.seconds.as_f64().unwrap())
                    || group
                        .tasks
                        .iter()
                        .any(|task| !(1.0..=86400.0).contains(&task.seconds.as_f64().unwrap()))
            })
    {
        return Err("运行记录的执行计划无效，请检查 run.json 中的 plan 和 group".to_owned());
    }
    if matches!(
        run.status,
        RunStatus::Running | RunStatus::Stopping | RunStatus::Starting
    ) {
        run.status = RunStatus::Interrupted;
        run.message = "上次运行中断；重新运行会核对服务器状态，并从零保守计时。".to_owned();
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_plans_keep_nested_evidence_identifiers_and_optional_fields() {
        for task_id in [json!(42), json!(42.0), json!("0042")] {
            for platform in [None, Some(Value::Null), Some(json!(6))] {
                let mut group = json!({
                    "id":"42:auto","gameId":42,"gameName":null,"areaId":null,"seconds":1.5,
                    "tasks":[{"key":"a:42","activityId":"a","activityName":null,"taskId":task_id,
                        "title":null,"seconds":1.5,"status":1.0,"manual":null,"endTime":"invalid date",
                        "legacyTask":{"evidence":[null,"保留"]}}],
                    "access":"limited-free","legacyGroup":true
                });
                if let Some(platform) = platform {
                    group["platformId"] = platform;
                }
                let saved = json!({
                    "status":"running","ownedGameId":42,
                    "pending":{"kind":"claim-reconcile","taskId":task_id},
                    "group":group,"plan":{"groups":[group],"skipped":[
                        {"key":null,"activityId":null,"reason":"旧跳过记录","legacySkip":true},
                        {"reason":"缺少映射"}
                    ],"totalSeconds":1.5,"legacyPlan":{"version":1}}
                });
                let mut serialized = json!(restore_run(saved.clone()).unwrap());
                assert_eq!(serialized["status"], "interrupted");
                for _ in 0..2 {
                    for field in ["plan", "group", "pending", "ownedGameId"] {
                        assert_eq!(serialized[field], saved[field], "{field}");
                    }
                    serialized = json!(restore_run(serialized).unwrap());
                }
            }
        }
        for saved in [json!({}), json!({"plan":null,"group":null})] {
            let restored = restore_run(saved).unwrap();
            assert!(restored.plan.is_none());
            assert!(restored.group.is_none());
        }
    }

    #[test]
    fn legacy_records_preserve_missing_null_identifiers_and_nested_evidence() {
        let saved = json!({
            "pending":{"kind":"draw-reconcile","inventoryDetailId":"00042"},
            "logs":[
                {"message":"旧日志"},
                {"time":"2026-11-08T12:00:00Z","level":null,"message":null,"phase":"旧阶段"},
                {"time":123,"level":"info","message":"完整日志","detail":{"old":true}}
            ],
            "results":[
                {},
                {"time":null,"activityId":null,"activityName":null,"inventoryDetailId":null,
                 "beforeTickets":null,"prizeName":null,"result":null,"detail":null},
                {"time":"2026-11-08T12:00:00Z","inventoryDetailId":"00042",
                 "prizeName":"会员3小时","legacy":{"nested":[null,1,"原始证据"]}},
                {"time":123,"inventoryDetailId":42,"beforeTickets":0,
                 "result":{"inventoryDetailId":"00042"},"detail":{"grantStatus":1,"extra":null}}
            ]
        });
        let mut run = restore_run(saved.clone()).unwrap();
        run.status = RunStatus::Stopped;
        let mut serialized = json!(run);
        for _ in 0..2 {
            for field in ["logs", "results", "pending"] {
                assert_eq!(serialized[field], saved[field], "{field}");
            }
            serialized = json!(restore_run(serialized).unwrap());
        }
    }

    #[test]
    fn duration_history_preserves_numeric_format_and_unknown_acceleration() {
        let records = json!([
            {"time":1,"membershipSeconds":0},
            {"time":2,"membershipSeconds":1800,"accelerationSeconds":null,"legacy":true},
            {"time":3,"membershipSeconds":1.25,"accelerationSeconds":0},
            {"time":4,"membershipSeconds":3600.0,"accelerationSeconds":12.5},
            {"time":5,"membershipSeconds":18446744073709551615_u64,"accelerationSeconds":0.5}
        ]);
        let run = restore_run(json!({"durationHistory":records})).unwrap();
        assert_eq!(json!(run)["durationHistory"], records);
    }

    #[test]
    fn restored_state_keeps_pending_evidence_and_extensions_through_an_update() {
        let pending = json!({"kind":"claim","taskId":"001","startedAt":null,
            "legacyField":{"note":"需要核对"}});
        let mut run = restore_run(json!({
            "status":"running","ownedGameId":"42","elapsed":2.5,"pending":pending,
            "legacyRunField":{"version":1},
            "results":[{"prizeName":"旧奖品","legacyPrizeField":true}]
        }))
        .unwrap();
        assert_eq!(run.status, RunStatus::Interrupted);
        assert_eq!(run.owned_game_id, Some(42));
        assert_eq!(run.elapsed, 2.5);
        assert!(!run.auto_click_tasks);
        assert!(run.selected_ids.is_empty());
        run.status = RunStatus::Stopped;
        run.logs.push(RunLog {
            time: RecordField::Value(RecordTime::Milliseconds(1)),
            level: RecordField::Value("info".to_owned()),
            message: RecordField::Value("已停止".to_owned()),
            extra: Map::new(),
        });
        let saved = json!(run);
        assert_eq!(saved["pending"], pending);
        assert_eq!(saved["legacyRunField"], json!({"version":1}));
        assert_eq!(saved["results"][0]["legacyPrizeField"], true);
        assert_eq!(saved["status"], "stopped");
        assert_eq!(saved["ownedGameId"], 42);
        assert_eq!(saved["logs"][0]["message"], "已停止");
        let restored = restore_run(saved).unwrap();
        assert_eq!(restored.status, RunStatus::Stopped);
        assert_eq!(restored.pending, Some(pending));
    }
}
