use super::*;
use std::collections::HashMap;

pub fn build_plan(
    activities: &[Value],
    mappings: &Value,
    selected: Option<&[String]>,
    now: i64,
) -> Plan {
    let mappings = serde_json::from_value(mappings.clone()).unwrap_or_default();
    build_plan_from_cache(activities, &mappings, selected, now)
}

pub(crate) fn build_plan_from_cache(
    activities: &[Value],
    mappings: &MappingCache,
    selected: Option<&[String]>,
    now: i64,
) -> Plan {
    let mut groups: Vec<TaskGroup> = Vec::new();
    let mut indices: HashMap<String, usize> = HashMap::new();
    let mut skipped = Vec::new();
    for raw_activity in activities {
        let activity = match serde_json::from_value::<CachedActivity>(raw_activity.clone()) {
            Ok(activity) => activity,
            Err(_) => {
                skipped.push(SkippedTask {
                    reason: "活动缓存格式无效，请刷新活动".to_owned(),
                    activity_id: raw_activity["id"]
                        .as_str()
                        .map_or(RecordField::Missing, |id| RecordField::Value(id.to_owned())),
                    ..SkippedTask::default()
                });
                continue;
            }
        };
        if let Some(selected) = selected {
            if !activity
                .id
                .value()
                .and_then(OperationId::as_str)
                .map(|id| selected.iter().any(|selected_id| selected_id == id))
                .unwrap_or(false)
            {
                continue;
            }
        }
        // JS 对 undefined 的数值比较为 false；缺失日期本身不是排除理由。
        if activity.is_over.value().copied().unwrap_or(false)
            || js_number(activity.start_time.value()) > now as f64
            || js_number(activity.end_time.value()) <= now as f64
        {
            skipped.push(SkippedTask {
                reason: "活动未开始或已结束".to_owned(),
                activity_id: raw_activity["id"]
                    .as_str()
                    .map_or(RecordField::Missing, |id| RecordField::Value(id.to_owned())),
                ..SkippedTask::default()
            });
            continue;
        }
        for raw_task in activity.tasks.value().into_iter().flatten() {
            if !number_is(raw_task.get("type"), 7) {
                continue;
            }
            let key = format!(
                "{}:{}",
                optional_id(raw_activity.get("id")),
                optional_id(raw_task.get("id"))
            );
            if let Some(reason) = mobile_task_reason(raw_task) {
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: reason.to_owned(),
                    ..SkippedTask::default()
                });
                continue;
            }
            if number_is(raw_task.get("status"), 3) {
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: "服务器显示已领取".to_owned(),
                    ..SkippedTask::default()
                });
                continue;
            }
            let task = match serde_json::from_value::<CachedTask>(raw_task.clone()) {
                Ok(task) => task,
                Err(_) => {
                    skipped.push(SkippedTask {
                        key: RecordField::Value(key),
                        reason: "任务格式无效，请刷新活动".to_owned(),
                        ..SkippedTask::default()
                    });
                    continue;
                }
            };
            if !number_is_number(&task.kind, 7) {
                continue;
            }
            let mapping = mappings.get(&key).and_then(MappingRecord::typed);
            let seconds = mapping
                .and_then(|mapping| mapping.seconds.value())
                .or_else(|| task.seconds.value())
                .and_then(serde_json::Number::as_f64);
            let manual = mapping
                .and_then(|mapping| mapping.manual.value())
                .copied()
                .unwrap_or(false);
            if (!task.supported.value().copied().unwrap_or(false) && !manual)
                || mapping
                    .and_then(|mapping| mapping.game_id.value())
                    .and_then(serde_json::Number::as_f64)
                    .is_none_or(|game_id| game_id == 0.0)
                || !seconds
                    .map(|value| value.is_finite() && (1.0..=86400.0).contains(&value))
                    .unwrap_or(false)
            {
                let reason = task
                    .reason
                    .value()
                    .filter(|reason| !reason.is_empty())
                    .map(String::as_str)
                    .unwrap_or("请选择准确的游戏和时长");
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: reason.to_owned(),
                    ..SkippedTask::default()
                });
                continue;
            }
            let platform = match cached_task_platform(&task) {
                Ok(platform) => platform,
                Err(reason) => {
                    skipped.push(SkippedTask {
                        key: RecordField::Value(key),
                        reason,
                        ..SkippedTask::default()
                    });
                    continue;
                }
            };
            let mapped_platform = mapping.map_or(Some(PC_PLATFORM), GameMapping::platform);
            if mapped_platform != Some(platform) {
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: format!(
                        "游戏映射与任务要求的 {} 平台不符，请刷新活动或重新设置",
                        platform_name(platform)
                    ),
                    ..SkippedTask::default()
                });
                continue;
            }
            let seconds = seconds.unwrap_or(0.0);
            let planned = match (
                activity.id.value().and_then(OperationId::as_str),
                task.id.value(),
                activity.name.clone(),
            ) {
                (Some(activity_id), Some(task_id), activity_name) => PlannedTask {
                    key: key.clone(),
                    activity_id: activity_id.to_owned(),
                    task_id: task_id.clone(),
                    seconds: number_value(seconds).as_number().unwrap().clone(),
                    activity_name,
                    title: task.title.clone(),
                    status: task.status.clone(),
                    manual: RecordField::Value(manual),
                    end_time: activity.end_time.clone(),
                    click_reward: RecordField::Missing,
                    extra: Default::default(),
                },
                _ => {
                    skipped.push(SkippedTask {
                        key: RecordField::Value(key),
                        reason: "任务格式无效，请刷新活动".to_owned(),
                        ..SkippedTask::default()
                    });
                    continue;
                }
            };
            let Some(mapping) = mapping else {
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: "游戏映射格式无效，请重新设置".to_owned(),
                    ..SkippedTask::default()
                });
                continue;
            };
            let game_id = mapping.game_id.value().and_then(serde_json::Number::as_i64);
            let Some(game_id) = game_id else {
                skipped.push(SkippedTask {
                    key: RecordField::Value(key),
                    reason: "游戏映射格式无效，请重新设置".to_owned(),
                    ..SkippedTask::default()
                });
                continue;
            };
            let area_id = match &mapping.area_id {
                RecordField::Value(value) => match value.as_i64() {
                    Some(area) if area >= 0 => RecordField::Value(area),
                    _ => {
                        skipped.push(SkippedTask {
                            key: RecordField::Value(key),
                            reason: "游戏映射格式无效，请重新设置".to_owned(),
                            ..SkippedTask::default()
                        });
                        continue;
                    }
                },
                RecordField::Null => RecordField::Null,
                RecordField::Missing => RecordField::Missing,
            };
            let area = area_id.value().copied().filter(|area| *area != 0);
            let mut group_key = format!(
                "{}:{}",
                game_id,
                area.map_or_else(|| "auto".to_owned(), |area| area.to_string())
            );
            if platform != PC_PLATFORM {
                group_key = format!("{platform}:{group_key}");
            }
            let index = match indices.get(&group_key) {
                Some(index) => *index,
                None => {
                    let index = groups.len();
                    if game_id <= 0 {
                        skipped.push(SkippedTask {
                            key: RecordField::Value(key),
                            reason: "游戏映射格式无效，请重新设置".to_owned(),
                            ..SkippedTask::default()
                        });
                        continue;
                    };
                    let group = TaskGroup {
                        id: group_key.clone(),
                        game_id,
                        tasks: Vec::new(),
                        seconds: Number::from(0),
                        platform_id: RecordField::Value(platform),
                        area_id,
                        game_name: mapping.game_name.clone(),
                        access: RecordField::Missing,
                        anniversary: RecordField::Missing,
                        extra: Default::default(),
                    };
                    groups.push(group);
                    indices.insert(group_key, index);
                    index
                }
            };
            let group = &mut groups[index];
            let required = if task
                .status
                .value()
                .is_some_and(|status| number_is_number(status, 2))
            {
                0.0
            } else {
                seconds
            };
            group.seconds = number_value(group.seconds.as_f64().unwrap().max(required))
                .as_number()
                .unwrap()
                .clone();
            group.tasks.push(planned);
        }
    }
    let total: f64 = groups
        .iter()
        .map(|group| group.seconds.as_f64().unwrap())
        .sum();
    // 分组数量较少，稳定插入排序保留相同截止时间的顺序。
    // 缺失时间与 JS 的 NaN 一样不移动，避免非全序比较导致 Rust 排序器报错。
    let mut deadlines: Vec<f64> = groups.iter().map(deadline).collect();
    for index in 1..groups.len() {
        let mut position = index;
        while position > 0 && deadlines[position] < deadlines[position - 1] {
            groups.swap(position, position - 1);
            deadlines.swap(position, position - 1);
            position -= 1;
        }
    }
    Plan {
        groups,
        skipped,
        total_seconds: number_value(total).as_number().unwrap().clone(),
        extra: Default::default(),
    }
}
