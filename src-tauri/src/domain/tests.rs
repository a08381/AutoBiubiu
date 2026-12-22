use super::*;
use serde_json::Map;

const NOW: i64 = 1_000_000;

fn activity(id: &str, seconds: i64, status: i64) -> Value {
    json!({"id": id, "name": id, "startTime": 1, "endTime": NOW + 86400000,
            "tickets": 0, "tasks": [{"id": 1, "type": 7, "status": status,
                "supported": true, "title": "加速", "seconds": seconds}]})
}

fn mapping(pairs: &[(&str, i64)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(id, game)| {
                (
                    format!("{id}:1"),
                    json!({"gameId": game, "gameName": "游戏"}),
                )
            })
            .collect::<Map<String, Value>>(),
    )
}

#[path = "tests/activity.rs"]
mod activity;
#[path = "tests/games.rs"]
mod games;
#[path = "tests/planning.rs"]
mod planning;
#[path = "tests/time.rs"]
mod time;
