//! Census-aligned host audio underrun rows, gated by `FN64_AUDIO_UNDERRUN_SEQ=1`.
//!
//! `FN64_PRESENTATION_TRACE` carries the same callback observations, but it
//! also forces native every-field presentation, so it cannot observe enhanced
//! playout. This mode consumes only the existing bounded
//! `HostExecutionProbe` queue: the realtime callback stays allocation- and
//! wait-free, the shell drains on the emulation thread at the same sites as the
//! presentation trace, and nothing here selects a presentation path.
//!
//! Requires `FN64_PUMP_CENSUS=1`. Every `*_since_origin_ns` is signed
//! nanoseconds from the census `wall_origin`, which `[pump-census-clock]`
//! places on CLOCK_MONOTONIC_RAW; callbacks before the first census pump are
//! negative rather than discarded.
//!
//! The `[audio-underrun-window]` line closes the accounting: retained rows,
//! their summed missing slots, queue telemetry loss (observations the callback
//! could not publish), and retention overflow are all explicit. The
//! `final_cut_since_origin_ns` is the instant immediately before the shell
//! snapshotted the `[fn64-audio-playback] phase=final` totals; rows at or before
//! it are what those totals can be compared against. A callback that read its
//! clock before the cut but published its totals after it is not excluded by
//! this comparison.

use std::time::Instant;

const MAX_ROWS: usize = 100_000;

#[derive(Debug, Default)]
pub struct AudioUnderrunSeq {
    enabled: bool,
    rows: Vec<fn64_audio::AudioUnderrunObservation>,
    retention_overflow: u64,
    telemetry_lost: u64,
    lossy_drains: u64,
    final_cut: Option<Instant>,
    reported: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AudioUnderrunSeqError {
    NotExactlyOneOrZero(String),
    RequiresPumpCensus,
}

impl std::fmt::Display for AudioUnderrunSeqError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotExactlyOneOrZero(value) => {
                write!(
                    f,
                    "FN64_AUDIO_UNDERRUN_SEQ must be exactly 0 or 1, got {value:?}"
                )
            }
            Self::RequiresPumpCensus => f.write_str(
                "FN64_AUDIO_UNDERRUN_SEQ=1 requires FN64_PUMP_CENSUS=1 (rows are census-aligned)",
            ),
        }
    }
}

impl AudioUnderrunSeq {
    pub fn from_knobs(sinks: &crate::cli::SinkKnobs) -> Result<Self, AudioUnderrunSeqError> {
        Self::from_values(
            sinks.audio_underrun_seq.as_deref(),
            crate::pump_census::enabled(),
        )
    }

