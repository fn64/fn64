//! Deduplicated, off-render-thread asynchronous PNG texture dumper.
//!
//! Render threads only perform a non-blocking `try_send` into a bounded channel
//! (never blocking on disk I/O or PNG compression). The dedicated
//! `"fn64-texture-dumper"` background thread performs optional TMEM decoding,
//! SHA-256 hashing, in-memory + on-disk deduplication, PNG encoding, and atomic
//! temp-file + rename writes into `<dump_dir>/<hash>.png`.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::tmem::{TileBindingParams, TmemGpuProjection};

use super::associations::Associations;
use super::decode_tile::decode_tmem_tile;
use super::png_codec::encode_rgba8_png;
use super::TileObservationStore;
use super::{DecodedTexture, TextureHash};

const DUMP_CHANNEL_CAPACITY: usize = 256;
const MAX_PRODUCER_RAW_SEEN: usize = 4096;

/// Outcome of a non-blocking dump enqueue attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DumpEnqueueStatus {
    /// Queued on the background dumper thread.
    Queued,
    /// Already enqueued in this session; no retry needed.
    AlreadySeen,
    /// Bounded channel was momentarily full; hash was NOT marked seen so a
    /// subsequent frame may retry.
    QueueFull,
    /// Dumper channel is closed or unconfigured.
    Closed,
}

enum DumpMessage {
    Decoded {
        hash: TextureHash,
        texture: DecodedTexture,
    },
    RawTile {
        tmem: Box<TmemGpuProjection>,
        tile: TileBindingParams,
    },
    Flush(mpsc::SyncSender<()>),
}

#[derive(Default)]
pub(super) struct DumperMetrics {
    pub(super) dumped_count: AtomicU64,
    pub(super) skipped_existing_count: AtomicU64,
    pub(super) dropped_full_count: AtomicU64,
    pub(super) decode_error_count: AtomicU64,
    pub(super) error_count: AtomicU64,
    temp_seq: AtomicU64,
    pub(super) last_error: Mutex<Option<String>>,
}

