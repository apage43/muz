//! Best-effort real-time scheduling for the desk's audio producer thread.
//!
//! The `mz-desk-engine` worker renders the graph into the ring the device callback drains.
//! In a live session it asks for `SCHED_FIFO` (with `SCHED_RESET_ON_FORK`, so threads it
//! starts do not inherit the policy) at [`DESIRED_PRIORITY`], or at the process's
//! `RLIMIT_RTPRIO` ceiling when that is lower. When the process may not use real-time
//! scheduling the thread keeps normal scheduling and the outcome says why; nothing is
//! retried behind the caller's back.

/// Requested `SCHED_FIFO` priority. Below the data threads of JACK and PipeWire clients
/// (which run in the 60s to 80s when the user's limits allow it), so the producer never
/// preempts the device callback it feeds.
pub const DESIRED_PRIORITY: i32 = 40;

/// Scheduling the audio producer thread ended up with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RealtimeScheduling {
    /// Not asked for: a silent session, or the thread has not started yet.
    #[default]
    NotRequested,
    /// The thread runs under `SCHED_FIFO` at this priority.
    Fifo { priority: i32 },
    /// Real-time scheduling was refused (`errno`, usually `EPERM`: no `CAP_SYS_NICE` and an
    /// `RLIMIT_RTPRIO` of 0); the thread keeps normal scheduling. `rlimit` is the soft
    /// `RLIMIT_RTPRIO` seen, `None` when unlimited or unreadable.
    Denied { errno: i32, rlimit: Option<u64> },
    /// The platform has no `SCHED_FIFO`.
    Unsupported,
}

/// Priorities to try, in order: the desired one, then the `RLIMIT_RTPRIO` ceiling when it
/// is lower but non-zero (an unprivileged process may use up to that ceiling).
pub fn candidate_priorities(desired: i32, rlimit: Option<u64>, min: i32, max: i32) -> Vec<i32> {
    let mut out = vec![desired.clamp(min, max)];
    if let Some(limit) = rlimit
        && limit > 0
        && (limit as i64) < i64::from(out[0])
    {
        out.push((limit as i32).clamp(min, max));
    }
    out
}

/// Try each candidate with `set` (which returns the `errno` of a refusal) and report the
/// first that succeeds, or the last refusal.
pub fn promote_with(
    candidates: &[i32],
    rlimit: Option<u64>,
    mut set: impl FnMut(i32) -> Result<(), i32>,
) -> RealtimeScheduling {
    let mut last_errno = 0;
    for &priority in candidates {
        match set(priority) {
            Ok(()) => return RealtimeScheduling::Fifo { priority },
            Err(errno) => last_errno = errno,
        }
    }
    RealtimeScheduling::Denied {
        errno: last_errno,
        rlimit,
    }
}

/// Put the calling thread under `SCHED_FIFO`, best effort.
#[cfg(target_os = "linux")]
pub fn promote_current_thread() -> RealtimeScheduling {
    // SAFETY: plain libc queries without pointers held past the call.
    let (min, max) = unsafe {
        (
            libc::sched_get_priority_min(libc::SCHED_FIFO),
            libc::sched_get_priority_max(libc::SCHED_FIFO),
        )
    };
    if min < 0 || max < min {
        return RealtimeScheduling::Unsupported;
    }
    let rlimit = rtprio_soft_limit();
    let candidates = candidate_priorities(DESIRED_PRIORITY, rlimit, min, max);
    promote_with(&candidates, rlimit, |priority| {
        let param = libc::sched_param {
            sched_priority: priority,
        };
        // SAFETY: `param` is valid for the call; pid 0 is the calling thread.
        let rc = unsafe {
            libc::sched_setscheduler(0, libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK, &param)
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
        }
    })
}

#[cfg(not(target_os = "linux"))]
pub fn promote_current_thread() -> RealtimeScheduling {
    RealtimeScheduling::Unsupported
}

/// Soft `RLIMIT_RTPRIO`, `None` when unlimited or unreadable.
#[cfg(target_os = "linux")]
fn rtprio_soft_limit() -> Option<u64> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `lim` is valid for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &mut lim) } != 0
        || lim.rlim_cur == libc::RLIM_INFINITY
    {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // `rlim_t` is not `u64` on every target
    let limit = lim.rlim_cur as u64;
    Some(limit)
}

/// The calling thread's scheduling policy, without the reset-on-fork flag.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn current_policy() -> i32 {
    // SAFETY: no pointers.
    unsafe { libc::sched_getscheduler(0) & !libc::SCHED_RESET_ON_FORK }
}
