//! Lynx/AppKit host adaptation; the shared element never handles OS pointers.
use super::input_view::InputEvent;
use super::terminal::ffi::NativeMouseEvent;
use super::view::{MacTerminalView, create_mac_terminal_view};
use crate::native_terminal_view::NativeTerminalView;
use crate::{
    binding::native_view::{Handle, MotionEvent, Target},
    binding::types::{MotionKind, SignalKind},
    binding::{extension::LynxView, host},
    renderer::{PreparedFrame, RenderOutcome},
};
use anyhow::Result;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(crate) fn create_terminal_platform(
    lynx_view: Arc<AtomicUsize>,
    handle: Handle,
    target: Target<NativeTerminalView>,
) -> Result<Box<MacTerminalView>> {
    let raw_view = lynx_view.load(Ordering::Acquire) as *mut LynxView;
    // SAFETY: Native view factories run on UI while their Lynx view is alive.
    let parent = if raw_view.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { host::native_window(raw_view) }
    };
    unsafe {
        create_mac_terminal_view(
            parent as usize,
            move || {
                let _ = handle.request_focus();
            },
            move |handler, opaque| {
                let view = lynx_view.load(Ordering::Acquire) as *mut LynxView;
                if !view.is_null() {
                    host::register_ime_handler(view, handler as *mut _, opaque as *mut _);
                }
            },
            move |event| target.dispatch(|element| element.platform_event(event)),
        )
    }
}
impl MacTerminalView {
    pub(crate) fn present(
        &self,
        handle: &Handle,
        frame: &mut PreparedFrame<'_>,
    ) -> Result<RenderOutcome> {
        if self.uses_osr() {
            self.present_osr(handle, frame)
        } else {
            self.present_native(frame)
        }
    }
    pub(crate) fn motion_event(&self, handle: &Handle, event: &MotionEvent) -> Result<()> {
        if event.kind == MotionKind::Down {
            handle.request_focus()?;
            self.focus();
        }
        if !self.uses_osr() {
            return Ok(());
        }
        let kind = if event.signal == SignalKind::Scroll || event.kind == MotionKind::PanZoomUpdate
        {
            4
        } else {
            match event.kind {
                MotionKind::Down => 1,
                MotionKind::Up => 2,
                MotionKind::Move | MotionKind::Hover => 3,
                MotionKind::Cancel => 5,
                _ => return Ok(()),
            }
        };
        self.motion(&NativeMouseEvent {
            kind,
            x: event.x,
            y: event.y,
            wheel: -f64::from(event.delta_y),
            precise: true,
            buttons: event.buttons,
            shift: event.shift,
            control: event.control,
            alt: event.alt,
            clicks: 0,
        });
        Ok(())
    }
}

impl NativeTerminalView {
    fn platform_event(&self, event: InputEvent) -> Result<()> {
        if matches!(event, InputEvent::Redraw) {
            self.invalidate_frame();
            return Ok(());
        }
        let Ok(session) = self.session() else {
            return Ok(());
        };
        match event {
            InputEvent::Redraw => unreachable!(),
            InputEvent::Preedit(text) => self.set_preedit(text),
            InputEvent::Text(text) => session.write(text.into_bytes())?,
            InputEvent::Paste(text) => session.paste(&text)?,
            InputEvent::Key { key, control, alt } => session.key(&key, control, alt)?,
            InputEvent::Mouse(event) => {
                self.mouse
                    .borrow_mut()
                    .input(&session, self.cell_geometry(), &event)?;
            }
            InputEvent::Copy => {
                if let Some(text) = session.selected_text() {
                    let board = objc2_app_kit::NSPasteboard::generalPasteboard();
                    board.clearContents();
                    unsafe {
                        board.setString_forType(
                            &objc2_foundation::NSString::from_str(&text),
                            objc2_app_kit::NSPasteboardTypeString,
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