    fn from_values(
        value: Option<&str>,
        census_enabled: bool,
    ) -> Result<Self, AudioUnderrunSeqError> {
        let enabled = match value.map(str::trim) {
            None | Some("") | Some("0") => false,
            Some("1") => true,
            Some(other) => return Err(AudioUnderrunSeqError::NotExactlyOneOrZero(other.into())),
        };
        if enabled && !census_enabled {
            return Err(AudioUnderrunSeqError::RequiresPumpCensus);
        }
        Ok(Self {
            enabled,
            ..Self::default()
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn record(
        &mut self,
        observations: &[fn64_audio::AudioUnderrunObservation],
        dropped_observations: u64,
    ) {
        if !self.enabled {
            return;
        }
        let room = MAX_ROWS.saturating_sub(self.rows.len());
        let kept = observations.len().min(room);
        self.rows.extend_from_slice(&observations[..kept]);
        self.retention_overflow += (observations.len() - kept) as u64;
        self.telemetry_lost += dropped_observations;
        self.lossy_drains += u64::from(dropped_observations != 0);
    }

    pub fn mark_final_cut(&mut self, at: Instant) {
        if self.enabled && self.final_cut.is_none() {
            self.final_cut = Some(at);
        }
    }

    /// Render once. `None` when the mode is off or the report was already taken.
    pub fn report_once(&mut self, origin: Option<Instant>) -> Option<String> {
        if !self.enabled || self.reported {
            return None;
        }
        self.reported = true;
        Some(self.render(origin))
    }

    fn render(&self, origin: Option<Instant>) -> String {
        let Some(origin) = origin else {
            return format!(
                "[audio-underrun-window] schema=fn64.audio-underrun-seq.v1 NOT EMITTED: the pump \
                 census never fixed wall_origin; retained={} telemetry_lost={} \
                 retention_overflow={}\n",
                self.rows.len(),
                self.telemetry_lost,
                self.retention_overflow,
            );
        };
        let since = |at: Instant| -> i128 {
            match at.checked_duration_since(origin) {
                Some(d) => d.as_nanos() as i128,
                None => -(origin.duration_since(at).as_nanos() as i128),
            }
        };
        let mut out = String::new();
        let mut missing_total: u64 = 0;
        let mut missing_through_cut: u64 = 0;
        let mut rows_through_cut: u64 = 0;
        for row in &self.rows {
            let requested = row.requested_sample_slots.get();
            let delivered = row.delivered_sample_slots.get();
            let missing = requested
                .checked_sub(delivered)
                .expect("audio underrun delivered more slots than requested");
            missing_total += missing;
            if self.final_cut.is_some_and(|cut| row.callback_at <= cut) {
                missing_through_cut += missing;
                rows_through_cut += 1;
            }
            let ring = row
                .ring_sample_slots_before
                .map_or_else(|| "unknown".to_owned(), |slots| slots.get().to_string());
            out.push_str(&format!(
                "[audio-underrun-seq] sequence={} callback_since_origin_ns={} reason={} \
                 requested_sample_slots={requested} delivered_sample_slots={delivered} \
                 missing_sample_slots={missing} ring_sample_slots_before={ring} phase={}\n",
                row.sequence,
                since(row.callback_at),
                reason_name(row.reason),
                phase_name(row.phase),
            ));
        }
        let cut = self
            .final_cut
            .map_or_else(|| "unmeasured".to_owned(), |cut| since(cut).to_string());
        out.push_str(&format!(
            "[audio-underrun-window] schema=fn64.audio-underrun-seq.v1 origin=pump_census_wall_origin \
             rows={} missing_sample_slots={missing_total} final_cut_since_origin_ns={cut} \
             rows_through_final_cut={rows_through_cut} \
             missing_sample_slots_through_final_cut={missing_through_cut} telemetry_lost={} \
             lossy_drains={} retention_overflow={}\n",
            self.rows.len(),
            self.telemetry_lost,
            self.lossy_drains,
            self.retention_overflow,
        ));
        out
    }
}

fn reason_name(reason: fn64_audio::AudioUnderrunReason) -> &'static str {
    match reason {
        fn64_audio::AudioUnderrunReason::RingEmpty => "ring_empty",
        fn64_audio::AudioUnderrunReason::RingShort => "ring_short",
        fn64_audio::AudioUnderrunReason::ProducerContention => "producer_contention",
    }
}

fn phase_name(phase: fn64_audio::HostExecutionPhase) -> &'static str {
    match phase {
        fn64_audio::HostExecutionPhase::Waiting => "waiting",
        fn64_audio::HostExecutionPhase::GuestStep => "guest_step",
        fn64_audio::HostExecutionPhase::DeviceAdvance => "device_advance",
        fn64_audio::HostExecutionPhase::ViScanout => "vi_scanout",
        fn64_audio::HostExecutionPhase::WindowPresent => "window_present",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_audio::{
        AudioUnderrunObservation, AudioUnderrunReason, HostExecutionPhase, HostSampleSlotCount,
    };
    use std::time::Duration;

    fn row(
        sequence: u64,
        at: Instant,
        reason: AudioUnderrunReason,
        delivered: u64,
        ring: Option<u64>,
        phase: HostExecutionPhase,
    ) -> AudioUnderrunObservation {
        AudioUnderrunObservation {
            sequence,
            callback_at: at,
            reason,
            requested_sample_slots: HostSampleSlotCount::new(8),
            delivered_sample_slots: HostSampleSlotCount::new(delivered),
            ring_sample_slots_before: ring.map(HostSampleSlotCount::new),
            phase,
        }
    }

    #[test]
    fn configuration_is_exact_and_census_bound() {
        assert!(!AudioUnderrunSeq::from_values(None, false)
            .unwrap()
            .is_enabled());
        assert!(!AudioUnderrunSeq::from_values(Some("0"), false)
            .unwrap()
            .is_enabled());
        assert!(AudioUnderrunSeq::from_values(Some("1"), true)
            .unwrap()
            .is_enabled());
        assert_eq!(
            AudioUnderrunSeq::from_values(Some("1"), false).unwrap_err(),
            AudioUnderrunSeqError::RequiresPumpCensus
        );
        assert_eq!(
            AudioUnderrunSeq::from_values(Some("yes"), true).unwrap_err(),
            AudioUnderrunSeqError::NotExactlyOneOrZero("yes".into())
        );
    }

    #[test]
    fn disabled_mode_retains_and_reports_nothing() {
        let mut seq = AudioUnderrunSeq::default();
        let now = Instant::now();
        seq.record(
            &[row(
                1,
                now,
                AudioUnderrunReason::RingEmpty,
                0,
                Some(0),
                HostExecutionPhase::Waiting,
            )],
            3,
        );
        assert!(seq.rows.is_empty() && seq.telemetry_lost == 0);
        assert_eq!(seq.report_once(Some(now)), None);
    }

    #[test]
    fn rows_are_signed_from_census_origin_with_final_cut_accounting() {
        let mut seq = AudioUnderrunSeq::from_values(Some("1"), true).unwrap();
        let before = Instant::now();
        // Use microsecond offsets so Windows QPC (100 ns tick granularity)
        // represents every Instant + Duration step without truncation.
        let origin = before + Duration::from_micros(100);
        seq.record(
            &[row(
                1,
                before,
                AudioUnderrunReason::RingEmpty,
                0,
                Some(0),
                HostExecutionPhase::Waiting,
            )],
            0,
        );
        seq.record(
            &[row(
                3,
                origin + Duration::from_micros(50),
                AudioUnderrunReason::ProducerContention,
                0,
                None,
                HostExecutionPhase::GuestStep,
            )],
            1,
        );
        seq.mark_final_cut(origin + Duration::from_micros(60));
        seq.record(
            &[row(
                4,
                origin + Duration::from_micros(70),
                AudioUnderrunReason::RingShort,
                5,
                Some(5),
                HostExecutionPhase::ViScanout,
            )],
            0,
        );
        let text = seq.report_once(Some(origin)).unwrap();
        assert!(text.contains(
            "[audio-underrun-seq] sequence=1 callback_since_origin_ns=-100000 reason=ring_empty \
             requested_sample_slots=8 delivered_sample_slots=0 missing_sample_slots=8 \
             ring_sample_slots_before=0 phase=waiting\n"
        ));
        assert!(text.contains(
            "sequence=3 callback_since_origin_ns=50000 reason=producer_contention \
             requested_sample_slots=8 delivered_sample_slots=0 missing_sample_slots=8 \
             ring_sample_slots_before=unknown phase=guest_step\n"
        ));
        assert!(text.contains("sequence=4 callback_since_origin_ns=70000 reason=ring_short"));
        assert!(text.contains(
            "rows=3 missing_sample_slots=19 final_cut_since_origin_ns=60000 rows_through_final_cut=2 \
             missing_sample_slots_through_final_cut=16 telemetry_lost=1 lossy_drains=1 \
             retention_overflow=0\n"
        ));
        assert_eq!(seq.report_once(Some(origin)), None, "report is taken once");
    }

    #[test]
    fn retention_overflow_is_counted_not_hidden() {
        let mut seq = AudioUnderrunSeq::from_values(Some("1"), true).unwrap();
        let now = Instant::now();
        let one = row(
            1,
            now,
            AudioUnderrunReason::RingEmpty,
            0,
            Some(0),
            HostExecutionPhase::Waiting,
        );
        seq.record(&vec![one; MAX_ROWS + 2], 0);
        assert_eq!((seq.rows.len(), seq.retention_overflow), (MAX_ROWS, 2));
    }

    #[test]
    fn missing_origin_reports_explicitly() {
        let mut seq = AudioUnderrunSeq::from_values(Some("1"), true).unwrap();
        let text = seq.report_once(None).unwrap();
        assert!(text.contains("NOT EMITTED: the pump census never fixed wall_origin"));
    }

    /// The ROM-free forced shortage: more short callbacks arrive between two
    /// drains than the probe's 64-slot queue holds. The retained rows plus the
    /// probe's explicit loss count must account for every callback, and loss
    /// accumulates across drains instead of being overwritten.
    #[test]
    fn forced_shortage_accounts_for_every_callback_across_lossy_drains() {
        const QUEUE: u64 = 64;
        let origin = Instant::now();
        let mut seq = AudioUnderrunSeq::from_values(Some("1"), true).unwrap();
        let mut sequence = 0;
        let mut callbacks = 0u64;
        for burst in [100u64, 10, 70] {
            let retained: Vec<_> = (0..burst.min(QUEUE))
                .map(|i| {
                    sequence += 1;
                    row(
                        sequence,
                        origin + Duration::from_micros(callbacks + i),
                        AudioUnderrunReason::RingShort,
                        3,
                        Some(3),
                        HostExecutionPhase::DeviceAdvance,
                    )
                })
                .collect();
            sequence += burst.saturating_sub(QUEUE);
            callbacks += burst;
            seq.record(&retained, burst.saturating_sub(QUEUE));
        }
        let text = seq.report_once(Some(origin)).unwrap();
        let rows = text.matches("[audio-underrun-seq]").count() as u64;
        assert_eq!((rows, seq.telemetry_lost), (64 + 10 + 64, 36 + 6));
        assert_eq!(rows + seq.telemetry_lost, callbacks);
        assert!(text.contains(&format!("missing_sample_slots={} ", rows * 5)));
        assert!(text.contains("telemetry_lost=42 lossy_drains=2"));
        assert!(text.contains("reason=ring_short") && text.contains("phase=device_advance"));
    }
}
