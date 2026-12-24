//! The bookkeeping alone. `tests::raw_dpc_session_integration::cost_shadow`
//! drives the dispatch path with the shadow on and off.

use super::*;

const FIELD: u64 = 1_567_042;

/// Work that costs exactly `clocks` RDP clocks: that many command words.
fn work(clocks: u64) -> TaskWork {
    TaskWork(RdpWork {
        command_words: clocks,
        ..RdpWork::default()
    })
}

fn live(estimate: u64, floor: u64) -> LiveDeadline {
    let cap = FIELD.max(floor);
    LiveDeadline {
        estimate,
        floor,
        cap,
        charge: estimate.clamp(floor, cap),
        field: Some(FIELD),
    }
}

fn join_at_deadline(nanos: u64) {
    joined(
        crate::RenderBatchJoinCause::RdpDeadline,
        Duration::from_nanos(nanos),
    );
}

/// The rows as maps from column name, and the summary lines as another map.
type Fields = std::collections::HashMap<String, String>;
pub(crate) fn parse(text: &str) -> (Vec<Fields>, Fields) {
    let (summary, rows): (Vec<_>, Vec<_>) = text.lines().partition(|line| line.starts_with('#'));
    let rows = rows
        .into_iter()
        .map(|line| {
            let values: Vec<_> = line.split('\t').collect();
            let names: Vec<_> = COLUMNS.split('\t').collect();
            assert_eq!(values.len(), names.len(), "{line}");
            names
                .into_iter()
                .zip(values)
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect()
        })
        .collect();
    let summary = summary
        .into_iter()
        .map(|line| {
            let (_, pair) = line.rsplit_once(' ').unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            (name.to_owned(), value.to_owned())
        })
        .collect();
    (rows, summary)
}

fn column(rows: &[Fields], name: &str) -> Vec<String> {
    rows.iter().map(|row| row[name].clone()).collect()
}

#[test]
fn a_run_without_the_knob_is_off_and_every_call_is_inert() {
    assert!(!armed());
    assert!(TaskWork::begin().is_none());
    join_at_deadline(1);
    end_session();
    assert!(!armed());
}

#[test]
fn a_row_puts_the_live_charge_beside_the_proposed_one() {
    let kept = arm_in_memory();
    // 1,000 RDP clocks are 1,500 CPU cycles.
    work(1_000).hand_off(10, live(9_000, 401));
    join_at_deadline(77);
    // The RSP takes longer than the drawing.
    work(1_000).hand_off(1_000_000, live(9_000, 2_001));
    join_at_deadline(88);
    // Both costs pass the field, which caps both charges.
    work(2_000_000).hand_off(2_000_000, live(4_000_000, 401));
    joined(
        crate::RenderBatchJoinCause::LaterGraphics,
        Duration::from_nanos(99),
    );
    end_session();
    let (rows, summary) = parse(&kept.borrow());
    let field = FIELD.to_string();
    assert_eq!(column(&rows, "source"), ["rsp"; 3]);
    assert_eq!(column(&rows, "task"), ["0", "1", "2"]);
    assert_eq!(column(&rows, "live_charge"), ["9000", "9000", &field]);
    assert_eq!(column(&rows, "work"), ["1500", "1500", "3000000"]);
    assert_eq!(column(&rows, "step1_charge"), ["1500", "2001", &field]);
    assert_eq!(column(&rows, "queue_wait"), ["0"; 3]);
    assert_eq!(
        column(&rows, "join"),
        ["RdpDeadline", "RdpDeadline", "LaterGraphics"]
    );
    assert_eq!(column(&rows, "host_wait_ns"), ["77", "88", "99"]);
    for (name, value) in [
        ("tasks_rsp", 3),
        ("tasks_with_field", 3),
        ("live_estimate_over_field", 1),
        ("work_over_field", 1),
        ("live_rsp_bound", 0),
        ("work_rsp_bound", 1),
        ("would_queue", 0),
        ("live_charge", 18_000 + FIELD),
        ("step1_charge", 3_501 + FIELD),
        ("joins", 3),
        ("joins_before_deadline", 1),
        ("unjoined", 0),
        ("host_wait_ns", 77 + 88 + 99),
        ("longest_host_wait_ns", 99),
        ("half_clocks_command_words", 2 * 2_002_000),
    ] {
        assert_eq!(summary[name], value.to_string(), "{name}");
    }
    assert_eq!(summary["percent_command_words"], "100.00");
}

#[test]
fn a_cost_equal_to_its_limit_is_neither_over_nor_rsp_bound() {
    let kept = arm_in_memory();
    let exact = LiveDeadline {
        field: Some(1_500),
        ..live(1_500, 1_500)
    };
    work(1_000).hand_off(0, exact);
    join_at_deadline(0);
    end_session();
    let (_, summary) = parse(&kept.borrow());
    for name in [
        "live_estimate_over_field",
        "work_over_field",
        "live_rsp_bound",
        "work_rsp_bound",
    ] {
        assert_eq!(summary[name], "0", "{name}");
    }
}

