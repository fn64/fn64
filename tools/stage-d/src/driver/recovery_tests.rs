use super::*;

const OLD: &str = include_str!("../../policy/explore.toml");
const NEW: &str = include_str!("../../policy/explore-v4.toml");

fn live(f: u64) -> FieldObservation {
    FieldObservation {
        polled: true,
        frame_changed: true,
        lit_hash: Some(f),
        audible: true,
        si_total: (f % 60 == 59).then_some(f + 1),
        audio_nonzero_total: None,
        ai_buffers_total: None,
    }
}

fn live_with_audio(f: u64) -> FieldObservation {
    FieldObservation {
        audio_nonzero_total: Some((f + 1) * 100),
        ai_buffers_total: Some(f + 1),
        ..live(f)
    }
}

fn holds(policy: &str, obs: impl Fn(u64) -> FieldObservation) -> Vec<Hold> {
    let mut d = Driver::new(Policy::parse(policy).unwrap());
    let mut result = Vec::new();
    for f in 0..21_600 {
        let (_, started) = d.pad_for(f);
        result.extend(started);
        d.observe(f, obs(f));
    }
    assert!(result
        .windows(2)
        .all(|pair| pair[1].from_field >= pair[0].to_field + 12));
    result
}

fn interventions(holds: &[Hold]) -> Vec<(Reason, u16)> {
    holds
        .iter()
        .filter(|h| !matches!(h.reason, Reason::Waiting | Reason::Nudge | Reason::Wander))
        .map(|h| {
            assert_eq!((h.pad.stick_x, h.pad.stick_y), (0, 0));
            (h.reason, h.pad.buttons)
        })
        .collect()
}

#[test]
fn responding_or_unpolled_preserves_the_entire_schedule() {
    assert_eq!(holds(OLD, live), holds(NEW, live));
    let quiet = |f| FieldObservation {
        audible: false,
        frame_changed: f % 2 == 0,
        lit_hash: Some(f / 2),
        ..live(f)
    };
    assert_eq!(holds(OLD, quiet), holds(NEW, quiet));
    assert!(holds(NEW, |_| FieldObservation::default()).is_empty());
    let changed = |f| FieldObservation {
        audible: false,
        si_total: (f % 60 == 59).then_some(f + 1 + u64::from(f >= 1200)),
        ..live(f)
    };
    assert_eq!(holds(OLD, changed), holds(NEW, changed));
}

#[test]
fn silent_prompt_gets_one_clean_b_before_control_ends() {
    for animated in [false, true] {
        let prompt = |f| FieldObservation {
            audible: false,
            frame_changed: animated,
            lit_hash: Some(if animated { f } else { 0 }),
            ..live(f)
        };
        let new = holds(NEW, prompt);
        assert_eq!(new, holds(NEW, prompt));
        assert_eq!(interventions(&new), [(Reason::Prompt, 0x4000)]);
        let b = new.iter().find(|h| h.reason == Reason::Prompt).unwrap();
        assert!(b.to_field < 5400);
        assert!(holds(OLD, prompt)
            .iter()
            .all(|h| h.from_field >= 5400 || h.pad.buttons & 0x4000 == 0));
    }
}

#[test]
fn undelivered_holds_cannot_arm_recovery() {
    let obs = |f| FieldObservation {
        audible: false,
        polled: f % 60 == 0,
        ..live(f)
    };
    assert_eq!(holds(OLD, obs), holds(NEW, obs));
}

#[test]
fn cycling_menu_gets_one_exit_move_and_confirm_then_wander_resumes() {
    let menu = |f| live(f % 6);
    let new = holds(NEW, menu);
    assert_eq!(
        interventions(&new),
        [
            (Reason::MenuExit, 0x4000),
            (Reason::MenuExit, 0x800),
            (Reason::MenuExit, 0x8000)
        ]
    );
    assert!(new
        .iter()
        .any(|h| h.from_field > 18000 && h.reason == Reason::Wander));
    assert_eq!(new, holds(NEW, menu));
}

