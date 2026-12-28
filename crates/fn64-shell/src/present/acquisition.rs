use std::sync::{Arc, Condvar, Mutex};

use super::{pollster_block_on, PresentError};

#[cfg(target_os = "macos")]
const _: () = assert!(wgpu::hal::metal::WORKER_ACQUIRE_SKIPS_APPKIT);

pub(super) fn configure_surface(
    surface: &wgpu::Surface<'_>,
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> bool {
    // Geometry can submit while configure waits for the shared device to
    // go idle. A validation failure leaves this request pending.
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    surface.configure(device, config);
    if let Some(error) = pollster_block_on(scope.pop()) {
        eprintln!("[fn64-shell] surface reconfigure deferred: {error}");
        return false;
    }
    true
}

pub(super) fn acquire_surface(
    surface: &wgpu::Surface<'_>,
    device: &wgpu::Device,
) -> wgpu::CurrentSurfaceTexture {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let texture = surface.get_current_texture();
    if let Some(error) = pollster_block_on(scope.pop()) {
        eprintln!("[fn64-shell] surface acquisition deferred: {error}");
        return wgpu::CurrentSurfaceTexture::Timeout;
    }
    texture
}

#[derive(Clone, Copy)]
pub(super) struct SurfaceRequest {
    pub(super) size: (u32, u32),
    pub(super) format: wgpu::TextureFormat,
    pub(super) color_space: wgpu::SurfaceColorSpace,
    pub(super) present_mode: wgpu::PresentMode,
    pub(super) desired_maximum_frame_latency: u32,
    pub(super) generation: u64,
}

enum Phase<T> {
    Idle,
    Queued,
    Acquiring { stale: bool },
    Ready(T),
    Discard(T),
}

struct State<T> {
    request: SurfaceRequest,
    occluded: bool,
    closed: bool,
    phase: Phase<T>,
}

impl<T> State<T> {
    fn invalidate(&mut self) {
        self.phase = match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Acquiring { .. } => Phase::Acquiring { stale: true },
            Phase::Ready(frame) | Phase::Discard(frame) => Phase::Discard(frame),
            Phase::Idle | Phase::Queued => Phase::Idle,
        };
    }
}

/// The worker never holds this mutex across acquire, configure, or drawable
/// destruction. A resize during acquire marks its result stale; the same
/// worker releases that drawable before it can configure the new generation.
pub(super) struct Acquisition<T> {
    shared: Arc<(Mutex<State<T>>, Condvar)>,
}

