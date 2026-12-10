//! Background async loader for Presentation-only custom audio pack tracks.
//!
//! Decodes OGG/FLAC/WAV files and resamples them to the live host stream rate
//! on a dedicated `fn64-audio-pack-loader` worker thread so neither the
//! emulation thread nor the realtime cpal callback blocks on disk I/O or codecs.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{AudioPackConfig, AudioPackError, AudioPackIndex, AudioTrackRequest};
use crate::{AudioPresentationControls, HostSampleRateHz};

enum LoaderMessage {
    Load {
        generation: u64,
        request: AudioTrackRequest,
        target_rate_hz: HostSampleRateHz,
    },
    Shutdown,
}

#[derive(Default)]
struct LoaderSync {
    in_flight: Mutex<usize>,
    idle_cv: Condvar,
    last_error: Mutex<Option<String>>,
}

/// Asynchronous custom soundtrack loader connected to [`AudioPresentationControls`].
pub struct AudioPackLoader {
    index: Arc<AudioPackIndex>,
    controls: AudioPresentationControls,
    /// Serializes generation bumps with `play_prepared_music_track` /
    /// `stop_music_track` calls.
    ///
    /// Interleaving closed: previously the loader worker could observe
    /// `generation == req_gen` and pause while the control thread executed
    /// `stop_track()` (bumping generation and queueing `Stop`), after which the
    /// worker queued `Play` and revived a stopped track. Holding `dispatch_gen`
    /// across both the generation comparison and the command publication forces
    /// `Play` and `Stop` onto `AudioPresentationControls` in strict generation
    /// order so a superseded decode can never publish after a newer stop/request.
    dispatch_gen: Arc<Mutex<u64>>,
    shutdown: Arc<AtomicBool>,
    sync: Arc<LoaderSync>,
    tx: Mutex<Option<mpsc::SyncSender<LoaderMessage>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    in_lock_publish_barrier: Arc<Mutex<Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>>>,
}

