//! File inventories are a cross-check, never an estimate of cumulative I/O.
mod journal_probe;
use journal_probe::*;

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
    fixed_pairs("disk", &[40, 80, 161, 640], 5, check_io);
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
        let zero = measured(a);
        let retained = measured(b);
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

// Required producer contract for complete turns. The artifact counters on
// format 12 cannot distinguish selected bytes from unrelated payloads. Never
// default an absent observation to zero or treat an inventory as a read.
#[derive(serde::Deserialize)]
struct TurnIo {
    inactive_payload_read_bytes: u64,
    retired_opens: u64,
    retired_enumerations: u64,
    unchanged_payload_copy_bytes: u64,
    whole_state_clones: u64,
    metadata_read_bytes: u64,
    selected_payload_read_bytes: u64,
    total_written_bytes: u64,
    encoded_selected_bytes_per_post: [u64; 2],
    encoded_new_payload_bytes: u64,
    rotations: u64,
}

fn measured(s: &Sample) -> TurnIo {
    let event = s.events.last().unwrap();
    let io: TurnIo = serde_json::from_value(event["journal_io"].clone())
        .expect("missing profile_complete.journal_io: require lineage, clone and A/N counters");
    assert_eq!(io.inactive_payload_read_bytes, 0);
    assert_eq!(io.retired_opens, 0);
    assert_eq!(io.retired_enumerations, 0);
    assert_eq!(io.unchanged_payload_copy_bytes, 0);
    assert_eq!(io.whole_state_clones, 0);
    if io.rotations == 0 {
        let selected = io
            .encoded_selected_bytes_per_post
            .iter()
            .map(|v| u128::from(*v))
            .sum::<u128>();
        let new = u128::from(io.encoded_new_payload_bytes);
        assert!(selected > 0 && new > 0);
        assert!(u128::from(io.selected_payload_read_bytes) <= 3 * selected + 64 * 1024);
        assert!(u128::from(io.total_written_bytes) <= 3 * new + 256 * 1024);
    }
    io
}
