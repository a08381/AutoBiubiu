use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::collections::HashMap;

// 旧记录字段的缺失和显式 null 都属于原始证据，保存时不能互相替换。
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum RecordField<T> {
    Value(T),
    Null,
    #[default]
    #[serde(skip)]
    Missing,
}

impl<T> RecordField<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum OperationId {
    Number(Number),
    Text(String),
}

impl OperationId {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            Self::Number(_) => None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedActivity {
    #[serde(default)]
    pub id: RecordField<OperationId>,
    #[serde(default)]
    pub name: RecordField<String>,
    #[serde(default)]
    pub is_over: RecordField<bool>,
    #[serde(default)]
    pub start_time: RecordField<Value>,
    #[serde(default)]
    pub end_time: RecordField<Value>,
    #[serde(default)]
    pub tasks: RecordField<Vec<Value>>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedTask {
    #[serde(default)]
    pub id: RecordField<OperationId>,
    #[serde(rename = "type")]
    pub kind: Number,
    #[serde(default)]
    pub status: RecordField<Number>,
    #[serde(default)]
    pub title: RecordField<String>,
    #[serde(default)]
    pub description: RecordField<String>,
    #[serde(default)]
    pub supported: RecordField<bool>,
    #[serde(default)]
    pub reason: RecordField<String>,
    #[serde(default)]
    pub platform_id: RecordField<Number>,
    #[serde(default)]
    pub seconds: RecordField<Number>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GameMapping {
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub game_id: RecordField<Number>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub game_name: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub platform_id: RecordField<Number>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub area_id: RecordField<Number>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub area_name: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub seconds: RecordField<Number>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub manual: RecordField<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum MappingRecord {
    Typed(GameMapping),
    Raw(Value),
}

impl MappingRecord {
    pub(crate) fn typed(&self) -> Option<&GameMapping> {
        match self {
            Self::Typed(mapping) => Some(mapping),
            Self::Raw(_) => None,
        }
    }

    pub(crate) fn platform(&self) -> Option<i64> {
        match self {
            Self::Typed(mapping) => mapping.platform(),
            Self::Raw(value) => value
                .get("platformId")
                .filter(|value| !value.is_null())
                .map_or(Some(super::PC_PLATFORM), Value::as_i64),
        }
    }

    pub(crate) fn is_manual(&self) -> bool {
        self.typed()
            .and_then(|mapping| mapping.manual.value())
            .copied()
            .unwrap_or(false)
    }

    pub(crate) fn from_value(value: Value) -> Self {
        match serde_json::from_value(value.clone()) {
            Ok(mapping) => Self::Typed(mapping),
            Err(_) => Self::Raw(value),
        }
    }
}

pub(crate) type MappingCache = HashMap<String, MappingRecord>;

impl GameMapping {
    pub(crate) fn platform(&self) -> Option<i64> {
        match &self.platform_id {
            RecordField::Value(platform) => platform.as_i64(),
            RecordField::Null | RecordField::Missing => Some(super::PC_PLATFORM),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActivityEntry {
    pub active_link: String,
    #[serde(default)]
    pub active_name: String,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub manual: RecordField<bool>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub active_cover_img: RecordField<Value>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub start_time: RecordField<Value>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub end_time: RecordField<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AccessKind {
    Member,
    LimitedFree,
    FreeCatalog,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlannedTask {
    pub key: String,
    pub activity_id: String,
    pub task_id: OperationId,
    pub seconds: Number,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub activity_name: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub title: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub status: RecordField<Number>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub manual: RecordField<bool>,
    // 截止时间沿用活动协议的转换规则；活动缓存类型迁移前保留原值。
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub end_time: RecordField<Value>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub click_reward: RecordField<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskGroup {
    pub id: String,
    pub game_id: i64,
    pub tasks: Vec<PlannedTask>,
    pub seconds: Number,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub platform_id: RecordField<i64>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub area_id: RecordField<i64>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub game_name: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub access: RecordField<AccessKind>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub anniversary: RecordField<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkippedTask {
    pub reason: String,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub key: RecordField<String>,
    #[serde(default, skip_serializing_if = "RecordField::is_missing")]
    pub activity_id: RecordField<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    pub groups: Vec<TaskGroup>,
    pub skipped: Vec<SkippedTask>,
    pub total_seconds: Number,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
