use super::*;

// Legacy explore-v3 baseline (the exact non-recovery prefix of explore-v4.toml)
// used to assert that explore-v4..v7 preserve the v3 schedule when no recovery fires.
const OLD: &str = r#"schema = "fn64.stage-d.policy.v1"
name = "explore-v3"
seed = 1
tap_fields = 6
release_fields = 12
poll_window_fields = 60
static_fields = 45
first_input_s = 3.0
menu_until_s = 75.0
nudge_initial_s = 2.0
nudge_backoff = 1.5
nudge_max_s = 8.0
menu_taps = [["START"], ["A"], ["A"], ["DDOWN"], ["A"]]

[wander]
hold_min_s = 0.5
hold_max_s = 2.5
stick_magnitude = 70
directions = 8
buttons = [[], ["A"], ["B"], ["A"], ["Z"], ["A", "B"]]
waiting_taps = [["A"], ["A"], ["START"], ["DDOWN"], ["A"]]
nudge_every_s = 2.5
nudge_taps = [["START"], ["DDOWN"], ["A"], ["DRIGHT"]]
"#;
const NEW: &str = include_str!("../../policy/explore-v4.toml");

fn live(f: u64) -> FieldObservation {
    FieldObservation {
        polled: true,
        frame_changed: true,
        lit_hash: Some(f),
        visual: None,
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
        visual: None,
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

const V5: &str = include_str!("../../policy/explore-v5.toml");

fn holds_until(policy: &str, fields: u64, obs: impl Fn(u64) -> FieldObservation) -> Vec<Hold> {
    let mut d = Driver::new(Policy::parse(policy).unwrap());
    let mut result = Vec::new();
    for f in 0..fields {
        let (_, started) = d.pad_for(f);
        result.extend(started);
        d.observe(f, obs(f));
    }
    assert!(result
        .windows(2)
        .all(|pair| pair[1].from_field >= pair[0].to_field + 12));
    result
}

#[test]
fn v3_and_v4_remain_byte_for_byte_identical() {
    assert_eq!(holds(OLD, live), holds(NEW, live));
    assert_eq!(holds(OLD, live_with_audio), holds(NEW, live_with_audio));
    let menu = |f| live(f % 6);
    assert_eq!(
        interventions(&holds(NEW, menu)),
        [
            (Reason::MenuExit, 0x4000),
            (Reason::MenuExit, 0x800),
            (Reason::MenuExit, 0x8000),
        ]
    );
    let start = holds(OLD, live)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == 0x1000)
        .unwrap();
    let paused = |f| {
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
    assert_eq!(interventions(&holds(NEW, paused)), [(Reason::Resume, 0x1000)]);
    let silence_from = start.from_field + 1;
    let audio_drop = |f: u64| {
        let aud = if f < silence_from {
            (f + 1) * 100
        } else {
            silence_from * 100
        };
        FieldObservation {
            audio_nonzero_total: Some(aud),
            ai_buffers_total: Some(f + 1),
            ..live(f)
        }
    };
    assert_eq!(
        interventions(&holds(NEW, audio_drop)),
        [(Reason::AudioResume, 0x1000)]
    );
}

#[test]
fn v5_policy_parses_and_rejects_invalid_v5_knobs() {
    Policy::parse(V5).unwrap();
    for bad in [
        V5.replace("max_interventions = 6", "max_interventions = 0"),
        V5.replace("cutscene_b_until = 6600", "cutscene_b_until = 6359"),
        V5.replace("pause_collapse_max_post = 16", "pause_collapse_max_post = 70"),
        V5.replace("relight_start_min_blank = 45", "relight_start_min_blank = 300"),
        V5.replace("menu_window = 900", "menu_window = 1801"),
        V5.replace("confirm_before_dpad = true", "confirm_before_dpad = false"),
        V5.replace("start_gap_min_fields = 90", "start_gap_min_fields = 0"),
    ] {
        assert!(Policy::parse(&bad).is_err(), "accepted invalid v5 policy:\n{bad}");
    }
}

#[test]
fn v5_holds_neutral_after_read_start_until_guest_polls_neutral() {
    let start_btn = button_mask("START").unwrap();
    let v4_live = holds_until(NEW, 6360, live);
    let v5_live = holds_until(V5, 6360, live);
    // On continuous 60 Hz polling, release_fields already gives 12 neutral polls,
    // so V5-1 does not shift any hold before cutscene_b_at.
    assert_eq!(v4_live, v5_live);

    let wander_start = v4_live
        .iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
        .unwrap();
    assert_eq!(wander_start.from_field, 4726);
    assert_eq!(wander_start.to_field, 4732);

    // Poll at 4726 and 4728 (guest reads START), then stop polling across [4729, 4757),
    // resuming at 4757. Driver must emit NEUTRAL through 4757 so 4757 reads neutral,
    // and start the next hold at 4758.
    let gap_obs = |f: u64| FieldObservation {
        polled: !((4729..4757).contains(&f) || f == 4727),
        ..live(f)
    };
    let mut d = Driver::new(Policy::parse(V5).unwrap());
    let mut pads = Vec::new();
    let mut started_holds = Vec::new();
    for f in 0..4800 {
        let (pad, started) = d.pad_for(f);
        pads.push(pad);
        started_holds.extend(started);
        d.observe(f, gap_obs(f));
    }
    for f in 4732..=4757 {
        assert_eq!(
            pads[f as usize],
            PadState::NEUTRAL,
            "expected neutral at field {f} before guest neutral poll"
        );
    }
    let next = started_holds
        .iter()
        .find(|h| h.from_field > wander_start.from_field)
        .unwrap();
    assert_eq!(next.from_field, 4758);

    // Contrast: v4 starts the next hold at 4744 (during the poll gap) so 4757 sees non-neutral.
    let mut d4 = Driver::new(Policy::parse(NEW).unwrap());
    let mut pad4_at_4757 = PadState::NEUTRAL;
    for f in 0..4758 {
        let (pad, _) = d4.pad_for(f);
        if f == 4757 {
            pad4_at_4757 = pad;
        }
        d4.observe(f, gap_obs(f));
    }
    assert_ne!(pad4_at_4757, PadState::NEUTRAL);
}

#[test]
fn v5_audio_resume_handles_30hz_and_brief_fade_then_suppresses_repeat_start() {
    let start_btn = button_mask("START").unwrap();
    let v5_no_cutscene = V5.replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    // 30 Hz polling; wander START around 4726 triggers a 53-field black fade and
    // zero-PCM silence (AI buffers keep flowing). After AudioResume fires (~4920),
    // audio stays active until field 9000, then goes silent from 9000 onward.
    let first_start = holds_until(&v5_no_cutscene, 5000, |f| FieldObservation {
        polled: f % 2 == 0,
        ..live_with_audio(f)
    })
    .into_iter()
    .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
    .unwrap();
    let fade_start = first_start.from_field + 6;
    let fade_end = fade_start + 53;
    let silence_from = first_start.from_field + 60;
    let audio_returns = 5040;
    let quiet_again = 9000;

    let scenario = |f: u64| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        let active_fields = n.min(silence_from)
            + n.saturating_sub(audio_returns)
                .min(quiet_again - audio_returns);
        FieldObservation {
            polled: f % 2 == 0,
            frame_changed: !(fade_start..fade_end).contains(&f),
            lit_hash: (!(fade_start..fade_end).contains(&f)).then_some(f),
            visual: None,
            audible: sample && active_fields > 0,
            si_total: sample.then_some(n),
            audio_nonzero_total: sample.then_some(active_fields * 100),
            ai_buffers_total: sample.then_some(n),
        }
    };
    let res = holds_until(&v5_no_cutscene, 11_000, scenario);
    let audio_resumes: Vec<&Hold> = res
        .iter()
        .filter(|h| h.reason == Reason::AudioResume)
        .collect();
    assert_eq!(audio_resumes.len(), 1, "expected 1 AudioResume, got {audio_resumes:?}");
    assert!(audio_resumes[0].from_field >= fade_end);

    // While audio + motion stay live in [audio_returns, quiet_again), periodic wander
    // START nudges must be suppressed.
    let suppressed_starts: Vec<&Hold> = res
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && (audio_returns..quiet_again).contains(&h.from_field)
        })
        .collect();
    assert!(
        suppressed_starts.is_empty(),
        "expected repeat wander STARTs to be suppressed while live, got {suppressed_starts:?}"
    );

    // After >= 180 fields of silence (>= 9180), suppression auto-releases and wander START resumes.
    let released_starts: Vec<&Hold> = res
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && h.from_field >= quiet_again + 180
        })
        .collect();
    assert!(
        !released_starts.is_empty(),
        "expected wander START to auto-release after 3s silence"
    );

    // Contrast: v4 cancels audio_drop_watch on 30 Hz / brief fade and never fires AudioResume.
    assert!(
        interventions(&holds_until(NEW, 11_000, scenario)).is_empty(),
        "v4 should remain unchanged on 30 Hz fade"
    );
}

