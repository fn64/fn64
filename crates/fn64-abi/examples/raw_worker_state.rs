//! Sample a named fn64 renderer thread on macOS without suspending the game.
//! Usage: raw_worker_state PID THREAD_ID SECONDS > samples.csv

#[cfg(target_os = "macos")]
mod darwin {
    use std::io::{self, Write};
    use std::mem::{size_of, MaybeUninit};
    use std::time::{Duration, Instant};

    // sys/proc_info.h. libc exposes proc_threadinfo but omits its 64-bit ID selector.
    const PROC_PIDTHREADID64INFO: i32 = 15;

    fn raw_ns() -> io::Result<u64> {
        let mut time = MaybeUninit::uninit();
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, time.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let time = unsafe { time.assume_init() };
        Ok(time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64)
    }

    fn thread_info(pid: i32, tid: u64) -> io::Result<libc::proc_threadinfo> {
        let mut info = MaybeUninit::<libc::proc_threadinfo>::uninit();
        let size = size_of::<libc::proc_threadinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDTHREADID64INFO,
                tid,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if read <= 0 {
            return Err(io::Error::last_os_error());
        }
        if read != size {
            return Err(io::Error::other("incomplete proc_threadinfo record"));
        }
        Ok(unsafe { info.assume_init() })
    }

    pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        let [pid, tid, seconds] = args.as_slice() else {
            return Err("usage: raw_worker_state PID THREAD_ID SECONDS".into());
        };
        let pid: i32 = pid.parse()?;
        let tid: u64 = tid.parse()?;
        let seconds: u64 = seconds.parse()?;
        if pid <= 0 || tid == 0 || !(1..=600).contains(&seconds) {
            return Err(
                "expected positive process and thread IDs and a duration of 1–600 seconds".into(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut out = io::BufWriter::new(io::stdout().lock());
        writeln!(
            out,
            "pid,thread_id,clock,before_ns,after_ns,run_state,current_priority,base_priority"
        )?;
        let mut sampled = false;
        while Instant::now() < deadline {
            let before = raw_ns()?;
            let info = match thread_info(pid, tid) {
                Ok(info) => info,
                Err(e) if sampled && e.raw_os_error() == Some(libc::ESRCH) => break,
                Err(e) => return Err(e.into()),
            };
            let after = raw_ns()?;
            if !info
                .pth_name
                .starts_with(b"fn64-rdp\0".map(|b| b as libc::c_char).as_slice())
            {
                return Err("requested thread is not named fn64-rdp".into());
            }
            let state = match info.pth_run_state {
                libc::TH_STATE_RUNNING => "running",
                libc::TH_STATE_WAITING => "waiting",
                libc::TH_STATE_UNINTERRUPTIBLE => "uninterruptible",
                libc::TH_STATE_STOPPED => "stopped",
                libc::TH_STATE_HALTED => "halted",
                state => return Err(format!("unrecognized Darwin thread state {state}").into()),
            };
            writeln!(
                out,
                "{pid},{tid},CLOCK_MONOTONIC_RAW,{before},{after},{state},{},{}",
                info.pth_curpri, info.pth_priority
            )?;
            sampled = true;
            std::thread::sleep(Duration::from_millis(2));
        }
        out.flush()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    darwin::run()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("raw_worker_state requires macOS libproc");
    std::process::exit(1);
}