impl<T: Send + 'static> Acquisition<T> {
    pub(super) fn new(
        size: (u32, u32),
        format: wgpu::TextureFormat,
        color_space: wgpu::SurfaceColorSpace,
        present_mode: wgpu::PresentMode,
        desired_maximum_frame_latency: u32,
        occluded: bool,
        mut acquire: impl FnMut(SurfaceRequest) -> T + Send + 'static,
    ) -> Result<Self, PresentError> {
        let shared = Arc::new((
            Mutex::new(State {
                request: SurfaceRequest {
                    size,
                    format,
                    color_space,
                    present_mode,
                    desired_maximum_frame_latency,
                    generation: 0,
                },
                occluded,
                closed: false,
                phase: Phase::Idle,
            }),
            Condvar::new(),
        ));
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("fn64-surface-acquire".into())
            .spawn(move || {
                let (lock, signal) = &*worker;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                    let mut state = lock.lock().unwrap();
                    while !state.closed && !matches!(state.phase, Phase::Queued | Phase::Discard(_))
                    {
                        state = signal.wait(state).unwrap();
                    }
                    if state.closed {
                        let remaining = std::mem::replace(&mut state.phase, Phase::Idle);
                        drop(state);
                        drop(remaining);
                        return;
                    }
                    if let Phase::Discard(frame) = std::mem::replace(&mut state.phase, Phase::Idle)
                    {
                        drop(state);
                        drop(frame);
                        continue;
                    }
                    state.phase = Phase::Acquiring { stale: false };
                    let request = state.request;
                    drop(state);
                    let frame = acquire(request);
                    let mut state = lock.lock().unwrap();
                    if state.closed || matches!(state.phase, Phase::Acquiring { stale: true }) {
                        state.phase = Phase::Idle;
                        drop(state);
                        drop(frame);
                    } else {
                        state.phase = Phase::Ready(frame);
                        signal.notify_all();
                    }
                }));
                if result.is_err() {
                    lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
                    signal.notify_all();
                }
            })
            .map_err(|error| {
                PresentError::Setup(format!("start surface acquisition worker: {error}"))
            })?;
        Ok(Self { shared })
    }

    pub(super) fn prefetch(&self) {
        let (lock, signal) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if !state.closed && !state.occluded && matches!(state.phase, Phase::Idle) {
            state.phase = Phase::Queued;
            signal.notify_one();
        }
    }

    pub(super) fn take_or_request(&self) -> Result<Option<T>, PresentError> {
        let (lock, signal) = &*self.shared;
        let mut state = lock.lock().unwrap();
        if state.closed {
            return Err(PresentError::Surface("acquisition worker stopped"));
        }
        if state.occluded {
            return Ok(None);
        }
        match state.phase {
            Phase::Ready(_) => {
                let Phase::Ready(frame) = std::mem::replace(&mut state.phase, Phase::Idle) else {
                    unreachable!()
                };
                Ok(Some(frame))
            }
            Phase::Idle => {
                state.phase = Phase::Queued;
                signal.notify_one();
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn reconfigure(
        &self,
        size: (u32, u32),
        format: wgpu::TextureFormat,
        color_space: wgpu::SurfaceColorSpace,
        present_mode: wgpu::PresentMode,
        desired_maximum_frame_latency: u32,
    ) {
        let (lock, signal) = &*self.shared;
        let mut state = lock.lock().unwrap();
        state.request.size = size;
        state.request.format = format;
        state.request.color_space = color_space;
        state.request.present_mode = present_mode;
        state.request.desired_maximum_frame_latency = desired_maximum_frame_latency;
        state.request.generation += 1;
        state.invalidate();
        signal.notify_one();
    }

    pub(super) fn set_occluded(&self, occluded: bool) {
        let (lock, signal) = &*self.shared;
        let mut state = lock.lock().unwrap();
        state.occluded = occluded;
        if occluded {
            state.invalidate();
            signal.notify_one();
        }
    }
}

impl<T> Drop for Acquisition<T> {
    fn drop(&mut self) {
        let (lock, signal) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        // A blocked OS acquire may take a second. Its thread owns the surface
        // and device and releases them when it returns; Drop never joins it.
        signal.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    const TIMEOUT: Duration = Duration::from_secs(5);

    struct Frame(u64, mpsc::Sender<u64>);
    impl Drop for Frame {
        fn drop(&mut self) {
            let _ = self.1.send(self.0);
        }
    }

    fn wait_until<T>(worker: &Acquisition<T>, ready: impl Fn(&State<T>) -> bool) {
        let (lock, signal) = &*worker.shared;
        let (state, _) = signal
            .wait_timeout_while(lock.lock().unwrap(), TIMEOUT, |s| !ready(s))
            .unwrap();
        assert!(ready(&state), "worker did not reach the expected state");
    }

    #[test]
    fn resize_during_blocked_acquisition_discards_before_the_next_generation() {
        let (started, requests) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (retired, drops) = mpsc::channel();
        let worker = Acquisition::new(
            (10, 20),
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::SurfaceColorSpace::Srgb,
            wgpu::PresentMode::Fifo,
            2,
            false,
            move |request| {
                started.send((request.generation, request.size)).unwrap();
                gate.recv().unwrap();
                Frame(request.generation, retired.clone())
            },
        )
        .unwrap();
        worker.prefetch();
        assert_eq!(requests.recv_timeout(TIMEOUT).unwrap(), (0, (10, 20)));
        worker.reconfigure(
            (30, 40),
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::SurfaceColorSpace::Srgb,
            wgpu::PresentMode::Fifo,
            2,
        );
        worker.reconfigure(
            (50, 60),
            wgpu::TextureFormat::Rgba16Float,
            wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
            wgpu::PresentMode::Mailbox,
            1,
        );
        for _ in 0..20 {
            assert!(worker.take_or_request().unwrap().is_none());
            worker.prefetch();
        }
        assert!(requests.try_recv().is_err());
        release.send(()).unwrap();
        assert_eq!(drops.recv_timeout(TIMEOUT).unwrap(), 0);

        assert!(worker.take_or_request().unwrap().is_none());
        assert_eq!(requests.recv_timeout(TIMEOUT).unwrap(), (2, (50, 60)));
        release.send(()).unwrap();
        wait_until(&worker, |s| matches!(s.phase, Phase::Ready(_)));
        let frame = worker.take_or_request().unwrap().unwrap();
        assert_eq!(frame.0, 2);
        assert!(requests.try_recv().is_err());
        drop(frame);
        assert_eq!(drops.recv_timeout(TIMEOUT).unwrap(), 2);
    }

    #[test]
    fn occlusion_releases_a_ready_drawable_and_waits_for_visible_demand() {
        let (started, requests) = mpsc::channel();
        let (retired, drops) = mpsc::channel();
        let worker = Acquisition::new(
            (10, 20),
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::SurfaceColorSpace::Srgb,
            wgpu::PresentMode::Fifo,
            2,
            true,
            move |r| {
                started.send(r.generation).unwrap();
                Frame(r.generation, retired.clone())
            },
        )
        .unwrap();
        worker.prefetch();
        assert!(worker.take_or_request().unwrap().is_none());
        assert!(requests.try_recv().is_err());
        worker.set_occluded(false);
        worker.prefetch();
        assert_eq!(requests.recv_timeout(TIMEOUT).unwrap(), 0);
        wait_until(&worker, |s| matches!(s.phase, Phase::Ready(_)));
        worker.set_occluded(true);
        assert_eq!(drops.recv_timeout(TIMEOUT).unwrap(), 0);
        assert!(worker.take_or_request().unwrap().is_none());
        worker.prefetch();
        assert!(requests.try_recv().is_err());
        worker.set_occluded(false);
        assert!(worker.take_or_request().unwrap().is_none());
        assert_eq!(requests.recv_timeout(TIMEOUT).unwrap(), 0);
    }

    #[test]
    fn dropping_a_blocked_worker_returns_before_acquisition_finishes() {
        let (started, requests) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (retired, drops) = mpsc::channel();
        let worker = Acquisition::new(
            (10, 20),
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::SurfaceColorSpace::Srgb,
            wgpu::PresentMode::Fifo,
            2,
            false,
            move |r| {
                started.send(r.generation).unwrap();
                gate.recv().unwrap();
                Frame(r.generation, retired.clone())
            },
        )
        .unwrap();
        worker.prefetch();
        assert_eq!(requests.recv_timeout(TIMEOUT).unwrap(), 0);
        let (dropped, done) = mpsc::channel();
        std::thread::spawn(move || {
            drop(worker);
            dropped.send(()).unwrap();
        });
        let stopped_without_waiting = done.recv_timeout(TIMEOUT);
        release.send(()).unwrap();
        stopped_without_waiting.unwrap();
        assert_eq!(drops.recv_timeout(TIMEOUT).unwrap(), 0);
        assert!(matches!(
            requests.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn acquisition_worker_failure_is_reported_to_the_caller() {
        let worker = Acquisition::new(
            (10, 20),
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::SurfaceColorSpace::Srgb,
            wgpu::PresentMode::Fifo,
            2,
            false,
            |_| -> () { panic!("injected acquisition failure") },
        )
        .unwrap();
        worker.prefetch();
        wait_until(&worker, |s| s.closed);
        assert!(matches!(
            worker.take_or_request(),
            Err(PresentError::Surface("acquisition worker stopped"))
        ));
    }
}