#[test]
fn v5_motion_collapse_resumes_and_suppresses_harmful_start_only_after_confirmed_unpause() {
    let start_btn = button_mask("START").unwrap();
    let b_btn = button_mask("B").unwrap();
    let v5_no_cutscene = V5.replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    let first_start = holds_until(&v5_no_cutscene, 5000, live)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
        .unwrap();
    let pause_from = first_start.from_field + 10;

    // Case A: 14-frame animated pause overlay (12 <= 14 <= 16) that unpauses on START.
    // Using 14 overlay frames also proves pre_tap prevents false cancellation before unpause.
    let confirmed_obs = |f: u64| {
        if (pause_from..first_start.from_field + 225).contains(&f) {
            FieldObservation {
                lit_hash: Some(900_000 + (f % 14)),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let confirmed = holds_until(&v5_no_cutscene, 9000, confirmed_obs);
    assert_eq!(interventions(&confirmed), [(Reason::Resume, start_btn)]);
    // Subsequent wander START nudges are suppressed after confirmed unpause.
    let later_starts: Vec<&Hold> = confirmed
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && h.from_field > first_start.from_field + 300
        })
        .collect();
    assert!(
        later_starts.is_empty(),
        "expected wander START suppression after confirmed Resume, got {later_starts:?}"
    );

    // Case B: 14-frame overlay that ignores START AND B through the entire Resume sequence,
    // then resumes live motion later on its own. Must emit both START and B, and must NOT
    // latch suppression.
    let unconfirmed_obs = |f: u64| {
        if (pause_from..first_start.from_field + 400).contains(&f) {
            FieldObservation {
                lit_hash: Some(900_000 + (f % 14)),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let unconfirmed = holds_until(&v5_no_cutscene, 9000, unconfirmed_obs);
    assert_eq!(
        interventions(&unconfirmed),
        [(Reason::Resume, start_btn), (Reason::Resume, b_btn)]
    );
    let unconfirmed_later_starts: Vec<&Hold> = unconfirmed
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && h.from_field > first_start.from_field + 450
        })
        .collect();
    assert!(
        !unconfirmed_later_starts.is_empty(),
        "unconfirmed Resume must not latch wander START suppression"
    );
}

#[test]
fn v5_poll_gap_after_active_wander_start_suppresses_later_starts() {
    let start_btn = button_mask("START").unwrap();
    let v5_no_cutscene = V5.replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    // 30 Hz polling, active lit motion (pre_uniq = 180 >= 45), wander START followed 7 fields
    // later by a 141-field unpolled gap. Then live motion until 8500, then static freeze from
    // 8500 onward to verify waiting_taps START is never suppressed.
    let first_start = holds_until(&v5_no_cutscene, 5000, |f| FieldObservation {
        polled: f % 2 == 0,
        ..live(f)
    })
    .into_iter()
    .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
    .unwrap();
    let gap_start = first_start.from_field + 7;
    let gap_end = gap_start + 141;
    let freeze_at = 8500;

    let res = holds_until(&v5_no_cutscene, 10_000, |f| {
        if (gap_start..gap_end).contains(&f) {
            FieldObservation {
                polled: false,
                ..live(f)
            }
        } else if f >= freeze_at {
            FieldObservation {
                polled: f % 2 == 0,
                frame_changed: false,
                lit_hash: Some(777),
                ..live(f)
            }
        } else {
            FieldObservation {
                polled: f % 2 == 0,
                ..live(f)
            }
        }
    });

    let live_nudge_starts: Vec<&Hold> = res
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && (gap_end..freeze_at).contains(&h.from_field)
        })
        .collect();
    assert!(
        live_nudge_starts.is_empty(),
        "expected wander START nudges suppressed after 141f poll gap, got {live_nudge_starts:?}"
    );

    let waiting_starts: Vec<&Hold> = res
        .iter()
        .filter(|h| {
            h.reason == Reason::Waiting
                && h.pad.buttons == start_btn
                && h.from_field >= freeze_at
        })
        .collect();
    assert!(
        !waiting_starts.is_empty(),
        "waiting_taps START must never be suppressed on a static screen"
    );
}

#[test]
fn v5_default_first_withholds_dpad_on_fresh_screen_but_keeps_retry_modal_escape() {
    let a_btn = button_mask("A").unwrap();
    let ddown = button_mask("DDOWN").unwrap();
    let still_only = V5.replace(
        "confirm_before_dpad_animated = true",
        "confirm_before_dpad_animated = false",
    );

    // Static screen H1 gets START (@180), A (@225), A (@270) — then screen advances to H2 at 276.
    // Next tap is index 3 (DDOWN).
    // Case A: H2 is a new static screen -> both still_only and V5 withhold DDOWN and press A.
    let still_advance = |f: u64| FieldObservation {
        polled: true,
        frame_changed: f == 276,
        lit_hash: Some(if f < 276 { 100 } else { 200 }),
        ..live(f)
    };
    for (label, pol) in [("still_only", still_only.as_str()), ("v5", V5)] {
        let h = holds_until(pol, 400, still_advance);
        assert_eq!(h[2].pad.buttons, a_btn, "{label}: {h:?}");
        assert_eq!(h[3].pad.buttons, a_btn, "{label} should withhold DDOWN on fresh H2: {h:?}");
    }

    // Case B: H2 is a new animated menu -> V5 withholds DDOWN, still_only keeps DDOWN.
    let anim_advance = |f: u64| {
        if f < 276 {
            FieldObservation {
                polled: true,
                frame_changed: false,
                lit_hash: Some(100),
                ..live(f)
            }
        } else {
            FieldObservation {
                polled: true,
                frame_changed: true,
                lit_hash: Some(1000 + f),
                ..live(f)
            }
        }
    };
    let h_v5 = holds_until(V5, 500, anim_advance);
    let h_still = holds_until(&still_only, 500, anim_advance);
    assert_eq!(h_v5[3].pad.buttons, a_btn, "v5 should withhold DDOWN on animated new menu: {h_v5:?}");
    assert_eq!(h_still[3].pad.buttons, ddown, "still_only should keep DDOWN on animated menu: {h_still:?}");

    // Case C: Retry modal where A returns to the same H1 hash -> DDOWN must still fire!
    let retry_modal = |f: u64| FieldObservation {
        polled: true,
        frame_changed: false,
        lit_hash: Some(100),
        ..live(f)
    };
    let h_retry = holds_until(V5, 400, retry_modal);
    assert_eq!(h_retry[3].pad.buttons, ddown, "retry modal must keep DDOWN: {h_retry:?}");
}

#[test]
fn v5_menu_exit_repeats_and_escalates_to_alt_sequence() {
    let b_btn = button_mask("B").unwrap();
    let dup = button_mask("DUP").unwrap();
    let a_btn = button_mask("A").unwrap();
    let dleft = button_mask("DLEFT").unwrap();
    let start_btn = button_mask("START").unwrap();
    let v5_no_cutscene = V5.replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    // Persistent 6-frame menu on 30 Hz polling: fires primary sequence within 900f of wander,
    // then after cooldown escalates to the alt sequence.
    let menu_30hz = |f: u64| FieldObservation {
        polled: f % 2 == 0,
        ..live(f % 6)
    };
    let res = holds_until(&v5_no_cutscene, 7500, menu_30hz);
    let exits: Vec<&Hold> = res.iter().filter(|h| h.reason == Reason::MenuExit).collect();
    assert!(exits.len() >= 8, "expected at least 2 MenuExit rounds, got {exits:?}");
    assert!(
        exits[0].from_field <= 5400,
        "first MenuExit should fire within 900f of wander, got {}",
        exits[0].from_field
    );
    let buttons: Vec<u16> = exits.iter().take(8).map(|h| h.pad.buttons).collect();
    assert_eq!(
        buttons,
        [b_btn, b_btn, dup, a_btn, b_btn, b_btn, dleft, start_btn]
    );

    // Exiting into live motion right after the first B cancels the remaining 3 taps.
    let first_b = exits[0].from_field;
    let escaped = holds_until(&v5_no_cutscene, 7500, |f| {
        if f < first_b {
            menu_30hz(f)
        } else {
            FieldObservation {
                polled: f % 2 == 0,
                ..live(f)
            }
        }
    });
    assert_eq!(interventions(&escaped), [(Reason::MenuExit, b_btn)]);
}

#[test]
fn v5_retries_unread_menu_start_without_growing_backoff() {
    let start_btn = button_mask("START").unwrap();
    let a_btn = button_mask("A").unwrap();

    // First poll at 228 -> START starts at 229..235 with polled = false during 229..235,
    // then polling resumes at 240. Next menu tap must retry START (not advance to A).
    let obs = |f: u64| {
        let polled = f == 228 || f >= 240;
        FieldObservation {
            polled,
            ..live(f)
        }
    };
    let h_v5 = holds_until(V5, 700, obs);
    assert_eq!(h_v5[0].from_field, 229);
    assert_eq!(h_v5[0].pad.buttons, start_btn);
    assert_eq!(h_v5[1].pad.buttons, start_btn, "unread START must retry START: {h_v5:?}");
    assert_eq!(h_v5[1].from_field, 229 + 120);
    assert_eq!(h_v5[2].pad.buttons, a_btn);
    // Backoff must not have grown on the unread START: gap from h[1] to h[2] is still 180 (first growth),
    // same as after a single read first nudge.
    assert_eq!(h_v5[2].from_field - h_v5[1].from_field, 180);

    // Contrast: v4 advances menu_cursor to A on the unread START.
    let h_v4 = holds_until(NEW, 700, obs);
    assert_eq!(h_v4[0].pad.buttons, start_btn);
    assert_eq!(h_v4[1].pad.buttons, a_btn);
}

