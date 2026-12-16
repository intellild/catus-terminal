//! Safe wrapper around the host's borrowed VSync observer.
//!
//! The raw observer and module are private to the binding module. Callers only
//! see a cloneable handle and a safe `request_animation_frame` method.
use super::ffi;
use std::{
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

type RawModule = ffi::lynx_extension_module_t;
type RawObserver = ffi::lynx_vsync_observer_t;

const MIN_FRAME_PERIOD_NS: i128 = 4_000_000;
const MAX_FRAME_PERIOD_NS: i128 = 50_000_000;

struct State {
    module: *mut RawModule,
    observer: *mut RawObserver,
    /// Bumped on every attach/detach/shutdown so queued start tasks cannot use
    /// a stale observer.
    epoch: u64,
}

// SAFETY: Raw Lynx pointers are only dereferenced on their owning threads
// (module while synchronized with shutdown; observer on BTS while epoch matches).
unsafe impl Send for State {}

struct Inner {
    state: Mutex<State>,
    next_id: AtomicUsize,
}

/// Cloneable safe handle to the current runtime's VSync observer.
pub struct VsyncObserver {
    inner: Arc<Inner>,
}

impl Clone for VsyncObserver {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Default for VsyncObserver {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    module: ptr::null_mut(),
                    observer: ptr::null_mut(),
                    epoch: 0,
                }),
                next_id: AtomicUsize::new(1),
            }),
        }
    }
}

impl VsyncObserver {
    pub(super) fn set_module(&self, module: *mut RawModule) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.module = module;
    }

    pub(super) fn attach(&self, observer: *mut RawObserver) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        state.observer = observer;
    }

    pub(super) fn detach(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        state.observer = ptr::null_mut();
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        state.observer = ptr::null_mut();
        state.module = ptr::null_mut();
    }

    /// Request one callback on the next VSync. The callback runs on BTS.
    /// Returns `false` when the runtime is detached.
    pub fn request_animation_frame(&self, callback: impl Fn(i64) + Send + Sync + 'static) -> bool {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.module.is_null() || state.observer.is_null() {
            return false;
        }
        let module = state.module;
        let observer = state.observer;
        let epoch = state.epoch;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let request = Box::new(Request {
            inner: Arc::clone(&self.inner),
            observer,
            epoch,
            id,
            callback: Box::new(callback),
        });
        let data = Box::into_raw(request) as *mut c_void;
        // SAFETY: Holding `state` prevents `on_destroy`/`finalize` from clearing
        // and releasing `module` while `is_running_on_bts_thread` / `post_task_to_runtime`
        // use it. When already on BTS, drop the lock before calling `start_request`
        // so synchronous host hooks cannot deadlock on re-entry.
        let on_bts = unsafe { ffi::lynx_extension_module_is_running_on_bts_thread(module) };
        if on_bts {
            drop(state);
            unsafe {
                start_request(data);
            }
        } else {
            unsafe {
                post_task_to_runtime(module, start_request, data);
            }
        }
        true
    }
}

struct Request {
    inner: Arc<Inner>,
    observer: *mut RawObserver,
    epoch: u64,
    id: usize,
    callback: Box<dyn Fn(i64) + Send + Sync>,
}

unsafe fn post_task_to_runtime(
    module: *mut RawModule,
    task: unsafe extern "C" fn(*mut c_void),
    data: *mut c_void,
) {
    unsafe {
        ffi::lynx_extension_module_post_task_to_runtime(module, Some(task), data);
    }
}

unsafe extern "C" fn start_request(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: every path that schedules start_request transfers one Box.
        let request = unsafe { Box::from_raw(data.cast::<Request>()) };
        let observer = {
            let state = request
                .inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.observer.is_null()
                || state.observer != request.observer
                || state.epoch != request.epoch
            {
                ptr::null_mut()
            } else {
                state.observer
            }
        };
        if observer.is_null() {
            // Release the renderer's in-flight request just as a host cancellation does.
            (request.callback)(0);
            return;
        }
        let id = request.id;
        let data = Box::into_raw(request) as *mut c_void;
        // SAFETY: the observer still matches the epoch captured at request time on BTS.
        unsafe {
            ffi::lynx_vsync_observer_request_animation_frame(observer, id, Some(on_frame), data);
        }
    }));
}

fn normalize_deadline(start: i64, target: i64, now: i64) -> i64 {
    if target <= 0 || start <= 0 || target <= start {
        return target;
    }
    let period =
        (i128::from(target) - i128::from(start)).clamp(MIN_FRAME_PERIOD_NS, MAX_FRAME_PERIOD_NS);
    let min_headroom = period / 2;
    let remaining = i128::from(target) - i128::from(now);
    if remaining >= min_headroom {
        return target;
    }
    // On macOS ProMotion, CADisplayLink callbacks frequently arrive near or
    // slightly past `targetTimestamp` when paused/resumed per one-shot request.
    // Advance along the display's VSync grid to the next reachable target so
    // frames are not dropped in a livelock; genuine UI-thread stalls still
    // expire after posting to the main queue.
    let deficit = min_headroom - remaining;
    let steps = (deficit - 1) / period + 1;
    (i128::from(target) + steps * period).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

unsafe extern "C" fn on_frame(data: *mut c_void, start: i64, target: i64) {
    if data.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the host invokes this once per request with its user_data.
        let request = unsafe { Box::from_raw(data.cast::<Request>()) };
        let deadline = normalize_deadline(start, target, crate::platform::monotonic_now_ns());
        (request.callback)(deadline);
    }));
}

#[cfg(test)]
mod tests {
    use super::normalize_deadline;

    #[test]
    fn preserves_in_budget_targets_for_120hz_and_60hz() {
        let period_120 = 8_333_333;
        let start = 4_664_431_794_377_208;
        let target = start + period_120;
        assert_eq!(normalize_deadline(start, target, start + 100_000), target);
        assert_eq!(
            normalize_deadline(start, target, target - period_120 / 2),
            target
        );

        let period_60 = 16_666_667;
        let target_60 = start + period_60;
        assert_eq!(
            normalize_deadline(start, target_60, start + 1_000_000),
            target_60
        );
    }

    #[test]
    fn advances_late_display_link_callbacks_along_vsync_grid() {
        let period = 8_333_333;
        let start = 4_664_439_440_253_000;
        let target = start + period;

        // Arriving 39µs before target or 17µs past target (observed on macOS 120Hz ProMotion).
        for now in [target - 39_000, target, target + 17_000] {
            let deadline = normalize_deadline(start, target, now);
            assert_eq!(deadline, target + period);
            let remaining = deadline - now;
            assert!(remaining >= period / 2 && remaining < period + period / 2);
        }

        // Arriving multiple VSync periods late advances by whole periods.
        let very_late = target + 2 * period + 1_000_000;
        let deadline = normalize_deadline(start, target, very_late);
        assert_eq!(deadline, target + 3 * period);
        assert!(deadline - very_late >= period / 2);
    }

    #[test]
    fn passes_through_cancellations_invalid_intervals_and_extremes() {
        assert_eq!(normalize_deadline(0, 0, 1_000_000), 0);
        assert_eq!(normalize_deadline(0, 1, 1_000_000), 1);
        assert_eq!(normalize_deadline(100, 100, 50), 100);
        assert_eq!(normalize_deadline(100, 50, 50), 50);
        assert_eq!(
            normalize_deadline(i64::MAX - 8_333_333, i64::MAX, i64::MAX),
            i64::MAX
        );
    }
}