#[test]
fn selection_with_repeated_fades_gets_confirms() {
    let new = holds(NEW, |f| FieldObservation {
        lit_hash: (f % 180 >= 60).then_some(f % 6),
        ..live(f)
    });
    assert_eq!(interventions(&new), [(Reason::ConfirmSelection, 0x8000); 2]);
}

#[test]
fn only_a_delivered_start_followed_by_a_freeze_gets_resume() {
    let start = holds(OLD, live)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == 0x1000)
        .unwrap();
    let freeze = |f| {
        if (start.from_field + 15..start.from_field + 360).contains(&f) {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(1),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    assert_eq!(interventions(&holds(NEW, freeze)), [(Reason::Resume, 0x1000)]);
    let missed = |f| FieldObservation {
        polled: !(start.from_field..start.to_field).contains(&f),
        ..freeze(f)
    };
    assert_eq!(holds(OLD, missed), holds(NEW, missed));
}

#[test]
fn long_fade_waits_for_light_and_expires_on_a_permanent_blank() {
    for end in [5950, 21600] {
        let new = holds(NEW, |f| FieldObservation {
            lit_hash: (!(5500..end).contains(&f)).then_some(f),
            ..live(f)
        });
        assert!(new.iter().all(|h| !(5800..end.min(6100)).contains(&h.from_field)));
        if end == 5950 {
            assert_eq!(interventions(&new), [(Reason::Skip, 0x1000)]);
        } else {
            assert!(interventions(&new).is_empty());
            assert!(new.last().unwrap().from_field > 20000);
        }
    }
}

#[test]
fn only_two_close_poll_gaps_cause_a_bounded_rest() {
    let gaps = |f| FieldObservation {
        lit_hash: (!(5100..5250).contains(&f) && !(5370..5520).contains(&f)).then_some(f),
        polled: !(5100..5250).contains(&f) && !(5370..5520).contains(&f),
        ..live(f)
    };
    let new = holds(NEW, gaps);
    assert!(holds(OLD, gaps)
        .iter()
        .any(|h| (5520..5640).contains(&h.from_field)));
    assert!(!new.iter().any(|h| (5520..5640).contains(&h.from_field)));
    assert!(new.iter().any(|h| (5640..5700).contains(&h.from_field)));
    let single = |f| FieldObservation {
        lit_hash: (!(5100..5250).contains(&f) && !(5370..5520).contains(&f)).then_some(f),
        polled: !(5100..5250).contains(&f),
        ..live(f)
    };
    assert_eq!(holds(OLD, single), holds(NEW, single));
}

#[test]
fn reject_unbounded_or_empty_recovery_configuration() {
    for bad in [
        NEW.replace("check_every = 600", "check_every = 0"),
        NEW.replace("selection_taps = [\"A\", \"A\"]", "selection_taps = []"),
        NEW.replace("shoulder_taps = [\"R\", \"L\"]", "shoulder_taps = []"),
        NEW.replace("shoulder_loop_window = 1200", "shoulder_loop_window = 0"),
        NEW.replace("shoulder_loop_min_period = 120", "shoulder_loop_min_period = 901"),
        NEW.replace("early_start_from = 5100", "early_start_from = 5400"),
        NEW.replace("early_start_cutoff = 5400", "early_start_cutoff = 5340"),
        NEW.replace("audio_drop_silence = 90", "audio_drop_silence = 0"),
        NEW.replace("tap_spacing = 45", "tap_spacing = 1"),
    ] {
        assert!(Policy::parse(&bad).is_err(), "accepted invalid policy:\n{bad}");
    }
}

#[test]
fn exiting_to_motion_cancels_remaining_menu_taps() {
    let menu = |f| live(f % 6);
    let first = holds(NEW, menu)
        .into_iter()
        .find(|h| h.reason == Reason::MenuExit)
        .unwrap();
    let new = holds(NEW, |f| if f < first.from_field { menu(f) } else { live(f) });
    assert_eq!(interventions(&new), [(Reason::MenuExit, 0x4000)]);
}

#[test]
fn queued_taps_expire_if_polling_stops_during_the_release_gap() {
    let menu = |f| live(f % 6);
    let first = holds(NEW, menu)
        .into_iter()
        .find(|h| h.reason == Reason::MenuExit)
        .unwrap();
    let new = holds(NEW, |f| FieldObservation {
        polled: !(first.from_field - 30..first.from_field + 600).contains(&f),
        ..menu(f)
    });
    assert_eq!(interventions(&new), [(Reason::MenuExit, 0x4000)]);
}

#[test]
fn shoulder_recovery_taps_r_then_l_on_ignored_dialogue() {
    let r_btn = button_mask("R").unwrap();
    let l_btn = button_mask("L").unwrap();

    // Static dialogue ignored by A/B/START emits R then L once, then resumes wander.
    let static_dialogue = |f| {
        if f < 4500 {
            live(f)
        } else {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(42),
                ..live(f)
            }
        }
    };
    let full = holds(NEW, static_dialogue);
    assert_eq!(
        interventions(&full),
        [(Reason::Shoulder, r_btn), (Reason::Shoulder, l_btn)]
    );
    assert_eq!(full, holds(NEW, static_dialogue));

    // When R immediately advances the dialogue into moving frames, L is cancelled.
    let first_r = full
        .iter()
        .find(|h| h.reason == Reason::Shoulder)
        .unwrap()
        .from_field;
    let cancelled = holds(NEW, |f| {
        if f < first_r {
            static_dialogue(f)
        } else {
            live(f)
        }
    });
    assert_eq!(interventions(&cancelled), [(Reason::Shoulder, r_btn)]);

    // Long-period repeating animated dialogue loop also triggers R then L,
    // and cancels L if R causes frames to diverge from the loop.
    let loop_dialogue = |f| {
        if f < 5400 {
            live(f)
        } else {
            FieldObservation {
                lit_hash: Some(10_000 + (f % 512)),
                ..live(f)
            }
        }
    };
    let looped = holds(NEW, loop_dialogue);
    assert_eq!(
        interventions(&looped),
        [(Reason::Shoulder, r_btn), (Reason::Shoulder, l_btn)]
    );
    let loop_r = looped
        .iter()
        .find(|h| h.reason == Reason::Shoulder)
        .unwrap()
        .from_field;
    assert!(
        (6000..7200).contains(&loop_r),
        "loop shoulder tap should land inside late probe window, got {loop_r}"
    );
    let loop_cancelled = holds(NEW, |f| {
        if f < loop_r {
            loop_dialogue(f)
        } else {
            live(f + 100_000)
        }
    });
    assert_eq!(interventions(&loop_cancelled), [(Reason::Shoulder, r_btn)]);
}