#[test]
fn v5_silent_post_fade_relight_fires_start_and_cutscene_b_fires_once_at_6360() {
    let start_btn = button_mask("START").unwrap();
    let b_btn = button_mask("B").unwrap();
    let v5_no_cutscene = V5.replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    // Case A: >= 3s silence + 64-field black fade [4780, 4844) + relight at 4844 ->
    // Reason::Skip (START) fires 30 fields after relight (~4875).
    let silent_relight = |f: u64| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        let blank = (4780..4844).contains(&f);
        let aud = 100 * n.min(4500);
        FieldObservation {
            polled: true,
            frame_changed: !blank,
            lit_hash: (!blank).then_some(f),
            visual: None,
            audible: sample && aud > 0,
            si_total: sample.then_some(n),
            audio_nonzero_total: sample.then_some(aud),
            ai_buffers_total: sample.then_some(n),
        }
    };
    let h_relight = holds_until(&v5_no_cutscene, 5200, silent_relight);
    let skips: Vec<&Hold> = h_relight.iter().filter(|h| h.reason == Reason::Skip).collect();
    assert_eq!(skips.len(), 1, "expected 1 relight Skip START, got {skips:?}");
    assert_eq!(skips[0].pad.buttons, start_btn);
    assert!(
        (4874..=4905).contains(&skips[0].from_field),
        "expected Skip ~30f after relight at 4844, got {:?}",
        skips[0]
    );

    // Case B: Audio wakes up at the 4860 boundary inside the [4845, 4875) settle ->
    // cancels Skip without firing.
    let audio_wakes = |f: u64| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        let blank = (4780..4844).contains(&f);
        // Silent from 4500..4850 (300f >= 180f at 4800), then audible at 4860 boundary.
        let aud = 100 * (n.min(4500) + n.saturating_sub(4850));
        FieldObservation {
            polled: true,
            frame_changed: !blank,
            lit_hash: (!blank).then_some(f),
            visual: None,
            audible: sample && aud > 0,
            si_total: sample.then_some(n),
            audio_nonzero_total: sample.then_some(aud),
            ai_buffers_total: sample.then_some(n),
        }
    };
    let h_cancelled = holds_until(&v5_no_cutscene, 5200, audio_wakes);
    assert!(
        h_cancelled.iter().all(|h| h.reason != Reason::Skip),
        "audio waking during relight settle must cancel Skip"
    );

    // Case C: Continuous lit motion through 6360 with zero prior clean B ->
    // [0, 6360) is bit-identical to v4, and exactly one CutsceneSkip (clean B) fires in [6360, 6600].
    let v4_full = holds_until(NEW, 7200, live);
    let v5_full = holds_until(V5, 7200, live);
    let v4_prefix: Vec<Hold> = v4_full.iter().copied().filter(|h| h.from_field < 6360).collect();
    let v5_prefix: Vec<Hold> = v5_full.iter().copied().filter(|h| h.from_field < 6360).collect();
    assert_eq!(v4_prefix, v5_prefix, "[0, 6360) prefix must be bit-identical to v4");
    let cutscenes: Vec<&Hold> = v5_full
        .iter()
        .filter(|h| h.reason == Reason::CutsceneSkip)
        .collect();
    assert_eq!(cutscenes.len(), 1, "expected 1 CutsceneSkip B, got {cutscenes:?}");
    assert_eq!(cutscenes[0].pad, PadState { buttons: b_btn, stick_x: 0, stick_y: 0 });
    assert!((6360..=6600).contains(&cutscenes[0].from_field));

    // If Prompt already delivered a clean B at 3600, CutsceneSkip must not fire again.
    let prompt_then_live = |f: u64| {
        if f < 4000 {
            FieldObservation {
                audible: false,
                frame_changed: false,
                lit_hash: Some(1),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let h_prompt = holds_until(V5, 7200, prompt_then_live);
    assert!(h_prompt.iter().any(|h| h.reason == Reason::Prompt && h.pad.buttons == b_btn));
    assert!(
        h_prompt.iter().all(|h| h.reason != Reason::CutsceneSkip),
        "CutsceneSkip must not fire when a clean B was already delivered"
    );
}

#[test]
fn v5_stale_since_tap_never_cancels_subsequent_interventions_or_falsely_latches() {
    let start_btn = button_mask("START").unwrap();
    let b_btn = button_mask("B").unwrap();

    // Part A: Unmodified explore-v5.toml on motion-collapse Case A.
    // Resume fires START and cancels B via since_tap.len() >= cancel_frames;
    // the later CutsceneSkip B in [6360, 6600] must still fire cleanly (not
    // self-cancel at index == 0 from stale since_tap).
    let first_start = holds_until(V5, 5000, live)
        .into_iter()
        .find(|h| h.from_field >= 4500 && h.pad.buttons == start_btn)
        .unwrap();
    let pause_from = first_start.from_field + 10;
    let confirmed_obs = |f: u64| {
        if (pause_from..first_start.from_field + 225).contains(&f) {
            FieldObservation {
                lit_hash: Some(900_000 + (f % 14)),
                ..live(f)
            }
        } else {
            live(f)
        }
    };
    let full = holds_until(V5, 7200, confirmed_obs);
    assert_eq!(
        interventions(&full),
        [(Reason::Resume, start_btn), (Reason::CutsceneSkip, b_btn)]
    );
    let cutscene = full.iter().find(|h| h.reason == Reason::CutsceneSkip).unwrap();
    assert_eq!(cutscene.pad, PadState { buttons: b_btn, stick_x: 0, stick_y: 0 });
    assert!((6360..=6600).contains(&cutscene.from_field));

    // Part B: A motion-cancelled first intervention (Resume cancelling B on unpause)
    // followed by a second unconfirmed Resume must fire both START and B cleanly
    // without being killed at index == 0 or falsely latching suppression when unconfirmed.
    // Use MenuExit (cancelled by motion after first B -> leaves >=12 frames in since_tap)
    // followed by a later unconfirmed Resume (14-frame overlay ignoring START and B).
    let v5_no_cutscene = V5
        .replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");
    let first_menu_b = holds_until(&v5_no_cutscene, 5500, |f| live(f % 6))
        .into_iter()
        .find(|h| h.reason == Reason::MenuExit)
        .unwrap()
        .from_field;
    // Escape to live motion right after MenuExit's first B so MenuExit cancels via since_tap >= 12.
    let after_escape = holds_until(&v5_no_cutscene, 8000, |f| {
        if f < first_menu_b {
            live(f % 6)
        } else {
            live(f)
        }
    });
    assert_eq!(interventions(&after_escape), [(Reason::MenuExit, b_btn)]);
    // Find the first wander START nudge after MenuExit cooldown + 180f of live motion.
    let later_start = after_escape
        .iter()
        .find(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && h.from_field >= first_menu_b + 600
        })
        .unwrap()
        .from_field;
    // Collapse into an unconfirmed 14-frame overlay after later_start that ignores both START and B,
    // then return to live motion later on its own.
    let second_res = holds_until(&v5_no_cutscene, 11_000, |f| {
        if f < first_menu_b {
            live(f % 6)
        } else if (later_start + 10..later_start + 420).contains(&f) {
            FieldObservation {
                lit_hash: Some(800_000 + (f % 14)),
                ..live(f)
            }
        } else {
            live(f)
        }
    });
    assert_eq!(
        interventions(&second_res),
        [
            (Reason::MenuExit, b_btn),
            (Reason::Resume, start_btn),
            (Reason::Resume, b_btn),
        ],
        "second intervention must fire both START and B cleanly after motion-cancelled MenuExit"
    );
    let post_unconfirmed_starts: Vec<&Hold> = second_res
        .iter()
        .filter(|h| {
            h.reason == Reason::Nudge
                && h.pad.buttons == start_btn
                && h.from_field > later_start + 500
        })
        .collect();
    assert!(
        !post_unconfirmed_starts.is_empty(),
        "unconfirmed second Resume must not falsely latch wander START suppression"
    );
}

const V6: &str = include_str!("../../policy/explore-v6.toml");

fn solid_visual(r: u8, g: u8, b: u8) -> visual::FrameVisualSummary {
    visual::FrameVisualSummary {
        tiles: [visual::TileRgb { r, g, b, sig: 0 }; visual::TILE_COUNT],
        ..Default::default()
    }
}

fn menu_row_visual(row: usize) -> visual::FrameVisualSummary {
    let mut v = solid_visual(30, 35, 50);
    let tile_row = row.min(visual::TILE_ROWS - 1);
    let idx = tile_row * visual::TILE_COLS + 4;
    v.tiles[idx] = visual::TileRgb {
        r: 40,
        g: 220,
        b: 40,
        sig: 0x55,
    };
    v
}

fn letterbox_visual(seed: u8) -> visual::FrameVisualSummary {
    let mut v = solid_visual(80u8.wrapping_add(seed), 110, 140);
    v.top_black_pct = 16;
    v.bot_black_pct = 16;
    v.mid_dark_pct = 5;
    v
}

fn dialogue_band_visual(seed: u8) -> visual::FrameVisualSummary {
    let mut v = solid_visual(90u8.wrapping_add(seed), 120, 80);
    for i in 40..48 {
        v.tiles[i] = visual::TileRgb {
            r: 25,
            g: 25,
            b: 30,
            sig: 0x11,
        };
    }
    v.bot_band_dark_pct = 55;
    v.bot_band_bright_pct = 18;
    v.mid_dark_pct = 10;
    v
}

fn run_interactive(
    policy: &str,
    fields: u64,
    mut step: impl FnMut(u64, PadState) -> FieldObservation,
) -> Vec<Hold> {
    let mut d = Driver::new(Policy::parse(policy).unwrap());
    let mut out = Vec::new();
    for f in 0..fields {
        let (pad, started) = d.pad_for(f);
        out.extend(started);
        d.observe(f, step(f, pad));
    }
    out
}

#[test]
fn v6_policy_parses_and_rejects_invalid_v6_knobs() {
    Policy::parse(V6).unwrap();
    for bad in [
        V6.replace("max_unread_confirm_retries = 2", "max_unread_confirm_retries = 0"),
        V6.replace("scene_cut_min_tiles = 32", "scene_cut_min_tiles = 49"),
        V6.replace("spatial_menu_min_static_tiles = 40", "spatial_menu_min_static_tiles = 49"),
        V6.replace("menu_vertical_sweep_max_steps = 12", "menu_vertical_sweep_max_steps = 0"),
        V6.replace("menu_sweep_tap_spacing = 24", "menu_sweep_tap_spacing = 12"),
        V6.replace("attract_followup_delay = 75", "attract_followup_delay = 0"),
        V6.replace("attract_followup_max = 3", "attract_followup_max = 0"),
        V6.replace("attract_scene_cut_min_tiles = 32", "attract_scene_cut_min_tiles = 0"),
        V6.replace("cutscene_letterbox_from = 4500", "cutscene_letterbox_from = 6600"),
    ] {
        assert!(Policy::parse(&bad).is_err(), "accepted invalid v6 policy:\n{bad}");
    }
}

#[test]
fn v6_m1_unread_menu_a_retry_and_post_cut_backoff_reset() {
    let start_btn = button_mask("START").unwrap();
    let a_btn = button_mask("A").unwrap();
    let ddown_btn = button_mask("DDOWN").unwrap();

    // Case A: Unread menu A retries up to 2 times without advancing cursor to DDOWN,
    // and caps at 2 retries so an unpolled slot never stalls forever.
    let v6_no_attract = V6.replace("attract_followup_enabled = true", "attract_followup_enabled = false");
    let mut start_seen = false;
    let mut a_attempts = 0u32;
    let holds = run_interactive(&v6_no_attract, 1800, |f, pad| {
        if pad.buttons == start_btn {
            start_seen = true;
        }
        // Make the first 2 A taps unread (0 polls during the 6f tap), then poll on the 3rd.
        let suppress_poll = start_seen && pad.buttons == a_btn && a_attempts < 2;
        if pad.buttons == a_btn && f > 0 && suppress_poll {
            // Count once when the 6f tap finishes.
        }
        FieldObservation {
            polled: !suppress_poll,
            visual: Some(solid_visual(40, 50, 60)),
            ..live(f)
        }
    });
    // Simpler deterministic check using exact field windows for unread A taps.
    let base_holds = holds_until(&v6_no_attract, 1500, |f| FieldObservation {
        visual: Some(solid_visual(40, 50, 60)),
        ..live(f)
    });
    let first_a = base_holds.iter().find(|h| h.pad.buttons == a_btn).unwrap();
    // Unread first A tap (0 polls during [first_a.from, first_a.to)), then polled after.
    let retried = holds_until(&v6_no_attract, 1500, |f| {
        let unread_window = (first_a.from_field..first_a.to_field).contains(&f);
        FieldObservation {
            polled: !unread_window,
            visual: Some(solid_visual(40, 50, 60)),
            ..live(f)
        }
    });
    let menu_btns: Vec<u16> = retried
        .iter()
        .take(5)
        .map(|h| h.pad.buttons)
        .collect();
    // START (read), A (unread -> retried!), A (read), A (read), DDOWN.
    assert_eq!(
        menu_btns,
        [start_btn, a_btn, a_btn, a_btn, ddown_btn],
        "unread A should retry without advancing cursor: {retried:?}"
    );
    // Cap at max_unread_confirm_retries = 2: if 3 consecutive A taps are all unread,
    // the 3rd advances the cursor rather than looping forever.
    let capped = run_interactive(&v6_no_attract, 3000, |f, pad| {
        let drop_a = f >= first_a.from_field && pad.buttons == a_btn;
        FieldObservation {
            polled: !drop_a,
            visual: Some(solid_visual(40, 50, 60)),
            ..live(f)
        }
    });
    // menu_taps has two consecutive A slots; each retries at most twice (3 tries each),
    // so tap #8 (after START + 3x A#1 + 3x A#2) advances to DDOWN instead of stalling forever.
    let capped_btns: Vec<u16> = capped.iter().take(8).map(|h| h.pad.buttons).collect();
    assert_eq!(
        capped_btns,
        [start_btn, a_btn, a_btn, a_btn, a_btn, a_btn, a_btn, ddown_btn],
        "unread confirm retry must cap at 2 per slot and reach DDOWN: {capped_btns:?}"
    );
    let _ = holds;
    let _ = &mut a_attempts;

    // Case B: After menu backoff grows, a major scene cut (>= 32/48 tiles)
    // after the 2nd A (right before DDOWN) resets nudge_interval back to 120f and
    // withholds DDOWN even on an animated post-cut menu!
    let scene_a = solid_visual(20, 20, 20);
    let scene_b = solid_visual(210, 190, 170);
    let mut cut_at: Option<u64> = None;
    let h_cut = run_interactive(&v6_no_attract, 3600, |f, pad| {
        // Trigger scene cut when the 3rd menu tap (second A at f=480, right before DDOWN) is read!
        if cut_at.is_none() && f > 350 && pad.buttons == a_btn {
            cut_at = Some(f + 15);
        }
        let in_b = cut_at.is_some_and(|c| f >= c);
        FieldObservation {
            visual: Some(if in_b { scene_b } else { scene_a }),
            ..live(f)
        }
    });
    let c = cut_at.expect("should have triggered scene cut");
    let after_cut: Vec<&Hold> = h_cut.iter().filter(|h| h.from_field > c).collect();
    assert!(
        after_cut.len() >= 2,
        "expected rapid nudges after post-cut backoff reset: {after_cut:?}"
    );
    // DDOWN was next in menu_taps right after the 2nd A, so post-cut confirm must
    // withhold DDOWN and fire A first on the animated post-cut menu!
    assert_eq!(
        after_cut[0].pad.buttons, a_btn,
        "post-cut animated menu must withhold DDOWN and confirm default first: {after_cut:?}"
    );
    let gap = after_cut[1].from_field - after_cut[0].from_field;
    assert!(
        gap <= 185,
        "nudge interval should have reset to 120f (growing to 180f), got gap={gap}"
    );
}

#[test]
fn v6_m2a_pulsing_menu_confirms_with_start_before_dright() {
    let start_btn = button_mask("START").unwrap();
    let a_btn = button_mask("A").unwrap();
    let dright_btn = button_mask("DRIGHT").unwrap();

    let v6_only_m2a = V6
        .replace("attract_followup_enabled = true", "attract_followup_enabled = false")
        .replace("spatial_menu_min_static_tiles = 40", "spatial_menu_min_static_tiles = 0")
        .replace("menu_b_noop_vertical_sweep = true", "menu_b_noop_vertical_sweep = false")
        .replace("cutscene_letterbox_min_fields = 180", "cutscene_letterbox_min_fields = 0");

    let intro_vis = solid_visual(20, 20, 40);
    let carousel_vis_a = solid_visual(180, 190, 200);
    let mut carousel_vis_b = carousel_vis_a;
    carousel_vis_b.tiles[20] = visual::TileRgb {
        r: 220,
        g: 220,
        b: 220,
        sig: 0xaa,
    };
    let mut entered_at: Option<u64> = None;

    let holds = run_interactive(&v6_only_m2a, 5400, |f, pad| {
        if entered_at.is_none() && f >= 4500 && pad.buttons == start_btn {
            entered_at = Some(f + 6);
        }
        if let Some(c) = entered_at {
            if f >= c {
                // 2-frame pulsing carousel every 5 fields; A does nothing.
                let phase = ((f - c) / 5) % 2;
                return FieldObservation {
                    polled: true,
                    frame_changed: (f - c) % 5 == 0,
                    lit_hash: Some(700_000 + phase),
                    visual: Some(if phase == 0 {
                        carousel_vis_a
                    } else {
                        carousel_vis_b
                    }),
                    audible: true,
                    si_total: (f % 60 == 59).then_some(f + 1),
                    audio_nonzero_total: None,
                    ai_buffers_total: None,
                };
            }
        }
        FieldObservation {
            visual: Some(intro_vis),
            ..live(f)
        }
    });
    let enter = entered_at.expect("wander START should have entered carousel");
    let post_nudges: Vec<&Hold> = holds
        .iter()
        .filter(|h| h.from_field > enter && h.reason == Reason::Nudge)
        .collect();
    // Sequence after START entry: DDOWN, A (no-op!), then DRIGHT replaced by START!
    assert!(
        post_nudges.iter().any(|h| h.pad.buttons == a_btn),
        "expected A nudge probe on carousel: {post_nudges:?}"
    );
    let a_pos = post_nudges.iter().position(|h| h.pad.buttons == a_btn).unwrap();
    let after_a = post_nudges[a_pos + 1];
    assert_eq!(
        after_a.pad.buttons, start_btn,
        "DRIGHT nudge after no-op A on pulsing carousel must be replaced with START, got {post_nudges:?}"
    );
    assert_ne!(after_a.pad.buttons, dright_btn);
}

#[test]
fn v6_m2b_spatial_menu_exit_and_m2c_b_noop_vertical_sweep() {
    let start_btn = button_mask("START").unwrap();
    let b_btn = button_mask("B").unwrap();
    let ddown_btn = button_mask("DDOWN").unwrap();
    let dup_btn = button_mask("DUP").unwrap();

    let v6_menu = V6
        .replace("attract_followup_enabled = true", "attract_followup_enabled = false")
        .replace("confirm_pulsing_menu_before_dpad = true", "confirm_pulsing_menu_before_dpad = false")
        .replace("cutscene_letterbox_min_fields = 180", "cutscene_letterbox_min_fields = 0");

    // Case A: Clamping 6-row static-backdrop menu (row 5 = Exit) with >24 unique hashes
    // (exceeding hash-only menu_max_frames = 24, so ONLY M2b SpatialMenuExit catches it!)
    // and B is a complete no-op -> M2c sweeps DDOWN to row 5, detects clamp, confirms START!
    let mut row: usize = 1;
    let mut exited = false;
    let mut prev_btn: u16 = 0;
    let mut slider_hash: u64 = 1;
    let game_vis = solid_visual(220, 140, 40);
    let holds_clamp = run_interactive(&v6_menu, 6200, |f, pad| {
        if f >= 4500 && !exited {
            let edge = pad.buttons & !prev_btn;
            if edge & ddown_btn != 0 && row < 5 {
                row += 1;
            } else if edge & dup_btn != 0 && row > 0 {
                row -= 1;
            } else if edge & start_btn != 0 && row == 5 {
                exited = true;
            }
            // Generate >40 unique hashes on the same static backdrop (47/48 static tiles!).
            if f % 20 == 0 {
                slider_hash += 1;
            }
        }
        prev_btn = pad.buttons;
        if f < 4500 || exited {
            FieldObservation {
                visual: Some(game_vis),
                ..live(f)
            }
        } else {
            FieldObservation {
                polled: true,
                frame_changed: f % 20 == 0,
                lit_hash: Some(500_000 + slider_hash * 10 + row as u64),
                visual: Some(menu_row_visual(row)),
                audible: true,
                si_total: (f % 60 == 59).then_some(f + 1),
                audio_nonzero_total: None,
                ai_buffers_total: None,
            }
        }
    });
    assert!(exited, "M2b+M2c must detect 47/48 static menu and exit via bottom START");
    let menu_exits: Vec<u16> = holds_clamp
        .iter()
        .filter(|h| h.reason == Reason::MenuExit)
        .map(|h| h.pad.buttons)
        .collect();
    assert_eq!(menu_exits[0], b_btn, "MenuExit must try B first: {menu_exits:?}");
    assert!(
        menu_exits.contains(&ddown_btn) && menu_exits.last() == Some(&start_btn),
        "B-noop must sweep DDOWN to clamp and confirm START: {menu_exits:?}"
    );

    // Case B: Wrapping 6-row static-backdrop menu (row 5 wraps to row 0 on DDOWN) ->
    // detects wrap on centroid jump, issues DUP back to row 5, confirms START!
    let mut row_w: usize = 2;
    let mut exited_w = false;
    let mut prev_btn_w: u16 = 0;
    let mut hash_w: u64 = 1;
    let holds_wrap = run_interactive(&v6_menu, 6200, |f, pad| {
        if f >= 4500 && !exited_w {
            let edge = pad.buttons & !prev_btn_w;
            if edge & ddown_btn != 0 {
                row_w = (row_w + 1) % 6;
            } else if edge & dup_btn != 0 {
                row_w = (row_w + 5) % 6;
            } else if edge & start_btn != 0 && row_w == 5 {
                exited_w = true;
            }
            if f % 20 == 0 {
                hash_w += 1;
            }
        }
        prev_btn_w = pad.buttons;
        if f < 4500 || exited_w {
            FieldObservation {
                visual: Some(game_vis),
                ..live(f)
            }
        } else {
            FieldObservation {
                polled: true,
                frame_changed: f % 20 == 0,
                lit_hash: Some(600_000 + hash_w * 10 + row_w as u64),
                visual: Some(menu_row_visual(row_w)),
                audible: true,
                si_total: (f % 60 == 59).then_some(f + 1),
                audio_nonzero_total: None,
                ai_buffers_total: None,
            }
        }
    });
    assert!(exited_w, "M2c must detect bottom->top wrap, step DUP back, and exit via START");
    let wrap_exits: Vec<u16> = holds_wrap
        .iter()
        .filter(|h| h.reason == Reason::MenuExit)
        .map(|h| h.pad.buttons)
        .collect();
    assert!(
        wrap_exits.contains(&dup_btn) && wrap_exits.last() == Some(&start_btn),
        "wrap-around sweep must step DUP back to bottom row and confirm START: {wrap_exits:?}"
    );
}

#[test]
fn v6_m3_attract_exit_followup_start_and_cancellation() {
    let start_btn = button_mask("START").unwrap();

    // Case A: Menu-phase START triggers a >=32/48 scene cut from attract story to Title Screen ->
    // M3 schedules one AttractFollowUp START ~75f after the cut settles.
    let attract_vis = solid_visual(20, 20, 30);
    let title_vis = solid_visual(210, 180, 140);
    let mut cut_field: Option<u64> = None;
    let holds = run_interactive(V6, 600, |f, pad| {
        if cut_field.is_none() && pad.buttons == start_btn {
            cut_field = Some(f + 10);
        }
        let in_title = cut_field.is_some_and(|c| f >= c);
        FieldObservation {
            visual: Some(if in_title { title_vis } else { attract_vis }),
            ..live_with_audio(f)
        }
    });
    let c = cut_field.expect("START should trigger cut");
    let followups: Vec<&Hold> = holds
        .iter()
        .filter(|h| h.reason == Reason::AttractFollowUp)
        .collect();
    assert_eq!(followups.len(), 1, "expected 1 AttractFollowUp START: {followups:?}");
    assert_eq!(followups[0].pad.buttons, start_btn);
    assert!(
        (c + 70..=c + 95).contains(&followups[0].from_field),
        "expected followup ~75f after cut {c}, got {:?}",
        followups[0]
    );

    // Case B: Second scene cut during the 75f settle cancels AttractFollowUp immediately.
    let play_vis = solid_visual(40, 200, 80);
    let mut cut2: Option<u64> = None;
    let holds_cancelled = run_interactive(V6, 600, |f, pad| {
        if cut2.is_none() && pad.buttons == start_btn {
            cut2 = Some(f + 10);
        }
        let vis = match cut2 {
            Some(c1) if f >= c1 + 25 => play_vis,
            Some(c1) if f >= c1 => title_vis,
            _ => attract_vis,
        };
        FieldObservation {
            visual: Some(vis),
            ..live_with_audio(f)
        }
    });
    assert!(
        holds_cancelled.iter().all(|h| h.reason != Reason::AttractFollowUp),
        "second scene cut during settle must cancel AttractFollowUp"
    );

    // Case C: Audio drop to zero when START fires cancels AttractFollowUp during settle.
    let mut cut3: Option<u64> = None;
    let holds_audio_cancel = run_interactive(V6, 600, |f, pad| {
        if cut3.is_none() && pad.buttons == start_btn {
            cut3 = Some(f + 10);
        }
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        // Audio freezes as soon as START fires (at c1 - 10), so the next 60f bucket sees aud_delta == 0.
        let frozen_aud = cut3.map_or(n, |c1| n.min(c1.saturating_sub(10)));
        FieldObservation {
            visual: Some(if cut3.is_some_and(|c1| f >= c1) {
                title_vis
            } else {
                attract_vis
            }),
            audible: sample && frozen_aud == n,
            audio_nonzero_total: sample.then_some(frozen_aud * 100),
            ai_buffers_total: sample.then_some(n),
            ..live(f)
        }
    });
    assert!(
        holds_audio_cancel.iter().all(|h| h.reason != Reason::AttractFollowUp),
        "audio drop during settle must cancel AttractFollowUp"
    );
}

#[test]
fn v6_m4_blank_tolerant_and_visual_gated_cutscene_skip() {
    let b_btn = button_mask("B").unwrap();
    let start_btn = button_mask("START").unwrap();
    let a_btn = button_mask("A").unwrap();

    // Case A: Sustained letterbox (>= 180f, tolerating a 40f camera-cut blank) triggers
    // early CutsceneSkip (B -> START -> A) around 4720, cancelling as soon as START clears letterbox!
    let mut cleared = false;
    let holds_lb = run_interactive(V6, 5200, |f, pad| {
        if f >= 4600 && pad.buttons == start_btn {
            cleared = true;
        }
        let blank = (4560..4600).contains(&f);
        let vis = if f < 4500 || cleared {
            solid_visual(90, 130, 70)
        } else {
            letterbox_visual((f % 20) as u8)
        };
        FieldObservation {
            frame_changed: !blank,
            lit_hash: (!blank).then_some(f),
            visual: (!blank).then_some(vis),
            ..live(f)
        }
    });
    let lb_skips: Vec<u16> = holds_lb
        .iter()
        .filter(|h| h.reason == Reason::CutsceneSkip)
        .map(|h| h.pad.buttons)
        .collect();
    assert_eq!(
        lb_skips,
        [b_btn, start_btn],
        "letterbox skip should fire B, then START, and cancel A once letterbox clears: {lb_skips:?}"
    );
    let first_lb = holds_lb.iter().find(|h| h.reason == Reason::CutsceneSkip).unwrap();
    assert!(
        (4680..4800).contains(&first_lb.from_field),
        "letterbox skip should tolerate 40f blank and fire early, got {:?}",
        first_lb
    );

    // Case B: Non-letterbox dialogue cutscene with a 55f camera-cut blank at 5915 (which broke v5!)
    // still triggers CutsceneSkip in [6360, 6600] under v6.
    let holds_dlg = holds_until(V6, 6700, |f| {
        let blank = (5915..5970).contains(&f);
        FieldObservation {
            frame_changed: !blank,
            lit_hash: (!blank).then_some(f),
            visual: (!blank).then_some(if f >= 5400 {
                dialogue_band_visual((f % 15) as u8)
            } else {
                solid_visual(90, 130, 70)
            }),
            ..live(f)
        }
    });
    let dlg_skips: Vec<u16> = holds_dlg
        .iter()
        .filter(|h| h.reason == Reason::CutsceneSkip)
        .map(|h| h.pad.buttons)
        .collect();
    assert_eq!(
        dlg_skips,
        [b_btn, start_btn, a_btn],
        "blank-tolerant dialogue cutscene must fire B, START, A in [6360, 6600]: {dlg_skips:?}"
    );

    // Case C: Normal gameplay with NO letterbox and NO dialogue band (including a bright static
    // gameplay floor/HUD with bot_dark=0%, bot_bright=95%) must NOT fire blind 6360 CutsceneSkip.
    let holds_play = holds_until(V6, 6800, |f| {
        let mut vis = solid_visual((f % 120) as u8 + 60, 120, 80);
        for i in 40..48 {
            vis.tiles[i] = visual::TileRgb { r: 210, g: 220, b: 200, sig: 0xff };
        }
        vis.bot_band_dark_pct = 0;
        vis.bot_band_bright_pct = 95;
        FieldObservation {
            visual: Some(vis),
            ..live(f)
        }
    });
    assert!(
        holds_play.iter().all(|h| h.reason != Reason::CutsceneSkip),
        "normal gameplay (including bright static floor/HUD) must not trigger visual-gated CutsceneSkip"
    );

    // Case D: When harmful_start_latched is set (via earlier wander START pause confirmed by Resume),
    // CutsceneSkip skips START and emits only B then A.
    let mut paused = false;
    let mut unpaused_at: Option<u64> = None;
    let mut pause_started: Option<u64> = None;
    let holds_latched = run_interactive(V6, 6200, |f, pad| {
        if pause_started.is_none() && f >= 4500 && pad.buttons == start_btn {
            pause_started = Some(f + 10);
        }
        if let Some(ps) = pause_started {
            if f == ps && unpaused_at.is_none() {
                paused = true;
            }
            if paused && f >= ps + 180 && pad.buttons == start_btn {
                paused = false;
                unpaused_at = Some(f + 1);
            }
        }
        let gameplay_vis = solid_visual(
            (f % 180) as u8 + 40,
            ((f * 3) % 180) as u8 + 40,
            ((f * 5) % 180) as u8 + 40,
        );
        if paused {
            FieldObservation {
                lit_hash: Some(900_000 + (f % 14)),
                visual: Some(solid_visual(90, 130, 70)),
                ..live(f)
            }
        } else if unpaused_at.is_some_and(|u| f >= u + 200) {
            FieldObservation {
                visual: Some(letterbox_visual((f % 20) as u8)),
                ..live(f)
            }
        } else {
            FieldObservation {
                visual: Some(gameplay_vis),
                ..live(f)
            }
        }
    });
    assert!(
        holds_latched.iter().any(|h| h.reason == Reason::Resume),
        "expected Resume to confirm pause and latch harmful_start_latched"
    );
    let latched_skips: Vec<u16> = holds_latched
        .iter()
        .filter(|h| h.reason == Reason::CutsceneSkip)
        .map(|h| h.pad.buttons)
        .collect();
    assert_eq!(
        latched_skips,
        [b_btn, a_btn],
        "harmful_start_latched must omit START from cutscene_skip_taps: {latched_skips:?}"
    );
}

#[test]
fn v4_and_v5_ignore_visual_observations_bit_for_bit() {
    let obs_without_visual = |f: u64| FieldObservation {
        visual: None,
        ..live_with_audio(f)
    };
    let obs_with_visual = |f: u64| {
        let vis = if f < 2000 {
            solid_visual(20, 20, 20)
        } else if f < 4500 {
            solid_visual(200, 180, 160)
        } else if f < 5500 {
            letterbox_visual((f % 10) as u8)
        } else {
            dialogue_band_visual((f % 10) as u8)
        };
        FieldObservation {
            visual: Some(vis),
            ..live_with_audio(f)
        }
    };
    for policy in [OLD, NEW, V5] {
        assert_eq!(
            holds_until(policy, 7200, obs_without_visual),
            holds_until(policy, 7200, obs_with_visual),
            "legacy policy must be 100% invariant to FieldObservation.visual"
        );
    }
}

#[test]
fn v5_cutscene_skip_at_field_6600_is_invariant_to_letterbox_visual() {
    let b_btn = button_mask("B").unwrap();
    // 20f blank [5680, 5700) (< relight_start_min_blank=45) resets unbroken_lit_fields so it
    // first reaches 900 on f=6599 (now=6600), right on v5's inclusive cutscene_b_until=6600
    // boundary. Unpolled lit window [6400, 6599) (gap_blank=0) ensures no Wander hold is in
    // flight at f=6600, so CutsceneSkip dispatches at exact field 6600.
    let make_obs = |with_letterbox: bool| {
        move |f: u64| {
            let lit = !(5680..5700).contains(&f);
            let polled = !(6400..6599).contains(&f);
            FieldObservation {
                polled,
                frame_changed: lit,
                lit_hash: lit.then_some(f),
                visual: (lit && with_letterbox).then(|| letterbox_visual((f % 16) as u8)),
                ..live(f)
            }
        }
    };
    let without_vis = holds_until(V5, 6700, make_obs(false));
    let with_vis = holds_until(V5, 6700, make_obs(true));
    assert_eq!(
        without_vis, with_vis,
        "v5 must be bit-identical at field 6600 even when obs.visual is Some(letterbox)"
    );
    let cutscenes: Vec<&Hold> = with_vis
        .iter()
        .filter(|h| h.reason == Reason::CutsceneSkip)
        .collect();
    assert_eq!(cutscenes.len(), 1, "expected CutsceneSkip at field 6600: {cutscenes:?}");
    assert_eq!(cutscenes[0].from_field, 6600);
    assert_eq!(cutscenes[0].pad.buttons, b_btn);
}

#[test]
fn v6_m3_queued_attract_followup_cancels_on_second_cut_or_audio_drop() {
    let start_btn = button_mask("START").unwrap();
    // Isolate M3 in wander phase so an in-flight Wander hold delays dispatch after fire_at.
    let v6_m3_only = V6
        .replace("confirm_pulsing_menu_before_dpad = true", "confirm_pulsing_menu_before_dpad = false")
        .replace("spatial_menu_min_static_tiles = 40", "spatial_menu_min_static_tiles = 0")
        .replace("menu_b_noop_vertical_sweep = true", "menu_b_noop_vertical_sweep = false")
        .replace("cutscene_letterbox_min_fields = 180", "cutscene_letterbox_min_fields = 0")
        .replace("cutscene_b_at = 6360", "cutscene_b_at = 0")
        .replace("cutscene_b_until = 6600", "cutscene_b_until = 0");

    let attract_vis = solid_visual(20, 20, 30);
    let title_vis = solid_visual(210, 180, 140);
    let play_vis = solid_visual(40, 200, 80);

    // Find the first wander START nudge and the subsequent Wander hold that spans fire_at.
    let base_wander = run_interactive(&v6_m3_only, 5000, |f, _pad| FieldObservation {
        visual: Some(attract_vis),
        ..live_with_audio(f)
    });
    let wander_start = base_wander
        .iter()
        .find(|h| h.from_field >= 4500 && h.reason == Reason::Nudge && h.pad.buttons == start_btn)
        .unwrap();
    // Pick a cut offset inside 4..=45 such that fire_at = cut_field + 75 lands inside a Wander hold
    // with at least 20 fields remaining before the hold finishes.
    let mut chosen_cut: Option<(u64, u64, u64)> = None;
    for offset in 6..=40u64 {
        let cut_f = wander_start.from_field + offset;
        let fire_at = cut_f + 1 + 75;
        if let Some(wh) = base_wander.iter().find(|h| {
            h.reason == Reason::Wander
                && h.from_field <= fire_at
                && h.to_field >= fire_at + 20
        }) {
            chosen_cut = Some((cut_f, fire_at, wh.to_field));
            break;
        }
    }
    let (cut_f, fire_at, hold_end) =
        chosen_cut.expect("expected a Wander hold spanning fire_at with >=20f queued delay");

    // Control: no cut or audio drop while queued -> AttractFollowUp dispatches after hold_end.
    let control = run_interactive(&v6_m3_only, hold_end + 120, |f, _| FieldObservation {
        visual: Some(if f >= cut_f { title_vis } else { attract_vis }),
        ..live_with_audio(f)
    });
    let ctrl_followups: Vec<&Hold> = control
        .iter()
        .filter(|h| h.reason == Reason::AttractFollowUp && h.from_field > cut_f)
        .collect();
    assert_eq!(ctrl_followups.len(), 1, "control must fire queued AttractFollowUp: {ctrl_followups:?}");
    assert!(
        ctrl_followups[0].from_field >= hold_end,
        "AttractFollowUp should have been delayed behind Wander hold ending at {hold_end}, got {:?}",
        ctrl_followups[0]
    );

    // Case A: Second scene cut occurs while AttractFollowUp is queued (between fire_at and hold_end)
    // -> must cancel cleanly before dispatch.
    let second_cut_at = fire_at + 5;
    let cancelled_cut = run_interactive(&v6_m3_only, hold_end + 120, |f, _| {
        let vis = if f >= second_cut_at {
            play_vis
        } else if f >= cut_f {
            title_vis
        } else {
            attract_vis
        };
        FieldObservation {
            visual: Some(vis),
            ..live_with_audio(f)
        }
    });
    assert!(
        cancelled_cut
            .iter()
            .all(|h| !(h.reason == Reason::AttractFollowUp && h.from_field > cut_f)),
        "second scene cut while queued must cancel AttractFollowUp: {:?}",
        cancelled_cut.iter().filter(|h| h.reason == Reason::AttractFollowUp).collect::<Vec<_>>()
    );

    // Case B: Audio drops to zero on a 60f sample boundary while AttractFollowUp is queued ->
    // must cancel cleanly before dispatch.
    let v6_long_wander = v6_m3_only
        .replace("hold_min_s = 0.5", "hold_min_s = 3.0")
        .replace("hold_max_s = 2.5", "hold_max_s = 4.0")
        .replace("nudge_every_s = 2.5", "nudge_every_s = 5.0");
    let base_long = run_interactive(&v6_long_wander, 5400, |f, _| FieldObservation {
        visual: Some(attract_vis),
        ..live_with_audio(f)
    });
    let ws2 = base_long
        .iter()
        .find(|h| h.from_field >= 4500 && h.reason == Reason::Nudge && h.pad.buttons == start_btn)
        .unwrap();
    let mut chosen_aud: Option<(u64, u64, u64, u64)> = None;
    for offset in 6..=40u64 {
        let cf = ws2.from_field + offset;
        let fa = cf + 1 + 75;
        if let Some(wh) = base_long.iter().find(|h| {
            h.reason == Reason::Wander && h.from_field <= fa && h.to_field >= fa + 65
        }) {
            // Find the first 60f audio sample boundary strictly after fa and before wh.to_field.
            let boundary = ((fa / 60) + 1) * 60;
            if boundary > fa && boundary + 5 < wh.to_field {
                chosen_aud = Some((cf, fa, boundary, wh.to_field));
                break;
            }
        }
    }
    let (cf2, _fa2, aud_boundary, hold_end2) =
        chosen_aud.expect("expected 60f audio boundary inside queued Wander hold");
    let prev_boundary = aud_boundary - 60;
    let cancelled_aud = run_interactive(&v6_long_wander, hold_end2 + 120, |f, _| {
        let n = f + 1;
        let sample = n.is_multiple_of(60);
        // Audio stays active through prev_boundary, then drops to zero before aud_boundary
        // so the aud_boundary sample (while AttractFollowUp is queued!) sees aud_delta == 0.
        let active_n = n.min(prev_boundary);
        FieldObservation {
            visual: Some(if f >= cf2 { title_vis } else { attract_vis }),
            audible: sample && active_n == n,
            audio_nonzero_total: sample.then_some(active_n * 100),
            ai_buffers_total: sample.then_some(n),
            ..live(f)
        }
    });
    assert!(
        cancelled_aud
            .iter()
            .all(|h| !(h.reason == Reason::AttractFollowUp && h.from_field > cf2)),
        "audio drop while queued must cancel AttractFollowUp: {:?}",
        cancelled_aud.iter().filter(|h| h.reason == Reason::AttractFollowUp).collect::<Vec<_>>()
    );
}

const V7: &str = include_str!("../../policy/explore-v7.toml");

#[test]
fn v7_policy_parses_and_rejects_invalid_v7_knobs() {
    Policy::parse(V7).unwrap();
    for bad in [
        V7.replace("scene_cut_max_span_fields = 6", "scene_cut_max_span_fields = 61"),
        V7.replace("max_blank_menu_skip_fields = 300", "max_blank_menu_skip_fields = 0"),
        V7.replace("semi_static_menu_min_tiles = 30", "semi_static_menu_min_tiles = 49"),
        V7.replace("semi_static_nudge_max_s = 2.0", "semi_static_nudge_max_s = 0.0"),
    ] {
        assert!(Policy::parse(&bad).is_err(), "accepted invalid v7 policy:\n{bad}");
    }
}

#[test]
fn v7_m1b_skip_blank_menu_taps_preserves_start_until_relight() {
    let start_btn = button_mask("START").unwrap();
    // Blank fade [170, 350) covers first_input_s=3.0 (180); v7 must hold START until the
    // screen relights at 350 plus blank_relight_settle_fields=15, rather than wasting
    // START on black frames and shifting menu_cursor away from START.
    let holds = holds_until(V7, 460, |f| {
        let lit = f < 170 || f >= 350;
        FieldObservation {
            polled: true,
            frame_changed: f == 170 || f == 350,
            lit_hash: lit.then_some(if f < 170 { 50 } else { 100 }),
            visual: lit.then(|| solid_visual(100, 120, 140)),
            ..Default::default()
        }
    });
    assert!(
        holds.iter().all(|h| h.from_field >= 365),
        "blank fade <300f must suppress menu taps until relight+settle: {holds:?}"
    );
    let first = holds.first().expect("expected START after relight");
    assert_eq!(first.pad.buttons, start_btn);

    // Safety cap: a sustained all-black screen (>= max_blank_menu_skip_fields=300) still
    // receives menu nudges once the blank cap expires.
    let long_blank_holds = holds_until(V7, 500, |_| FieldObservation {
        polled: true,
        frame_changed: false,
        lit_hash: None,
        visual: None,
        ..Default::default()
    });
    assert!(
        long_blank_holds
            .iter()
            .any(|h| h.from_field >= 300 && h.pad.buttons == start_btn),
        "blank screen >=300f must still receive START after cap: {long_blank_holds:?}"
    );
}

#[test]
fn v7_m1c_semi_static_menu_caps_nudge_backoff_while_full_motion_backs_off() {
    // Semi-static animated menu: 44/48 tiles stay static while a small animated prop/cursor
    // toggles frame hashes every field. Nudges must stay capped at <= 120f (2.0s).
    let semi_holds = holds_until(V7, 2200, |f| {
        let mut vis = solid_visual(40, 60, 110);
        vis.tiles[0].r = ((f * 7) % 200) as u8;
        vis.tiles[1].g = ((f * 11) % 200) as u8;
        FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f),
            visual: Some(vis),
            ..Default::default()
        }
    });
    let late_gaps: Vec<u64> = semi_holds
        .windows(2)
        .filter(|w| w[0].from_field >= 400)
        .map(|w| w[1].from_field - w[0].from_field)
        .collect();
    assert!(
        late_gaps.len() >= 10 && late_gaps.iter().all(|&g| g <= 126),
        "semi-static animated menu must cap nudge spacing near 120f: {late_gaps:?}"
    );

    // Smoothly panning full-motion scene: phase-shifted triangle channels keep L1(t, t+60)
    // strictly inside [24, 48] (> 18 semi-static threshold, < 72 scene-cut threshold) so
    // full-motion scenes retain full 480f exponential backoff.
    let tri = |p: u64| -> u8 {
        let m = p % 400;
        let v = if m < 200 { m } else { 400 - m };
        ((v * 20) / 200) as u8
    };
    let motion_holds = holds_until(V7, 2800, |f| {
        let r = 80 + tri(f) * 2;
        let g = 100 + tri(f + 133) * 2;
        let b = 120 + tri(f + 266) * 2;
        FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f),
            visual: Some(solid_visual(r, g, b)),
            ..Default::default()
        }
    });
    let max_motion_gap = motion_holds
        .windows(2)
        .map(|w| w[1].from_field - w[0].from_field)
        .max()
        .unwrap_or(0);
    assert!(
        max_motion_gap >= 450,
        "full-motion cutscene must retain full 480f nudge backoff, max_gap={max_motion_gap}"
    );
}

