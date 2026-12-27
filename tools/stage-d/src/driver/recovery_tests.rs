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