impl AudioPackLoader {
    /// Scan `config.pack_dir`, update `controls`'s indexed track count and
    /// enabled state, and start the `fn64-audio-pack-loader` background worker.
    ///
    /// Each `request_track` call reads `controls.host_sample_rate_hz()` live so
    /// tracks always resample to the current negotiated (or recovered) device rate.
    pub fn start(
        config: AudioPackConfig,
        controls: AudioPresentationControls,
    ) -> Result<Self, AudioPackError> {
        let index = Arc::new(AudioPackIndex::scan(&config.pack_dir)?);
        controls.set_custom_audio_pack_enabled(config.enabled);
        controls.set_audio_pack_tracks_indexed(index.len());

        let (tx, rx) = mpsc::sync_channel::<LoaderMessage>(16);
        let dispatch_gen = Arc::new(Mutex::new(0u64));
        let shutdown = Arc::new(AtomicBool::new(false));
        let sync = Arc::new(LoaderSync::default());
        #[cfg(test)]
        let in_lock_publish_barrier: Arc<
            Mutex<Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>>,
        > = Arc::new(Mutex::new(None));

        let worker_index = Arc::clone(&index);
        let worker_controls = controls.clone();
        let worker_dispatch_gen = Arc::clone(&dispatch_gen);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_sync = Arc::clone(&sync);
        #[cfg(test)]
        let worker_barrier = Arc::clone(&in_lock_publish_barrier);

        let handle = thread::Builder::new()
            .name("fn64-audio-pack-loader".to_owned())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LoaderMessage::Shutdown => break,
                        LoaderMessage::Load {
                            generation: req_gen,
                            request,
                            target_rate_hz,
                        } => {
                            let stale_before = worker_shutdown.load(Ordering::Acquire)
                                || *worker_dispatch_gen
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    != req_gen;
                            if !stale_before {
                                // Guard against panics in third-party codec crates
                                // (`claxon` / `lewton`) on malformed user files so
                                // one bad track never kills the worker or wedges
                                // `wait_for_pending`.
                                let decode_result = catch_unwind(AssertUnwindSafe(|| {
                                    worker_index.load_prepared_track(&request, target_rate_hz)
                                }));

                                match decode_result {
                                    Ok(Ok(prepared)) => {
                                        let track = Arc::new(prepared);
                                        let gen_guard = worker_dispatch_gen
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if !worker_shutdown.load(Ordering::Acquire)
                                            && *gen_guard == req_gen
                                        {
                                            #[cfg(test)]
                                            {
                                                let maybe_barriers = worker_barrier
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .clone();
                                                if let Some((entered, release)) = maybe_barriers {
                                                    // Pause *inside* `dispatch_gen` right after
                                                    // the generation check passes and before
                                                    // publishing `Play` so tests force the exact
                                                    // check-then-publish interleaving against a
                                                    // concurrent `stop_track()`.
                                                    entered.wait();
                                                    release.wait();
                                                }
                                            }
                                            match worker_controls
                                                .try_play_prepared_music_track(track)
                                            {
                                                Ok(()) => {
                                                    if let Ok(mut err) =
                                                        worker_sync.last_error.lock()
                                                    {
                                                        *err = None;
                                                    }
                                                }
                                                Err(err) => {
                                                    eprintln!(
                                                        "[fn64-audio] rejected custom track `{}`: {err}",
                                                        request.track_id
                                                    );
                                                    worker_controls.stop_music_track();
                                                    if let Ok(mut slot) =
                                                        worker_sync.last_error.lock()
                                                    {
                                                        *slot = Some(err.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        eprintln!(
                                            "[fn64-audio] failed to load custom track `{}`: {err}",
                                            request.track_id
                                        );
                                        let gen_guard = worker_dispatch_gen
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if !worker_shutdown.load(Ordering::Acquire)
                                            && *gen_guard == req_gen
                                        {
                                            // Do not leave a previous scene's custom track
                                            // looping and ducking game audio when the new
                                            // target track fails to decode.
                                            worker_controls.stop_music_track();
                                        }
                                        if let Ok(mut slot) = worker_sync.last_error.lock() {
                                            *slot = Some(err.to_string());
                                        }
                                    }
                                    Err(_) => {
                                        let msg = format!(
                                            "decoder panicked while decoding custom track `{}`",
                                            request.track_id
                                        );
                                        eprintln!("[fn64-audio] {msg}");
                                        let gen_guard = worker_dispatch_gen
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        if !worker_shutdown.load(Ordering::Acquire)
                                            && *gen_guard == req_gen
                                        {
                                            worker_controls.stop_music_track();
                                        }
                                        if let Ok(mut slot) = worker_sync.last_error.lock() {
                                            *slot = Some(msg);
                                        }
                                    }
                                }
                            }
                            let mut count = worker_sync
                                .in_flight
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            *count = count.saturating_sub(1);
                            if *count == 0 {
                                worker_sync.idle_cv.notify_all();
                            }
                        }
                    }
                }
            })
            .map_err(|source| AudioPackError::Io {
                path: config.pack_dir,
                source,
            })?;

        Ok(Self {
            index,
            controls,
            dispatch_gen,
            shutdown,
            sync,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
            #[cfg(test)]
            in_lock_publish_barrier,
        })
    }

    pub fn index(&self) -> &AudioPackIndex {
        &self.index
    }

    pub fn tracks_indexed(&self) -> usize {
        self.index.len()
    }

    pub fn controls(&self) -> &AudioPresentationControls {
        &self.controls
    }

    /// Queue an asynchronous decode + resample + playback switch for `request`
    /// targeting the live `controls.host_sample_rate_hz()`.
    /// Returns `false` if the track is not present in the pack index or the
    /// bounded loader channel is saturated.
    pub fn request_track(&self, request: AudioTrackRequest) -> bool {
        let rate = self.controls.host_sample_rate_hz();
        self.request_track_at_rate(request, rate)
    }

    /// Queue an asynchronous load targeting an explicit `target_rate_hz`.
    ///
    /// If `request.track_id` is absent from the pack index, stops any currently
    /// playing custom track (so game audio is restored un-ducked instead of
    /// leaving the previous scene's track looping) and returns `false`.
    /// Returns `false` without stopping if the bounded loader channel is full
    /// so callers may retry on a subsequent tick.
    pub fn request_track_at_rate(
        &self,
        request: AudioTrackRequest,
        target_rate_hz: HostSampleRateHz,
    ) -> bool {
        if self.index.get(&request.track_id).is_none() {
            self.stop_track();
            return false;
        }
        let next_gen = {
            let mut gen_guard = self.dispatch_gen.lock().unwrap_or_else(|e| e.into_inner());
            *gen_guard = gen_guard.wrapping_add(1);
            *gen_guard
        };

        let tx_guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tx) = tx_guard.as_ref() else {
            return false;
        };
        {
            let mut count = self.sync.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            *count += 1;
        }
        match tx.try_send(LoaderMessage::Load {
            generation: next_gen,
            request,
            target_rate_hz,
        }) {
            Ok(()) => true,
            Err(_) => {
                let mut count = self.sync.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.sync.idle_cv.notify_all();
                }
                false
            }
        }
    }

    /// Cancel any in-flight track loads and stop custom soundtrack playback.
    ///
    /// Serialized with worker publication under `dispatch_gen` so an already-
    /// decoded track can never overwrite this stop.
    pub fn stop_track(&self) {
        let mut gen_guard = self.dispatch_gen.lock().unwrap_or_else(|e| e.into_inner());
        *gen_guard = gen_guard.wrapping_add(1);
        self.controls.stop_music_track();
    }

    pub fn last_error(&self) -> Option<String> {
        self.sync
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Block until all queued track decodes complete or `timeout` elapses.
    pub fn wait_for_pending(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut count = self.sync.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, result) = self
                .sync
                .idle_cv
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if result.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn set_in_lock_publish_barriers(
        &self,
        barriers: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
    ) {
        *self
            .in_lock_publish_barrier
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = barriers;
    }
}

impl Drop for AudioPackLoader {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        {
            let mut gen_guard = self.dispatch_gen.lock().unwrap_or_else(|e| e.into_inner());
            *gen_guard = gen_guard.wrapping_add(1);
        }
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.try_send(LoaderMessage::Shutdown);
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}
