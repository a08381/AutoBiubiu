use super::*;

#[test]
fn verified_time_rejects_sleep_disconnects_and_game_changes() {
    let active = json!({"active":true,"gameId":1});
    assert_eq!(
        valid_interval(&active, &active, 5000.0, 5000.0, 1, 15000.0),
        5.0
    );
    assert_eq!(
        valid_interval(&active, &active, 600000.0, 5000.0, 1, 15000.0),
        0.0
    );
    assert_eq!(
        valid_interval(
            &active,
            &json!({"active":false}),
            5000.0,
            5000.0,
            1,
            15000.0
        ),
        0.0
    );
    assert_eq!(
        valid_interval(
            &active,
            &json!({"active":true,"gameId":2}),
            5000.0,
            5000.0,
            1,
            15000.0
        ),
        0.0
    );
    assert_eq!(
        valid_interval(&Value::Null, &active, 5000.0, 5000.0, 1, 15000.0),
        0.0
    );
    assert_eq!(
        valid_interval(
            &json!({"active":true,"gameId":"1"}),
            &active,
            5000.0,
            5000.0,
            1,
            15000.0
        ),
        0.0
    );
}

#[test]
fn verified_time_takes_minimum_and_accepts_max_gap_boundary() {
    let active = json!({"active":true,"gameId":1});
    assert_eq!(
        valid_interval(&active, &active, 5000.0, 4500.0, 1, 15000.0),
        4.5
    );
    assert_eq!(
        valid_interval(&active, &active, 4500.0, 5000.0, 1, 15000.0),
        4.5
    );
    assert_eq!(
        valid_interval(&active, &active, 15000.0, 15000.0, 1, 15000.0),
        15.0
    );
    assert_eq!(
        valid_interval(&active, &active, 15001.0, 5000.0, 1, 15000.0),
        0.0
    );
    assert_eq!(
        valid_interval(&active, &active, 5000.0, 15001.0, 1, 15000.0),
        0.0
    );
    assert_eq!(valid_interval(&active, &active, 0.0, 0.0, 1, 0.0), 0.0);
}

#[test]
fn verified_time_rejects_negative_and_non_finite_deltas() {
    let active = json!({"active":true,"gameId":1});
    for delta in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            valid_interval(&active, &active, delta, 5000.0, 1, 15000.0),
            0.0
        );
        assert_eq!(
            valid_interval(&active, &active, 5000.0, delta, 1, 15000.0),
            0.0
        );
    }
    assert_eq!(
        valid_interval(&active, &active, 5000.0, 5000.0, 1, f64::NAN),
        0.0
    );
}

#[test]
fn day_key_uses_shanghai_midnight_instead_of_host_timezone() {
    let before = chrono::DateTime::parse_from_rfc3339("2026-11-07T15:59:59Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(day_key(before), "2026-11-07");
    assert_eq!(day_key(before + 999), "2026-11-07");
    assert_eq!(day_key(before + 1000), "2026-11-08");
}

#[test]
fn day_key_handles_epoch_negative_times_and_year_rollover() {
    assert_eq!(day_key(0), "1970-01-01");
    assert_eq!(day_key(-8 * 3600 * 1000 - 1), "1969-12-31");
    let rollover = chrono::DateTime::parse_from_rfc3339("2026-12-31T16:00:00Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(day_key(rollover), "2027-01-01");
}

#[test]
fn clock_returns_epoch_milliseconds() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let value = now_ms();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(value >= before && value <= after);
}
