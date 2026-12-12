use super::*;
use std::{cell::Cell, process::Command, rc::Rc};

const Q: RdramAddr = RdramAddr::from_offset(0x1000);
const ALT: RdramAddr = RdramAddr::from_offset(0x1100);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Unregistered,
    TimerOnly,
    Divisor,
    Shared,
    Alternate,
}

#[test]
fn retrace_fixture() {
    for case in [
        Case::Unregistered,
        Case::TimerOnly,
        Case::Divisor,
        Case::Shared,
        Case::Alternate,
    ] {
        let mut exec = Executor::new();
        exec.create_mesg_queue(Q, 1);
        exec.create_mesg_queue(ALT, 2);
        match case {
            Case::Unregistered | Case::TimerOnly => {}
            Case::Divisor => exec.vi_set_event(Q, 49, 2),
            Case::Shared => {
                exec.set_event_mesg(OS_EVENT_VI, Q, 49);
                exec.vi_set_event(Q, 49, 1);
            }
            Case::Alternate => {
                exec.set_timer(250, 0, ALT, 99, 8);
                exec.vi_set_event(ALT, 49, 1);
            }
        }
        if matches!(case, Case::TimerOnly | Case::Shared) {
            exec.set_timer(1000, 0, Q, 49, 8);
        }
        let returned = Rc::new(Cell::new(None));
        let guest = Rc::clone(&returned);
        exec.create_thread(7, 10, move |y, _| {
            y.suspend(Yield::PauseSelf);
            guest.set(Some(y.suspend(Yield::BlockOnRecv {
                mq_addr: Q,
                may_block: true,
            })));
        });
        exec.start_thread(7);
        assert!(exec.run_one_step());
        exec.advance_time(250);
        if case == Case::Alternate {
            assert!(matches!(
                exec.trace().last().unwrap().kind,
                TraceKind::QueueOp {
                    queue: ALT,
                    op: QueueOpKind::Send,
                    thread: 8
                }
            ));
        }
        assert!(exec.run_one_step());

        for cycle in [1000, 2000] {
            // HostKernel order from fn64-abi host.rs. The standalone ticker
            // in advance_time would run the equal-cycle timer first.
            exec.advance_clock_to(cycle);
            let before = exec.control_evidence_snapshot();
            let vi = exec.vi().evidence_snapshot();
            eprintln!(
                "{case:?} cycle={cycle} os={:?} manager={:?} phase={}/{}",
                exec.event_registration(OS_EVENT_VI),
                vi.retrace_target,
                vi.retrace_phase,
                vi.retrace_count
            );
            for q in &before.queues {
                eprintln!(
                    "  {:#x} messages={:?} waiters={:?}",
                    q.address.offset(),
                    q.queue.messages,
                    q.queue.blocked_receivers
                );
            }
            exec.deliver_vi_retrace();
            exec.commit_due_time_events();
            let edge = exec.control_evidence_snapshot();
            let after_vi = exec.vi().evidence_snapshot();
            eprintln!(
                "ready={:?} pending={:?} phase={} receive={:?}",
                edge.run_queue,
                edge.pending_resumes,
                after_vi.retrace_phase,
                returned.get()
            );
            let wake = match case {
                Case::TimerOnly | Case::Shared => cycle == 1000,
                Case::Divisor => cycle == 2000,
                Case::Unregistered | Case::Alternate => false,
            };
            assert_eq!(
                after_vi.retrace_phase,
                u32::from(case == Case::Divisor && cycle == 1000)
            );
            assert_eq!(exec.retrace_ticks_fired(), cycle / 1000);
            assert_eq!(
                edge.queues[0].queue.messages,
                if case == Case::Shared {
                    vec![49]
                } else {
                    vec![]
                }
            );
            if matches!(case, Case::Unregistered | Case::Alternate) {
                assert_eq!(edge.queues[0].queue.blocked_receivers[0].id, 7);
            }
            if case == Case::Alternate {
                assert_eq!(edge.queues[1].queue.messages, [99, 49]);
            }
            if wake {
                assert_eq!(returned.get(), None);
                assert_eq!(edge.run_queue, [7]);
                assert_eq!(
                    edge.pending_resumes,
                    [PendingResumeEvidenceSnapshot {
                        thread: 7,
                        resume: Resume::Delivered(49),
                    }]
                );
                assert!(exec.run_one_step());
                assert_eq!(returned.get(), Some(Resume::Delivered(49)));
                assert!(matches!(
                    exec.trace().last().unwrap().kind,
                    TraceKind::ThreadSwitch {
                        to: 7,
                        reason: SwitchReason::Woken,
                        ..
                    }
                ));
            } else {
                assert!(edge.run_queue.is_empty() && edge.pending_resumes.is_empty());
            }
            eprintln!("scheduled={wake} receive={:?}", returned.get());
            println!(
                "\nSTATE {case:?} {before:?} {vi:?} {edge:?} {after_vi:?} {:?} {:?} {:?} {} {}",
                exec.control_evidence_snapshot(),
                returned.get(),
                exec.trace(),
                exec.retrace_ticks_fired(),
                exec.resume_epoch()
            );
        }
    }
}

#[test]
fn retrace_delivery_replay() {
    // The diagnostic is cached at launch and trace sequence numbers are
    // process-global. Separate processes compare even the sequence numbers.
    let run = |enabled| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "executor::retrace_tests::retrace_fixture",
            "--nocapture",
        ])
        .env_remove("FN64_DEBUG_SEND")
        .env_remove("FN64_DEBUG_SEND_WORDS");
        if enabled {
            cmd.env("FN64_DEBUG_SEND", "1");
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let states: Vec<_> = stdout
            .lines()
            .filter(|l| l.starts_with("STATE "))
            .map(str::to_owned)
            .collect();
        assert_eq!(states.len(), 10);
        (states, stderr)
    };
    let (off, quiet) = run(false);
    let (on, log) = run(true);
    assert_eq!(off, on);
    assert!(!quiet.contains("[DEBUG deliver_or_enqueue]"));
    eprint!("{log}");
    let posts: Vec<_> = log
        .lines()
        .filter_map(|l| l.strip_prefix("[DEBUG deliver_or_enqueue] "))
        .collect();
    assert_eq!(
        posts,
        [
            "cycle=1000 source=Timer(8) queue_offset=0x1000 msg=0x31 outcome=Woke(7)",
            "cycle=2000 source=ViManager queue_offset=0x1000 msg=0x31 outcome=Woke(7)",
            "cycle=1000 source=OsEvent(7) queue_offset=0x1000 msg=0x31 outcome=Woke(7)",
            "cycle=1000 source=ViManager queue_offset=0x1000 msg=0x31 outcome=Enqueued",
            "cycle=1000 source=Timer(8) queue_offset=0x1000 msg=0x31 outcome=Full",
            "cycle=2000 source=OsEvent(7) queue_offset=0x1000 msg=0x31 outcome=Full",
            "cycle=2000 source=ViManager queue_offset=0x1000 msg=0x31 outcome=Full",
            "cycle=250 source=Timer(8) queue_offset=0x1100 msg=0x63 outcome=Enqueued",
            "cycle=1000 source=ViManager queue_offset=0x1100 msg=0x31 outcome=Enqueued",
            "cycle=2000 source=ViManager queue_offset=0x1100 msg=0x31 outcome=Full",
        ]
    );
}
