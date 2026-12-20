//! File inventories are a cross-check, never an estimate of cumulative I/O.
mod journal_probe;
use journal_probe::*;

#[test]
fn debug_disk_control() {
    fixed_pairs("disk-debug", &[8], 1, check_io);
}

#[test]
#[ignore = "release control only: not the five-pair acceptance run"]
fn reduced_disk_control() {
    require_release();
    fixed_pairs("disk-reduced", &[40], 1, check_io);
}

#[test]
#[ignore = "release matrix: requires journal operation counters"]
fn cold_resume_io_budgets() {
    require_release();
    fixed_pairs("disk", DEPTHS, 5, check_io);
}

fn check_io(depth: usize, pairs: &[Pair]) {
    for (a, b) in pairs {
        let totals = |s: &Sample| {
            let ops = s.telemetry["store_operations"].as_array().unwrap();
            assert!(!ops.is_empty());
            let sum = |field: &str| {
                ops.iter()
                    .map(|op| op[field].as_u64().unwrap())
                    .sum::<u64>()
            };
            let read = sum("manifest_read_bytes")
                + sum("snapshot_read_bytes")
                + sum("segment_read_bytes")
                + sum("object_read_bytes");
            let written = sum("manifest_written_bytes")
                + sum("snapshot_written_bytes")
                + sum("segment_written_bytes")
                + sum("object_written_bytes");
            println!("observed manifest+snapshot+log+object bytes: read={read} written={written}");
            (read, written)
        };
        let short = totals(a);
        let long = totals(b);
        println!(
            "siblings={depth} subset growth: read={} written={}",
            long.0.saturating_sub(short.0),
            long.1.saturating_sub(short.1)
        );
        assert!(long.0 <= short.0 + 128 * 1024);
        assert!(long.1 <= short.1 + 128 * 1024);
        let zero = measured(a);
        let retained = measured(b);
        assert_eq!(retained.records_written, zero.records_written);
        assert!(
            retained.payload_read_bytes + retained.metadata_read_bytes
                <= zero.payload_read_bytes + zero.metadata_read_bytes + 128 * 1024
        );
        assert!(
            retained
                .metadata_read_bytes
                .saturating_sub(zero.metadata_read_bytes)
                <= 128 * 1024
        );
        assert!(
            retained
                .total_written_bytes
                .saturating_sub(zero.total_written_bytes)
                <= 128 * 1024
        );
    }
}

// These counters cover every frame read, including recovery and rereads.
// Check the actual encoded A/N budgets independently in the paired fixture.
#[derive(serde::Deserialize)]
struct TurnIo {
    metadata_read_bytes: u64,
    payload_read_bytes: u64,
    total_written_bytes: u64,
    records_written: u64,
    rotations: u64,
    tail_repairs: u64,
}

fn measured(s: &Sample) -> TurnIo {
    let event = s.events.last().unwrap();
    let io: TurnIo = serde_json::from_value(event["journal_io"].clone())
        .expect("missing or incomplete profile_complete.journal_io");
    assert_eq!(io.rotations, 0);
    assert_eq!(io.tail_repairs, 0);
    assert!(io.payload_read_bytes > 0 && io.metadata_read_bytes > 0 && io.records_written > 0);
    io
}
