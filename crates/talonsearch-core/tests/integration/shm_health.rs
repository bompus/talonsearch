//! Integration tests for zero-IPC `state.shm` writer health/staleness visibility.

use crate::dir::TempDir;
use serde_json::Value;
use talonsearch_core::{
    command, DocInput, IndexSchema, TalonEngine, WriterHealth, WriterHealthState,
};

fn stats_json(engine: &TalonEngine) -> Value {
    let raw = command::run(engine, engine.mapper(), r#"{"op":"stats"}"#);
    serde_json::from_slice(&raw).expect("stats command must return valid JSON")
}

#[test]
fn writer_health_is_omitted_until_set_and_immediately_visible_to_live_readers() {
    let dir = TempDir::of("shm", "writer_health_live", false);
    let writer = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();

    // Unset by default: `writer_health()` is `None` and omitted from stats JSON.
    assert_eq!(writer.writer_health(), None);
    assert_eq!(reader.writer_health(), None);
    let initial = stats_json(&reader);
    assert_eq!(initial["ok"], true);
    assert!(
        initial.get("writer_health").is_none(),
        "unset writer_health must be omitted: {initial}"
    );

    // Normal document writes and segment flushes must not populate unset health slots.
    writer
        .upsert_live(DocInput {
            id: 1,
            title: "First".into(),
            body: "Document body".into(),
            ..DocInput::default()
        })
        .unwrap();
    assert_eq!(reader.writer_health(), None);
    assert!(stats_json(&reader).get("writer_health").is_none());

    // Transition 1: filling
    writer.set_writer_health(WriterHealthState::Filling, 1_700_000_000_100, 0, 0);
    let expected_filling = WriterHealth {
        state: WriterHealthState::Filling,
        heartbeat_ms: 1_700_000_000_100,
        last_sync_ms: 0,
        source_lsn: 0,
    };
    assert_eq!(writer.writer_health(), Some(expected_filling));
    assert_eq!(reader.writer_health(), Some(expected_filling));
    let filling_json = stats_json(&reader);
    assert_eq!(filling_json["writer_health"]["state"], "filling");
    assert_eq!(filling_json["writer_health"]["heartbeat_ms"], 1_700_000_000_100u64);
    assert_eq!(filling_json["writer_health"]["last_sync_ms"], 0);
    assert_eq!(filling_json["writer_health"]["source_lsn"], "0");

    // Transition 2: ready with sync timestamp and monotonic LSN > Number.MAX_SAFE_INTEGER (2^53 - 1)
    let large_lsn: u64 = 9_007_199_254_741_523;
    writer.set_writer_health(
        WriterHealthState::Ready,
        1_700_000_002_000,
        1_700_000_002_000,
        large_lsn,
    );
    let expected_ready = WriterHealth {
        state: WriterHealthState::Ready,
        heartbeat_ms: 1_700_000_002_000,
        last_sync_ms: 1_700_000_002_000,
        source_lsn: large_lsn,
    };
    assert_eq!(reader.writer_health(), Some(expected_ready));
    let ready_json = stats_json(&reader);
    assert_eq!(ready_json["writer_health"]["state"], "ready");
    assert_eq!(ready_json["writer_health"]["heartbeat_ms"], 1_700_000_002_000u64);
    assert_eq!(ready_json["writer_health"]["last_sync_ms"], 1_700_000_002_000u64);
    assert_eq!(ready_json["writer_health"]["source_lsn"], "9007199254741523");

    // Subsequent writes, flushes, and compactions preserve writer health and keep live sync intact.
    writer
        .upsert_live(DocInput {
            id: 2,
            title: "Second".into(),
            body: "Live update".into(),
            ..DocInput::default()
        })
        .unwrap();
    writer.flush_l0(1).unwrap();
    assert_eq!(reader.stats().unwrap().1.documents, 2);
    assert_eq!(reader.writer_health(), Some(expected_ready));

    // Read-only handles ignore set_writer_health calls safely.
    reader.set_writer_health(WriterHealthState::Stale, 999, 999, 999);
    assert_eq!(reader.writer_health(), Some(expected_ready));

    // Transition 3: stale (preserving last_sync_ms and source_lsn)
    writer.set_writer_health(
        WriterHealthState::Stale,
        1_700_000_015_000,
        1_700_000_002_000,
        large_lsn,
    );
    let stale_json = stats_json(&reader);
    assert_eq!(stale_json["writer_health"]["state"], "stale");
    assert_eq!(stale_json["writer_health"]["heartbeat_ms"], 1_700_000_015_000u64);
    assert_eq!(stale_json["writer_health"]["last_sync_ms"], 1_700_000_002_000u64);
    assert_eq!(stale_json["writer_health"]["source_lsn"], "9007199254741523");

    // Reopening with an ordinary writer clears stale health so stats JSON omits writer_health again.
    drop(writer);
    let ordinary = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(ordinary.writer_health(), None);
    assert_eq!(reader.writer_health(), None);
    assert!(stats_json(&reader).get("writer_health").is_none());
    assert!(stats_json(&ordinary).get("writer_health").is_none());
}