#[test]
fn v7_m3_attract_followup_cancels_on_intervening_tap_and_requires_fade_in_wander() {
    let start_btn = button_mask("START").unwrap();
    let attract_vis = solid_visual(20, 20, 30);
    let static_menu_vis = solid_visual(210, 180, 140);

    // Case A: START exits attract onto a static menu prompt; Waiting fires A ~45f later,
    // which must cancel the pending AttractFollowUp START rather than double-confirming.
    let mut cut_at: Option<u64> = None;
    let holds_intervening = run_interactive(V7, 600, |f, pad| {
        if cut_at.is_none() && pad.buttons == start_btn {
            cut_at = Some(f + 8);
        }
        let on_menu = cut_at.is_some_and(|c| f >= c);
        FieldObservation {
            polled: true,
            frame_changed: !on_menu || cut_at == Some(f),
            lit_hash: Some(if on_menu { 777 } else { f }),
            visual: Some(if on_menu { static_menu_vis } else { attract_vis }),
            ..live_with_audio(f)
        }
    });
    assert!(
        holds_intervening
            .iter()
            .all(|h| h.reason != Reason::AttractFollowUp),
        "intervening Waiting tap on static menu must cancel AttractFollowUp: {holds_intervening:?}"
    );

    // Case B: In wander phase, a raw non-fade camera cut (>= 32/48 tiles) after a wander
    // START nudge must NOT trigger AttractFollowUp when attract_followup_wander_requires_fade=true.
    let mut wander_cut: Option<u64> = None;
    let holds_wander_pan = run_interactive(V7, 5200, |f, pad| {
        if wander_cut.is_none() && f >= 4500 && pad.buttons == start_btn {
            wander_cut = Some(f + 10);
        }
        let vis = if wander_cut.is_some_and(|c| f >= c) {
            static_menu_vis
        } else {
            attract_vis
        };
        FieldObservation {
            visual: Some(vis),
            ..live_with_audio(f)
        }
    });
    assert!(
        holds_wander_pan
            .iter()
            .all(|h| !(h.reason == Reason::AttractFollowUp && h.from_field >= 4500)),
        "non-fade wander camera pan must not trigger AttractFollowUp"
    );

    // Case C: In wander phase, a 12-field fade after wander START DOES trigger AttractFollowUp.
    let mut wander_fade_start: Option<u64> = None;
    let holds_wander_fade = run_interactive(V7, 5200, |f, pad| {
        if wander_fade_start.is_none() && f >= 4500 && pad.buttons == start_btn {
            wander_fade_start = Some(f + 10);
        }
        let blank = wander_fade_start.is_some_and(|s| (s..s + 12).contains(&f));
        let vis = if wander_fade_start.is_some_and(|s| f >= s + 12) {
            static_menu_vis
        } else {
            attract_vis
        };
        FieldObservation {
            frame_changed: !blank,
            lit_hash: (!blank).then_some(f),
            visual: (!blank).then_some(vis),
            ..live_with_audio(f)
        }
    });
    assert!(
        holds_wander_fade
            .iter()
            .any(|h| h.reason == Reason::AttractFollowUp && h.from_field >= 4500),
        "fade-mediated wander attract exit must still trigger AttractFollowUp under v7"
    );
}

