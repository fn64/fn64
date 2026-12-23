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
        NEW.replace("tap_spacing = 45", "tap_spacing = 1"),
    ] {
        assert!(Policy::parse(&bad).is_err());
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
