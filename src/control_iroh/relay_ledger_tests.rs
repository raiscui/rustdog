//! relay 台账 (RAI-501): 关闭的 relay path 入账, 以及"边界之间迁移到 relay"被看见。

use super::{
    DaemonPathEvidence, PathClass, PathEventRecord, PathSampler, RelayLedger, RelayReading,
    ADMITTED_LANE_PATH_CAPABILITY,
};
use crate::bulk_path::PathCapability;

fn ledger() -> RelayLedger {
    RelayLedger::default()
}

#[test]
fn a_closed_relay_path_keeps_its_final_bytes_in_the_ledger() {
    // `PathList` 只保留未关闭的 path: 括号内部开了又关的那条, 两个快照里都不在。
    // 台账拿 `PathEvent::Closed` 交出的最终统计把这段字节补回来。
    let ledger = ledger();
    ledger.apply(PathEventRecord::Closed {
        key: "PathId(7)@relay:https://relay.example:443/".to_owned(),
        tx: 4096,
        rx: 512,
    });
    let (tx, rx, keys) = ledger.closed_totals();
    assert_eq!((tx, rx), (4096, 512));
    assert_eq!(keys.len(), 1);
    assert!(ledger.is_closed("PathId(7)@relay:https://relay.example:443/"));
    assert!(!ledger.is_closed("PathId(8)@relay:https://relay.example:443/"));
}

#[test]
fn migration_to_relay_is_sticky() {
    // 迁移之后再翻回直连不能复位: 迁移那一段时间里在途的字节已经无法归属, 复位等于
    // 把"曾经可能走过 relay"读成"一直直连"。
    let ledger = ledger();
    assert!(!ledger.migrated_to_relay());
    ledger.apply(PathEventRecord::SelectedRelay);
    assert!(ledger.migrated_to_relay());
    ledger.apply(PathEventRecord::Closed {
        key: "PathId(7)@relay:https://relay.example:443/".to_owned(),
        tx: 1,
        rx: 1,
    });
    assert!(ledger.migrated_to_relay());
}

#[test]
fn a_lagged_event_stream_stops_claiming_a_clean_ledger() {
    // 丢过事件就可能丢了一条关闭 path 的全部字节, 也可能丢了那次迁移。台账因此不再声称
    // 自己完整 —— `RelayReading::read` 见到它就返回 `None` (未采样), 不是"少算一点"。
    let ledger = ledger();
    assert!(!ledger.lagged());
    ledger.apply(PathEventRecord::Lagged);
    assert!(ledger.lagged());
}

#[test]
fn the_admitted_lane_still_declares_that_it_does_not_pin() {
    // 台账让"修改路径"变得**可见并会被拒**, 但它不是 pin: 迁移动机拦不住迁移瞬间在途的字节。
    // 这一格必须继续是 false —— 把它写成 true 就违反了 §3.5 的两条独立义务。
    let declared = super::ADMITTED_LANE_PATH_CAPABILITY;
    assert!(declared.path_aware);
    assert!(declared.bulk_path_checked_per_chunk);
    assert!(!declared.bulk_path_pin);
    // 迁移读数只影响结论的保守方向: 采样面读到 relay, 判定表按"曾直连后掉 relay"拒。
    let decision = crate::bulk_path::decide(declared, PathClass::Relay, true);
    assert_eq!(
        decision,
        crate::bulk_path::BulkDecision::Refused(crate::bulk_path::IROH_DIRECT_PATH_LOST)
    );
}

#[test]
fn a_ledger_reading_is_the_sum_of_open_and_closed_paths() {
    // 两半不重不漏: 已关闭的 path 不会重新出现在快照里, 快照里在的那条也还没入账。
    // 这里钉住纯算术部分 —— 快照读取需要真 `Connection`, 由 bulk 集成用例覆盖。
    let ledger = ledger();
    ledger.apply(PathEventRecord::Closed {
        key: "PathId(3)@relay:https://relay.example:443/".to_owned(),
        tx: 100,
        rx: 7,
    });
    let (tx, rx, keys) = ledger.closed_totals();
    assert_eq!((tx, rx, keys.len()), (100, 7, 1));
    // 未关闭 path 由 `Connection::paths()` 那一半提供, 相加即总数; 同一 `PathId` 只算一次。
    let open = RelayReading {
        tx: 40,
        rx: 2,
        relay_paths: vec!["PathId(4)@relay:https://relay.example:443/".to_owned()],
    };
    assert!(!keys.contains(&open.relay_paths[0]));
    assert_eq!(open.tx + tx, 140);
}

#[test]
fn capability_truth_table_keeps_the_three_cells_independent() {
    // 台账不改这一格: 能力仍是 `path_aware=true` / `pin=false` / `per_chunk=true`。
    let capability = PathCapability::PATH_AWARE_CHECKED_PER_CHUNK;
    assert!(capability.path_aware);
    assert!(!capability.bulk_path_pin);
    assert!(capability.bulk_path_checked_per_chunk);
}

#[test]
fn a_migration_seen_by_the_ledger_cannot_end_as_a_direct_report() {
    // 这就是工单里那条"静默改路后报告仍写 direct"的反例: 每个 chunk 边界都读到直连,
    // 边界之间数据路径被切到 relay。台账是唯一看得见这次迁移的东西 —— 终态快照因此
    // **必须**写 relay, 而不是保留最后一次 `direct` 读数。
    let sampler = PathSampler::script_with_relay(
        vec![PathClass::Direct],
        vec![Some(RelayReading::at(0, 0)), Some(RelayReading::at(0, 0))],
    )
    .migrated();
    let mut evidence = DaemonPathEvidence::new(ADMITTED_LANE_PATH_CAPABILITY);
    evidence.begin("t1", Some("a1"), "upload", &sampler);
    evidence.observe("t1", PathClass::Direct, &sampler);
    evidence.note_confirmed("t1", 1024, 1368);
    let snapshot = evidence
        .finalize("t1", &sampler, false)
        .expect("finalize must produce the daemon half");
    assert_eq!(snapshot["path_class"], "relay", "{snapshot}");
}