#[test]
fn early_prompt_start_fires_before_d1_cutoff() {
    let start = button_mask("START").unwrap();

    // Moving intro settling onto a polled prompt at field 5,180 triggers START before 5,400.
    let settled = |f| {
        if f < 5180 {
            live(f)
        } else if f < 5400 {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(5180),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let new = holds(NEW, settled);
    assert_eq!(interventions(&new), [(Reason::EarlyStart, start)]);
    let tap = new.iter().find(|h| h.reason == Reason::EarlyStart).unwrap();
    assert!(tap.from_field >= 5180 && tap.to_field < 5400, "unexpected early START: {tap:?}");
    assert!(holds(OLD, settled)
        .iter()
        .all(|h| !(5180..5400).contains(&h.from_field) || h.pad.buttons != start));

    // Control trace that already responded earlier (or never settles there) is byte-identical.
    let earlier = |f| {
        if (4800..4920).contains(&f) {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(4800),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    assert_eq!(holds(OLD, earlier), holds(NEW, earlier));
    assert_eq!(holds(OLD, live), holds(NEW, live));

    // Animated prompt announced by an SI burst after steady cadence also fires START before 5,400.
    let si_burst = |f: u64| {
        let sec = (f + 1) / 60;
        let si_total = (f % 60 == 59).then(|| {
            let extra = if sec >= 85 { 124 } else { 0 };
            (f + 1) + extra
        });
        FieldObservation {
            si_total,
            ..live(f)
        }
    };
    let burst_holds = holds(NEW, si_burst);
    assert_eq!(interventions(&burst_holds), [(Reason::EarlyStart, start)]);
    let burst_tap = burst_holds.iter().find(|h| h.reason == Reason::EarlyStart).unwrap();
    assert!(burst_tap.to_field < 5400, "SI-burst early START missed D1 cutoff: {burst_tap:?}");
}

#[test]
fn audio_drop_after_wander_start_unpauses_once() {
    let start_btn = button_mask("START").unwrap();
    let wander_start = holds(OLD, live_with_audio)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
        .unwrap();

    // Wander START followed by 90 fields of zero PCM with active AI emits a single unpause START.
    let silence_from = wander_start.from_field + 1;
    let drop_after_start = |f: u64| {
        let audio_nonzero = if f < silence_from {
            (f + 1) * 100
        } else {
            silence_from * 100
        };
        FieldObservation {
            audio_nonzero_total: Some(audio_nonzero),
            ai_buffers_total: Some(f + 1),
            ..live(f)
        }
    };
    let unpaused = holds(NEW, drop_after_start);
    assert_eq!(interventions(&unpaused), [(Reason::AudioResume, start_btn)]);
    let resume = unpaused
        .iter()
        .find(|h| h.reason == Reason::AudioResume)
        .unwrap();
    assert!(
        resume.from_field >= silence_from + 89,
        "unpause fired before 90 silent fields: {resume:?}"
    );

    // Silence not preceded by START (well past the grace window) must not trigger.
    let late_silence = wander_start.from_field + 240;
    let non_start_silence = |f: u64| {
        let audio_nonzero = if f < late_silence {
            (f + 1) * 100
        } else if f < late_silence + 90 {
            late_silence * 100
        } else {
            late_silence * 100 + (f - late_silence - 89) * 100
        };
        FieldObservation {
            audio_nonzero_total: Some(audio_nonzero),
            ai_buffers_total: Some(f + 1),
            ..live(f)
        }
    };
    assert_eq!(holds(OLD, non_start_silence), holds(NEW, non_start_silence));

    // If AI buffers also stop alongside silence, do not mistake a stall for a pause.
    let ai_stopped = |f: u64| {
        let capped = f.min(silence_from.saturating_sub(1));
        FieldObservation {
            audio_nonzero_total: Some((capped + 1) * 100),
            ai_buffers_total: Some(capped + 1),
            ..live(f)
        }
    };
    assert_eq!(holds(OLD, ai_stopped), holds(NEW, ai_stopped));
}

#[test]
fn unpolled_guest_never_triggers_recovery() {
    assert!(holds(NEW, |_| FieldObservation::default()).is_empty());
    let unpolled_static = |f: u64| FieldObservation {
        polled: false,
        frame_changed: false,
        lit_hash: Some(42),
        audible: true,
        si_total: (f % 60 == 59).then_some(f + 1),
        audio_nonzero_total: Some(100),
        ai_buffers_total: Some(f + 1),
    };
    assert!(holds(NEW, unpolled_static).is_empty());
}

#[test]
fn audio_drop_excludes_pre_start_silence_and_cancels_when_pcm_returns() {
    let start_btn = button_mask("START").unwrap();

    // Production 60-field cadence: silence begins at 4680, START arrives at 4726,
    // and PCM returns at 4800 (only 73 post-START fields elapsed < 90).
    let pre_start_silence = |f: u64| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        let aud = 100 * (n.min(4680) + n.saturating_sub(4800));
        FieldObservation {
            audible: sample && aud > 0,
            audio_nonzero_total: sample.then_some(aud),
            ai_buffers_total: sample.then_some(n),
            ..live(f)
        }
    };
    assert_eq!(holds(OLD, pre_start_silence), holds(NEW, pre_start_silence));

    // Production 60-field cadence: genuine post-START silence (>= 90 fields after 4726)
    // still triggers a single AudioResume once silence persists through 4860.
    let genuine_bucketed_drop = |f: u64| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        let aud = 100 * n.min(4740);
        FieldObservation {
            audible: sample && aud > 0,
            audio_nonzero_total: sample.then_some(aud),
            ai_buffers_total: sample.then_some(n),
            ..live(f)
        }
    };
    assert_eq!(
        interventions(&holds(NEW, genuine_bucketed_drop)),
        [(Reason::AudioResume, start_btn)]
    );

    // If AudioResume queues while a wander hold is in flight, returning PCM before
    // dispatch must cancel the pending unpause START.
    let wander_start = holds(OLD, live)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
        .unwrap();
    let long_hold = holds(OLD, live)
        .into_iter()
        .find(|h| h.from_field >= wander_start.from_field + 90 && h.to_field - h.from_field >= 30)
        .unwrap();
    let silence_from = long_hold.from_field - 80;
    let resume_at = long_hold.from_field + 20;
    assert!(silence_from > wander_start.from_field);
    assert!(resume_at < long_hold.to_field);
    let recovered_before_dispatch = |f: u64| {
        let aud = if f < silence_from {
            (f + 1) * 100
        } else if f < resume_at {
            silence_from * 100
        } else {
            silence_from * 100 + (f - resume_at + 1) * 100
        };
        FieldObservation {
            audio_nonzero_total: Some(aud),
            ai_buffers_total: Some(f + 1),
            ..live(f)
        }
    };
    assert_eq!(
        holds(OLD, recovered_before_dispatch),
        holds(NEW, recovered_before_dispatch)
    );
}

#[test]
fn early_start_expires_instead_of_firing_past_d1_cutoff() {
    // Suppress polling on [4420, 4599), then freeze at hash 5294 from field 5295.
    // EarlyStart qualifies at 5340, but an in-flight wander hold + release gap
    // defers dispatch past 5400, so it must be discarded without breaking release spacing.
    let late_settle = |f: u64| {
        if (4420..4599).contains(&f) {
            FieldObservation {
                polled: false,
                ..live(f)
            }
        } else if f >= 5295 {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(5294),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let new = holds(NEW, late_settle);
    assert!(
        new.iter().all(|h| h.reason != Reason::EarlyStart),
        "EarlyStart must not fire past the 5400 cutoff: {:?}",
        interventions(&new)
    );
    assert_eq!(holds(OLD, late_settle), new);
}

#[test]
fn shoulder_cancels_l_on_returning_frames_outside_detection_window() {
    let r_btn = button_mask("R").unwrap();
    // Freeze hash 4499 from 4500 until R fires at 6064, then return to hashes
    // 4400..4444 that appeared before the 1200-field detection window.
    let frozen = |f: u64| {
        if f < 4500 {
            live(f)
        } else {
            FieldObservation {
                frame_changed: false,
                lit_hash: Some(4499),
                ..live(f)
            }
        }
    };
    let r_at = holds(NEW, frozen)
        .into_iter()
        .find(|h| h.reason == Reason::Shoulder)
        .unwrap()
        .from_field;
    assert_eq!(r_at, 6064);

    // 12 distinct returning frames (4400..4411) after R must cancel L.
    let returns_motion = |f: u64| {
        if f < r_at {
            frozen(f)
        } else {
            live(4400 + (f - r_at))
        }
    };
    assert_eq!(
        interventions(&holds(NEW, returns_motion)),
        [(Reason::Shoulder, r_btn)]
    );

    // Exactly 12 distinct returning frames cancels L; 11 distinct returning frames does not.
    let eleven_frames = |f: u64| {
        if f < r_at || f >= r_at + 11 {
            frozen(f)
        } else {
            live(4400 + (f - r_at))
        }
    };
    let twelve_frames = |f: u64| {
        if f < r_at || f >= r_at + 12 {
            frozen(f)
        } else {
            live(4400 + (f - r_at))
        }
    };
    assert_eq!(
        interventions(&holds(NEW, eleven_frames)),
        [(Reason::Shoulder, r_btn), (Reason::Shoulder, button_mask("L").unwrap())]
    );
    assert_eq!(
        interventions(&holds(NEW, twelve_frames)),
        [(Reason::Shoulder, r_btn)]
    );
}
