use bitflags::bitflags;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    binding::{VsyncObserver, native_view::Target},
    frame::expired,
    native_terminal_view::NativeTerminalView,
    platform::post_task_to_ui,
    renderer::RenderOutcome,
};

use super::Renderer;

bitflags! {
    #[derive(Debug, PartialEq, Eq)]
    struct FrameState: u8 {
        const DIRTY = 0b01;
        const SCHEDULED = 0b10;
    }
}

impl Renderer {
    pub(crate) fn new(
        vsync: VsyncObserver,
        foreground: Arc<AtomicBool>,
        target: Option<Target<NativeTerminalView>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            vsync,
            foreground,
            target,
            active: AtomicBool::new(false),
            frame_state: FrameState::empty().bits().into(),
        })
    }

    pub(crate) fn set_active(self: &Arc<Self>, active: bool) {
        if self.active.swap(active, Ordering::AcqRel) != active && active {
            self.schedule_render();
        }
    }

    pub(crate) fn schedule_render(self: &Arc<Self>) {
        let previous = self
            .frame_state
            .fetch_or(FrameState::DIRTY.bits(), Ordering::AcqRel);
        if !FrameState::from_bits_retain(previous).contains(FrameState::SCHEDULED) {
            self.request_frame_if_dirty();
        }
    }

    fn can_render(&self) -> bool {
        self.active.load(Ordering::Acquire) && self.foreground.load(Ordering::Acquire)
    }

    fn request_frame_if_dirty(self: &Arc<Self>) {
        while self.can_render()
            && self
                .frame_state
                .compare_exchange(
                    FrameState::DIRTY.bits(),
                    FrameState::SCHEDULED.bits(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            let renderer = Arc::clone(self);
            if self
                .vsync
                .request_animation_frame(move |target| renderer.on_vsync(target))
            {
                return;
            }
            // Retry only if another update arrived while this request was in flight.
            let previous = self
                .frame_state
                .swap(FrameState::DIRTY.bits(), Ordering::AcqRel);
            if !FrameState::from_bits_retain(previous).contains(FrameState::DIRTY) {
                return;
            }
        }
    }

    fn on_vsync(self: &Arc<Self>, target: i64) {
        if !self.can_render() {
            // Preserve DIRTY for backgrounded or inactive frames;
            // request_frame_if_dirty will not reschedule while !can_render().
            self.finish_frame(RenderOutcome::Retry);
            return;
        }
        if target <= 0 {
            // Cancelled by the host or a stale observer: requeue only if an
            // update already set DIRTY so synchronous BTS cancellations cannot
            // recurse unboundedly before detach clears the observer.
            self.finish_frame(RenderOutcome::Idle);
            return;
        }
        if expired(target) {
            self.finish_frame(RenderOutcome::Retry);
            return;
        }
        let renderer = Arc::clone(self);
        post_task_to_ui(move || renderer.render_scheduled(target));
    }

    fn render_scheduled(self: &Arc<Self>, target: i64) {
        if !self.can_render() || expired(target) {
            self.finish_frame(RenderOutcome::Retry);
            return;
        }
        // This frame reads the current view and covers all updates up to here.
        // Updates arriving during the draw set DIRTY for the next frame.
        self.frame_state
            .fetch_and(!FrameState::DIRTY.bits(), Ordering::AcqRel);
        let mut outcome = RenderOutcome::Idle;
        if let Some(view) = &self.target
            && let Err(error) = view.dispatch(|view| {
                outcome = view.frame(target)?;
                Ok(())
            })
        {
            eprintln!("Terminal frame: {error:#}");
            outcome = RenderOutcome::Retry;
        }
        self.finish_frame(outcome);
    }

    fn finish_frame(self: &Arc<Self>, outcome: RenderOutcome) {
        if outcome == RenderOutcome::Retry {
            self.frame_state
                .fetch_or(FrameState::DIRTY.bits(), Ordering::Release);
        }
        let previous = self
            .frame_state
            .fetch_and(!FrameState::SCHEDULED.bits(), Ordering::AcqRel);
        if FrameState::from_bits_retain(previous).contains(FrameState::DIRTY) {
            self.request_frame_if_dirty();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(renderer: &Renderer) -> FrameState {
        FrameState::from_bits_retain(renderer.frame_state.load(Ordering::Acquire))
    }

    #[test]
    fn background_vsync_preserves_dirty_flag() {
        let foreground = Arc::new(AtomicBool::new(false));
        let renderer = Renderer::new(VsyncObserver::default(), Arc::clone(&foreground), None);
        renderer.set_active(true);

        // Simulate an in-flight VSync request that arrives or is cancelled
        // while backgrounded (!can_render()).
        renderer
            .frame_state
            .store(FrameState::SCHEDULED.bits(), Ordering::Release);
        renderer.on_vsync(0);
        assert_eq!(state(&renderer), FrameState::DIRTY);

        renderer
            .frame_state
            .store(FrameState::SCHEDULED.bits(), Ordering::Release);
        renderer.on_vsync(i64::MAX);
        assert_eq!(state(&renderer), FrameState::DIRTY);
    }

    #[test]
    fn cancelled_vsync_while_active_finishes_idle_without_requeuing() {
        let foreground = Arc::new(AtomicBool::new(true));
        let renderer = Renderer::new(VsyncObserver::default(), Arc::clone(&foreground), None);
        renderer.active.store(true, Ordering::Release);

        // Without a concurrent update, cancellation clears SCHEDULED without
        // setting DIRTY so synchronous host cancellations cannot recurse.
        renderer
            .frame_state
            .store(FrameState::SCHEDULED.bits(), Ordering::Release);
        renderer.on_vsync(0);
        assert_eq!(state(&renderer), FrameState::empty());

        // If an update already marked DIRTY while the cancelled request was in
        // flight, DIRTY is preserved when the observer is detached.
        renderer.frame_state.store(
            (FrameState::SCHEDULED | FrameState::DIRTY).bits(),
            Ordering::Release,
        );
        renderer.on_vsync(0);
        assert_eq!(state(&renderer), FrameState::DIRTY);
    }

    #[test]
    fn finish_frame_clears_dirty_on_idle_and_preserves_it_on_retry() {
        let renderer = Renderer::new(
            VsyncObserver::default(),
            Arc::new(AtomicBool::new(false)),
            None,
        );
        renderer
            .frame_state
            .store(FrameState::SCHEDULED.bits(), Ordering::Release);
        renderer.finish_frame(RenderOutcome::Idle);
        assert_eq!(state(&renderer), FrameState::empty());

        renderer
            .frame_state
            .store(FrameState::SCHEDULED.bits(), Ordering::Release);
        renderer.finish_frame(RenderOutcome::Retry);
        assert_eq!(state(&renderer), FrameState::DIRTY);
    }
}