#[test]
fn v7_shoulder_periodic_dialogue_takes_priority_over_spatial_menu_while_v6_keeps_legacy_order() {
    let r_btn = button_mask("R").unwrap();
    let b_btn = button_mask("B").unwrap();
    // Long-period looping dialogue (period 300 > shoulder_loop_min_period=120, 300 distinct
    // hashes >= shoulder_loop_min_frames=250) on a static backdrop (>= 44/48 static tiles).
    let obs = |f: u64| {
        let mut vis = solid_visual(45, 50, 75);
        vis.tiles[3].r = ((f % 300) % 200) as u8;
        FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f % 300),
            visual: Some(vis),
            ..Default::default()
        }
    };
    // Under v7 (shoulder_before_spatial_menu = true), Shoulder (R/L) fires before spatial MenuExit.
    let v7_holds = holds_until(V7, 6700, obs);
    let v7_first = v7_holds
        .iter()
        .find(|h| matches!(h.reason, Reason::Shoulder | Reason::MenuExit))
        .expect("expected recovery intervention under v7");
    assert_eq!(
        v7_first.reason,
        Reason::Shoulder,
        "v7 periodic looping dialogue must trigger Shoulder before spatial MenuExit: {v7_first:?}"
    );
    assert_eq!(v7_first.pad.buttons, r_btn);

    // Under v6 (shoulder_before_spatial_menu = false), legacy spatial MenuExit priority is preserved.
    let v6_holds = holds_until(V6, 6700, obs);
    let v6_first = v6_holds
        .iter()
        .find(|h| matches!(h.reason, Reason::Shoulder | Reason::MenuExit))
        .expect("expected recovery intervention under v6");
    assert_eq!(
        v6_first.reason,
        Reason::MenuExit,
        "v6 must preserve legacy spatial MenuExit priority before Shoulder: {v6_first:?}"
    );
    assert_eq!(v6_first.pad.buttons, b_btn);
}

