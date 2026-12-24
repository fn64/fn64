//! The turn tap shows each dynamic turn once and changes nothing (#1122).

use super::*;
use fn64_cpu_runtime::{cpi, measure_cpu_run, take_mmio_stall_cycles};

thread_local! {
    /// Turns shown at their start and at their end.
    static SHOWN: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
}

const OBSERVER: DynamicTurnObserver = DynamicTurnObserver {
    enter: |_, _, _| {
        let [started, ended] = SHOWN.get();
        assert_eq!(started, ended, "a dynamic turn inside another one");
        SHOWN.set([started + 1, ended]);
    },
    leave: |end, _, _| {
        end.expect("every fetch of the scenario succeeds");
        let [started, ended] = SHOWN.get();
        SHOWN.set([started, ended + 1]);
    },
};

#[test]
fn the_tap_shows_every_dynamic_turn_and_changes_nothing() {
    let _reset = PublicSiRuntimeStateTestReset;
    let call = |build, observer: Option<DynamicTurnObserver>| {
        let mut booted = boot(build);
        booted.load_image();
        let mut mem = Rdram::new(live_storage());
        let mut ctx = RsContext::new();
        ctx.set_r(29, direct(DATA_PC));
        cpi::reset_icache();
        take_mmio_stall_cycles();
        SHOWN.set([0; 2]);
        set_dynamic_turn_observer(observer);
        let (run, receipt) =
            measure_cpu_run(|| booted.slice(GAP_CHAIN_PC, 4096, &mut ctx, &mut mem));
        set_dynamic_turn_observer(None);
        if observer.is_some() {
            let counts = receipt.counts();
            let [started, ended] = SHOWN.get();
            assert_eq!([started, ended], [counts.dynamic_mapped_entries; 2]);
            assert_eq!(counts.verified_aot_entries + ended, u64::from(run.blocks));
            assert_eq!(ended > 0, build == Build::Dynamic);
        } else {
            assert_eq!(SHOWN.get(), [0; 2]);
        }
        let cpu = (ctx.evidence_snapshot_v1(), take_mmio_stall_cycles());
        (run, cpu, live_storage().to_vec())
    };
    for build in [Build::Dynamic, Build::Native] {
        assert!(
            call(build, None) == call(build, Some(OBSERVER)),
            "{build:?}"
        );
    }
}