#[test]
fn tasks_queue_behind_the_whole_work_of_earlier_ones() {
    let kept = arm_in_memory();
    // Drawn from 0 to 3,000,000, past its field.
    work(2_000_000).hand_off(0, live(1, 1));
    join_at_deadline(0);
    // Waits 1,000,000, then draws for 1,500: free at 3,001,500.
    work(1_000).hand_off(2_000_000, live(1, 1));
    join_at_deadline(0);
    // A CPU list waits too.
    work(1_000).finish(Source::Cpu, 3_001_400);
    // Free at 3,003,000, so a task then waits for nothing.
    work(1_000).finish(Source::RspSync, 3_003_000);
    end_session();
    let (rows, summary) = parse(&kept.borrow());
    assert_eq!(column(&rows, "queue_wait"), ["0", "1000000", "100", "0"]);
    assert_eq!(column(&rows, "source"), ["rsp", "rsp", "cpu", "rsp_sync"]);
    assert_eq!(column(&rows, "live_charge")[2..], ["-", "-"]);
    assert_eq!(summary["would_queue"], "2");
    assert_eq!(summary["longest_queue_wait"], "1000000");
    assert_eq!(
        (&*summary["tasks_cpu"], &*summary["tasks_rsp_sync"]),
        ("1", "1")
    );
    assert_eq!(summary["tasks_with_field"], "2");
}

#[test]
fn a_slow_rsp_holds_the_queue_until_it_is_done() {
    let kept = arm_in_memory();
    work(1_000).hand_off(0, live(1, 5_000));
    join_at_deadline(0);
    work(1_000).hand_off(4_000, live(1, 1));
    join_at_deadline(0);
    let (rows, _) = parse(&kept.borrow());
    assert_eq!(column(&rows, "queue_wait"), ["0", "1000"]);
}

#[test]
fn a_session_ends_with_its_own_summary_and_leaves_nothing_behind() {
    let kept = arm_in_memory();
    let mut first = TaskWork::begin().unwrap();
    // One cycle, a scissor and one strip of 80 pixels.
    let modes = [0x2f00_0000, 0, 0x2d00_0000, 1280 << 12 | 960];
    let rectangle = [0x3600_0000 | 40 << 12 | 32, 0];
    first.count(&modes);
    first.count(&rectangle);
    first.hand_off(0, live(1, 1));
    end_session();
    let mut second = TaskWork::begin().unwrap();
    second.count(&rectangle);
    second.finish(Source::Cpu, 0);
    end_session();
    // A session without a task writes nothing.
    end_session();
    let text = kept.borrow();
    let (rows, _) = parse(&text);
    assert_eq!(column(&rows, "one_cycle_pixels"), ["80", "0"]);
    assert_eq!(column(&rows, "unsized_commands"), ["0", "1"]);
    assert_eq!(column(&rows, "join"), ["-", "-"]);
    assert_eq!(column(&rows, "task"), ["0", "0"]);
    assert_ne!(rows[0]["session"], rows[1]["session"]);
    assert_eq!(column(&rows, "queue_wait"), ["0", "0"]);
    let tasks: Vec<_> = text
        .lines()
        .filter(|line| line.contains(" tasks_rsp="))
        .collect();
    assert_eq!(tasks.len(), 2);
    assert!(tasks[0].ends_with("=1") && tasks[1].ends_with("=0"));
    let unjoined: Vec<_> = text
        .lines()
        .filter(|line| line.contains(" unjoined="))
        .collect();
    assert!(unjoined[0].ends_with("=1") && unjoined[1].ends_with("=0"));
}

#[test]
fn a_task_whose_commands_never_reached_the_rdp_has_no_row() {
    let kept = arm_in_memory();
    TaskWork::begin().unwrap().finish(Source::RspSync, 0);
    end_session();
    assert_eq!(*kept.borrow(), "");
}

#[cfg(feature = "recomp-rs")]
#[test]
fn a_loaded_state_forgets_the_drawing_state_and_the_queue() {
    let kept = arm_in_memory();
    let mut task = TaskWork::begin().unwrap();
    task.count(&[0x2f00_0000, 0, 0x2d00_0000, 1280 << 12 | 960]);
    task.hand_off(5_000_000, live(1, 1));
    join_at_deadline(0);
    save_state_loaded();
    let mut task = TaskWork::begin().unwrap();
    task.count(&[0x3600_0000 | 40 << 12 | 32, 0]);
    task.finish(Source::Cpu, 0);
    let (rows, _) = parse(&kept.borrow());
    assert_eq!(column(&rows, "queue_wait"), ["0", "0"]);
    assert_eq!(column(&rows, "unsized_commands"), ["0", "1"]);
}