#[test]
fn v7_m1_scene_cut_max_span_rejects_smooth_3d_pan_and_detects_early_release_cut() {
    let a_btn = button_mask("A").unwrap();
    let ddown_btn = button_mask("DDOWN").unwrap();
    let v7_no_attract_no_semi = V7
        .replace("attract_followup_enabled = true", "attract_followup_enabled = false")
        .replace("semi_static_menu_min_tiles = 30", "semi_static_menu_min_tiles = 0");

    // Case A: Smooth 3D pan: 3 phase-shifted triangles drift by ~1.5 per field per channel
    // (L1 over 6f <= 27 < 72, L1 over 60f >= 40 > 18, while L1 over 90f >= 90 > 72).
    // With scene_cut_max_span_fields = 6, M1 must NOT mistake the smooth pan for a menu cut
    // (must NOT reset backoff or withhold DDOWN).
    let tri = |p: u64| -> u8 {
        let m = p % 400;
        let v = if m < 200 { m } else { 400 - m };
        ((v * 180) / 200) as u8
    };
    let smooth_holds = holds_until(V7, 2800, |f| {
        FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f),
            visual: Some(solid_visual(
                30 + tri(f),
                30 + tri(f + 133),
                30 + tri(f + 266),
            )),
            ..Default::default()
        }
    });
    assert!(
        smooth_holds.iter().any(|h| h.pad.buttons == ddown_btn),
        "smooth 3D pan must not falsely arm post_cut_confirm_armed and withhold DDOWN: {smooth_holds:?}"
    );
    let max_smooth_gap = smooth_holds
        .windows(2)
        .map(|w| w[1].from_field - w[0].from_field)
        .max()
        .unwrap_or(0);
    assert!(
        max_smooth_gap >= 400,
        "smooth 3D pan must back off instead of resetting every confirm, max_gap={max_smooth_gap}"
    );

    // Case B: Genuine abrupt cut at tap+8 (inside the release window [tap+6, tap+18), strictly
    // earlier than confirm_visual_check_from=tap+18 by > scene_cut_max_span_fields=6).
    // Must STILL be detected, withholding DDOWN and resetting nudge backoff to 120f!
    let scene_a = solid_visual(20, 20, 20);
    let scene_b = solid_visual(210, 190, 170);
    let mut early_cut_at: Option<u64> = None;
    let early_holds = run_interactive(&v7_no_attract_no_semi, 1400, |f, pad| {
        // Trigger abrupt cut at tap+8 when the 3rd menu tap (2nd A at f=480, right before DDOWN) begins.
        if early_cut_at.is_none() && f > 350 && pad.buttons == a_btn {
            early_cut_at = Some(f + 8);
        }
        let in_b = early_cut_at.is_some_and(|c| f >= c);
        FieldObservation {
            visual: Some(if in_b { scene_b } else { scene_a }),
            ..live(f)
        }
    });
    let cut_f = early_cut_at.expect("expected 2nd A tap to arm early cut at tap+8");
    let after_early_cut: Vec<&Hold> = early_holds
        .iter()
        .filter(|h| h.from_field > cut_f)
        .collect();
    assert!(
        after_early_cut.len() >= 2,
        "expected rapid nudges after tap+8 abrupt cut: {after_early_cut:?}"
    );
    assert_eq!(
        after_early_cut[0].pad.buttons, a_btn,
        "abrupt cut at tap+8 during release window must withhold DDOWN and confirm A first: {after_early_cut:?}"
    );
    let post_cut_gap = after_early_cut[1].from_field - after_early_cut[0].from_field;
    assert!(
        post_cut_gap <= 185,
        "abrupt cut at tap+8 must reset nudge backoff to 120f (next gap <=180f), got {post_cut_gap}"
    );

    // Case C: Pre-tap abrupt cut 2 fields BEFORE the 2nd A tap starts (tap-2) must NOT be
    // falsely credited as a post-tap cut of that A tap (DDOWN proceeds normally).
    let base_holds = holds_until(&v7_no_attract_no_semi, 1400, |f| FieldObservation {
        visual: Some(scene_a),
        ..live(f)
    });
    let second_a = base_holds
        .iter()
        .filter(|h| h.pad.buttons == a_btn)
        .nth(1)
        .expect("expected 2nd A tap");
    let pre_tap_cut = second_a.from_field - 2;
    let pre_cut_holds = holds_until(&v7_no_attract_no_semi, 1400, |f| FieldObservation {
        visual: Some(if f >= pre_tap_cut { scene_b } else { scene_a }),
        ..live(f)
    });
    let next_after_second_a = pre_cut_holds
        .iter()
        .find(|h| h.from_field > second_a.from_field)
        .expect("expected hold after 2nd A");
    assert_eq!(
        next_after_second_a.pad.buttons, ddown_btn,
        "pre-tap cut at tap-2 must not be credited as a post-tap cut of 2nd A: {pre_cut_holds:?}"
    );

    // Case D: Missing/blank visual at tap+8 during a smooth +2/channel/field pan (L1 over 6f
    // = 36 < 72, but L1 over 15f between tap-1 and tap+14 = 90 > 72). Dropping visual at tap+8
    // (1-field blank) or across [tap+8, tap+14) (6-field blank) must NOT fall back to pre_visual
    // across > scene_cut_max_span_fields and falsely trigger an abrupt cut.
    let pan_vis = |f: u64| {
        let step = ((f.saturating_sub(second_a.from_field.saturating_sub(1))) * 2).min(200) as u8;
        solid_visual(20 + step, 20 + step, 20 + step)
    };
    for blank_range in [
        (second_a.from_field + 8)..(second_a.from_field + 9),
        (second_a.from_field + 8)..(second_a.from_field + 14),
    ] {
        let pan_holds = holds_until(&v7_no_attract_no_semi, 1400, |f| {
            let blank = blank_range.contains(&f);
            FieldObservation {
                polled: true,
                frame_changed: !blank,
                lit_hash: (!blank).then_some(f),
                visual: (!blank).then(|| pan_vis(f)),
                ..Default::default()
            }
        });
        let next_after = pan_holds
            .iter()
            .find(|h| h.from_field > second_a.from_field)
            .expect("expected hold after 2nd A during smooth pan with blank slot");
        assert_eq!(
            next_after.pad.buttons, ddown_btn,
            "missing visual in {blank_range:?} during smooth +2/ch/f pan must not fall back past max_span and withhold DDOWN: {pan_holds:?}"
        );
    }
}