impl DumperMetrics {
    pub(super) fn snapshot(&self) -> DumperStats {
        DumperStats {
            dumped_count: self.dumped_count.load(Ordering::Relaxed),
            skipped_existing_count: self.skipped_existing_count.load(Ordering::Relaxed),
            dropped_full_count: self.dropped_full_count.load(Ordering::Relaxed),
            decode_error_count: self.decode_error_count.load(Ordering::Relaxed),
            error_count: self.error_count.load(Ordering::Relaxed),
            last_error: self
                .last_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}

/// Snapshot of asynchronous texture dumper counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumperStats {
    pub dumped_count: u64,
    pub skipped_existing_count: u64,
    pub dropped_full_count: u64,
    pub decode_error_count: u64,
    pub error_count: u64,
    pub last_error: Option<String>,
}

/// Fast 128-bit fingerprint of a `TmemGpuProjection` used solely as a
/// producer-side pre-filter to avoid allocating `Box<TmemGpuProjection>` on
/// repeated 1x draws of the exact same tile.
fn fast_tmem_fingerprint(tmem: &TmemGpuProjection) -> (u64, u64) {
    const K1: u64 = 0x517c_c1b7_2722_0a95;
    const K2: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0x8422_2325_cbf2_9ce4u64;
    for chunk in tmem.bytes.chunks_exact(8) {
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        h1 = (h1.rotate_left(5) ^ word).wrapping_mul(K1);
        h2 = (h2.rotate_right(7) ^ word).wrapping_mul(K2);
    }
    for pair in tmem.validity_words.chunks_exact(2) {
        let word = u64::from(pair[0]) | (u64::from(pair[1]) << 32);
        h1 = (h1.rotate_left(5) ^ word).wrapping_mul(K1);
        h2 = (h2.rotate_right(7) ^ word).wrapping_mul(K2);
    }
    (h1, h2)
}

/// Owns a bounded non-blocking channel and dedicated background writer thread.
pub struct AsyncTextureDumper {
    dump_dir: PathBuf,
    rt64: bool,
    sender: Option<mpsc::SyncSender<DumpMessage>>,
    seen_decoded: Mutex<HashSet<TextureHash>>,
    seen_raw: Mutex<HashSet<((u64, u64), TileBindingParams)>>,
    metrics: Arc<DumperMetrics>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncTextureDumper {
    /// Spawn a background `"fn64-texture-dumper"` thread writing deduplicated
    /// PNGs into `dump_dir` (created lazily on the first write).
    pub fn spawn(dump_dir: PathBuf) -> std::io::Result<Self> {
        Self::start(dump_dir, None)
    }

    pub(super) fn spawn_rt64(
        dump_dir: PathBuf,
        store: Arc<TileObservationStore>,
    ) -> std::io::Result<Self> {
        let associations = Associations::new(&dump_dir, store)?;
        Self::start(dump_dir, Some(associations))
    }

    pub(super) fn is_rt64(&self) -> bool {
        self.rt64
    }

    fn start(dump_dir: PathBuf, associations: Option<Associations>) -> std::io::Result<Self> {
        let rt64 = associations.is_some();
        let (sender, receiver) = mpsc::sync_channel::<DumpMessage>(DUMP_CHANNEL_CAPACITY);
        let metrics = Arc::new(DumperMetrics::default());
        let worker_metrics = Arc::clone(&metrics);
        let worker_dir = dump_dir.clone();

        let worker = thread::Builder::new()
            .name("fn64-texture-dumper".into())
            .spawn(move || {
                dumper_thread_loop(worker_dir, receiver, worker_metrics, associations)
            })?;

        Ok(Self {
            dump_dir,
            rt64,
            sender: Some(sender),
            seen_decoded: Mutex::new(HashSet::new()),
            seen_raw: Mutex::new(HashSet::new()),
            metrics,
            worker: Some(worker),
        })
    }

    pub fn dump_dir(&self) -> &Path {
        &self.dump_dir
    }

    pub(super) fn metrics(&self) -> Arc<DumperMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Enqueue an already-decoded and hashed texture without blocking the caller.
    pub fn enqueue_decoded(&self, hash: TextureHash, texture: DecodedTexture) -> DumpEnqueueStatus {
        let Some(sender) = &self.sender else {
            return DumpEnqueueStatus::Closed;
        };
        // Decoded pixels alone do not prove an RT64 association.
        if self.rt64 {
            return DumpEnqueueStatus::Closed;
        }
        let mut seen = self
            .seen_decoded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.contains(&hash) {
            return DumpEnqueueStatus::AlreadySeen;
        }
        match sender.try_send(DumpMessage::Decoded { hash, texture }) {
            Ok(()) => {
                seen.insert(hash);
                DumpEnqueueStatus::Queued
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.metrics
                    .dropped_full_count
                    .fetch_add(1, Ordering::Relaxed);
                DumpEnqueueStatus::QueueFull
            }
            Err(mpsc::TrySendError::Disconnected(_)) => DumpEnqueueStatus::Closed,
        }
    }

    /// Enqueue a raw `(TmemGpuProjection, TileBindingParams)` pair so TMEM
    /// decoding, hashing, deduplication, PNG encoding, and disk write all run
    /// off the render thread. Uses a producer-side `(tmem_fingerprint, tile)`
    /// pre-filter so repeated 1x draws of the same tile avoid copying 4.6 KiB.
    pub fn enqueue_raw_tile(
        &self,
        tmem: &TmemGpuProjection,
        tile: TileBindingParams,
    ) -> DumpEnqueueStatus {
        let Some(sender) = &self.sender else {
            return DumpEnqueueStatus::Closed;
        };
        let fp = (fast_tmem_fingerprint(tmem), tile);
        let mut seen = self
            .seen_raw
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.contains(&fp) {
            return DumpEnqueueStatus::AlreadySeen;
        }
        match sender.try_send(DumpMessage::RawTile {
            tmem: Box::new(*tmem),
            tile,
        }) {
            Ok(()) => {
                if seen.len() >= MAX_PRODUCER_RAW_SEEN {
                    seen.clear();
                }
                seen.insert(fp);
                DumpEnqueueStatus::Queued
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.metrics
                    .dropped_full_count
                    .fetch_add(1, Ordering::Relaxed);
                DumpEnqueueStatus::QueueFull
            }
            Err(mpsc::TrySendError::Disconnected(_)) => DumpEnqueueStatus::Closed,
        }
    }

    /// Block until all previously queued dump jobs have been written to disk,
    /// or `timeout` elapses. Intended for tests and clean shutdown, never for
    /// the hot render loop.
    pub fn flush(&self, timeout: Duration) -> bool {
        let Some(sender) = &self.sender else {
            return true;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        if sender.send(DumpMessage::Flush(tx)).is_err() {
            return false;
        }
        rx.recv_timeout(timeout).is_ok()
    }

    pub fn stats(&self) -> DumperStats {
        self.metrics.snapshot()
    }
}

impl Drop for AsyncTextureDumper {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn dumper_thread_loop(
    dump_dir: PathBuf,
    receiver: mpsc::Receiver<DumpMessage>,
    metrics: Arc<DumperMetrics>,
    mut associations: Option<Associations>,
) {
    let mut written_hashes: HashSet<TextureHash> = HashSet::new();
    let mut dir_created = false;

    let flush = |export: &mut Option<Associations>| {
        if let Some(export) = export {
            if let Err(err) = export.flush() {
                record_error(&metrics, format!("write RT64 associations: {err}"));
            }
        }
    };
    let mut last = std::time::Instant::now();
    loop {
        let msg = if associations.is_some() {
            let interval = Duration::from_millis(200);
            if last.elapsed() >= interval {
                flush(&mut associations);
                last = std::time::Instant::now();
            }
            match receiver.recv_timeout(interval.saturating_sub(last.elapsed())) {
                Ok(msg) => msg,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(msg) = receiver.recv() else { break };
            msg
        };
        match msg {
            DumpMessage::Flush(done) => {
                flush(&mut associations);
                let _ = done.send(());
            }
            DumpMessage::Decoded { hash, texture } => {
                write_if_new(
                    &dump_dir,
                    &mut dir_created,
                    &mut written_hashes,
                    hash,
                    &texture,
                    &metrics,
                );
            }
            DumpMessage::RawTile { tmem, tile } => {
                let (texture, _) =
                    match decode_tmem_tile(&tmem, tile.with_presentation_row_stride_clamp()) {
                        Ok(decoded) => decoded,
                        Err(err) => {
                            metrics.decode_error_count.fetch_add(1, Ordering::Relaxed);
                            record_last_error(&metrics, format!("raw tile decode skipped: {err}"));
                            continue;
                        }
                    };
                if let Some(export) = &mut associations {
                    if let Err(err) = export.record(&tmem, tile, &texture, &metrics) {
                        record_error(&metrics, format!("dump RT64 texture: {err}"));
                    }
                    continue;
                }
                let hash = TextureHash::from_decoded(&texture);
                write_if_new(
                    &dump_dir,
                    &mut dir_created,
                    &mut written_hashes,
                    hash,
                    &texture,
                    &metrics,
                );
            }
        }
    }
    flush(&mut associations);
}

fn write_if_new(
    dump_dir: &Path,
    dir_created: &mut bool,
    written_hashes: &mut HashSet<TextureHash>,
    hash: TextureHash,
    texture: &DecodedTexture,
    metrics: &DumperMetrics,
) {
    if !written_hashes.insert(hash) {
        return;
    }
    let target = dump_dir.join(format!("{hash}.png"));
    if target.exists() {
        metrics
            .skipped_existing_count
            .fetch_add(1, Ordering::Relaxed);
        return;
    }
    if !*dir_created {
        if let Err(err) = fs::create_dir_all(dump_dir) {
            record_error(
                metrics,
                format!("create_dir_all({}): {err}", dump_dir.display()),
            );
            written_hashes.remove(&hash);
            return;
        }
        *dir_created = true;
    }
    let png = match encode_rgba8_png(texture.width(), texture.height(), texture.rgba8()) {
        Ok(bytes) => bytes,
        Err(err) => {
            record_error(metrics, format!("encode PNG for {hash}: {err}"));
            return;
        }
    };
    let seq = metrics.temp_seq.fetch_add(1, Ordering::Relaxed);
    let tmp = dump_dir.join(format!(".{hash}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&png)?;
        file.flush()?;
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    match write_res {
        Ok(()) => {
            metrics.dumped_count.fetch_add(1, Ordering::Relaxed);
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            written_hashes.remove(&hash);
            record_error(metrics, format!("write {}: {err}", target.display()));
        }
    }
}

fn record_error(metrics: &DumperMetrics, msg: String) {
    metrics.error_count.fetch_add(1, Ordering::Relaxed);
    record_last_error(metrics, msg);
}

fn record_last_error(metrics: &DumperMetrics, msg: String) {
    let mut last = metrics
        .last_error
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *last = Some(msg);
}