#[test]
fn v7_shoulder_reset_after_tap_prevents_stale_pre_tap_double_fire() {
    let r_btn = button_mask("R").unwrap();
    // Page 0 loops with period 200 until the first Shoulder R advances to Page 1 (which
    // animates linearly for 200f before settling into a new period-200 loop).
    // With shoulder_reset_after_tap = true, Shoulder must NOT immediately double-fire on
    // the stale Page 0 loop 250f later while Page 1 is still typing out.
    let mut page1_at: Option<u64> = None;
    let holds = run_interactive(V7, 6600, |f, pad| {
        if page1_at.is_none() && f >= 4500 && pad.buttons == r_btn {
            page1_at = Some(f + 1);
        }
        let hash = match page1_at {
            Some(p1) if f >= p1 && f < p1 + 200 => 20_000 + (f - p1),
            Some(p1) if f >= p1 => 30_000 + ((f - p1) % 200),
            _ => 10_000 + (f % 200),
        };
        let mut vis = solid_visual(40, 50, 70);
        vis.tiles[2].r = (hash % 200) as u8;
        FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(hash),
            visual: Some(vis),
            ..Default::default()
        }
    });
    let r_fields: Vec<u64> = holds
        .iter()
        .filter(|h| h.reason == Reason::Shoulder && h.pad.buttons == r_btn)
        .map(|h| h.from_field)
        .collect();
    assert!(
        r_fields.len() >= 2,
        "expected at least 2 Shoulder R taps across 2 pages: {r_fields:?}"
    );
    assert!(
        r_fields[1] - r_fields[0] >= 900,
        "second Shoulder R must wait for a fresh loop instead of double-firing on stale pre-tap samples: {r_fields:?}"
    );
}
