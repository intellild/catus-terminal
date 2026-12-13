//! One lazily initialized GPU/atlas context, with UI-thread drawing state per native element.
mod scheduler;
use crate::{
    binding::{VsyncObserver, native_view::Target},
    native_terminal_view::NativeTerminalView,
};
use crate::{
    frame::Viewport,
    terminal_core::grid::GridSnapshot,
    text::{GlyphRenderer, SharedGlyphs},
};
use anyhow::{Context, Result, anyhow};
use once_cell::sync::OnceCell;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU8},
};

// A failed device/pipeline initialization must not be cached for the process:
// a transient Metal failure on the first frame would otherwise keep the
// terminal blank until the app restarts. Retry on the next renderer request.
static GPU: OnceCell<GpuContext> = OnceCell::new();

/// Coalesces grid/state changes into one VSync-synchronized render.
pub(crate) struct Renderer {
    vsync: VsyncObserver,
    foreground: Arc<AtomicBool>,
    target: Option<Target<NativeTerminalView>>,
    active: AtomicBool,
    /// Tracks pending updates and the single in-flight VSync/UI callback.
    frame_state: AtomicU8,
}

struct GpuContext {
    device: wgpu::Device,
    queue: wgpu::Queue,
    // Keep atlas mutation, upload submission and GPU completion in one transaction.
    // A second view must never see a glyph whose upload is still unsubmitted.
    glyphs: Mutex<SharedGlyphs>,
}
impl GpuContext {
    fn new() -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: crate::platform::GPU_BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
            .context("Request terminal GPU adapter")?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Catus shared terminal GPU"),
            ..Default::default()
        }))
        .context("Create shared terminal GPU device")?;
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let glyphs = SharedGlyphs::new(&device)?;
        if let Some(error) = pollster::block_on(validation.pop()) {
            return Err(error.into());
        }
        Ok(Self {
            device,
            queue,
            glyphs: Mutex::new(glyphs),
        })
    }
    fn try_glyphs(&self) -> Result<Option<MutexGuard<'_, SharedGlyphs>>> {
        match self.glyphs.try_lock() {
            Ok(shared) => Ok(Some(shared)),
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                Err(anyhow!("Shared glyph cache lock poisoned"))
            }
        }
    }
}

#[derive(PartialEq)]
struct RenderedGrid {
    revision: u64,
    viewport: Viewport,
    generation: u64,
}

/// Mutable instance buffers and the last frame belong to the element's UI thread.
#[derive(Default)]
pub(crate) struct DrawState {
    glyphs: GlyphRenderer,
    rendered_grid: Option<RenderedGrid>,
}

impl DrawState {
    pub(crate) fn invalidate(&mut self) {
        self.rendered_grid = None;
    }
}

/// A single borrow of the element's drawing state while preparing or painting a frame.
pub(crate) struct GridPainter<'a> {
    gpu: &'static GpuContext,
    state: &'a mut DrawState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderOutcome {
    Presented,
    Idle,
    Retry,
}

/// A prepared frame owns its snapshot, so presentation never borrows the element's content.
pub(crate) struct PreparedFrame<'a> {
    painter: GridPainter<'a>,
    pub(crate) viewport: Viewport,
    snapshot: GridSnapshot,
    deadline: i64,
}
impl PreparedFrame<'_> {
    pub(crate) fn insertion_point(&self) -> (usize, usize) {
        self.snapshot.insertion_point.unwrap_or_default()
    }
    pub(crate) fn draw(
        &mut self,
        origin: crate::text::TargetOrigin,
        texture: impl FnOnce(&wgpu::Device, &Viewport) -> Result<wgpu::Texture>,
    ) -> Result<bool> {
        let viewport = &self.viewport;
        self.painter.render_grid_with_origin(
            viewport,
            &self.snapshot,
            self.deadline,
            origin,
            |device| texture(device, viewport),
        )
    }
    pub(crate) fn expired(&self) -> bool {
        crate::frame::expired(self.deadline)
    }
}

pub(crate) enum FramePreparation<'a> {
    Ready(PreparedFrame<'a>),
    Idle,
    Deferred,
}

impl Renderer {
    pub(crate) fn prepare_frame<'a>(
        &self,
        drawing: &'a mut DrawState,
        content: &crate::terminal_content::TerminalContent,
        viewport: Viewport,
        deadline: i64,
    ) -> Result<FramePreparation<'a>> {
        if crate::frame::expired(deadline) {
            return Ok(FramePreparation::Deferred);
        }
        let Some(revision) = content.session.try_revision()? else {
            return Ok(FramePreparation::Deferred);
        };
        let painter = self.painter(drawing)?;
        match painter.try_needs_grid(revision, &viewport)? {
            Some(true) => (),
            Some(false) => return Ok(FramePreparation::Idle),
            None => return Ok(FramePreparation::Deferred),
        }
        let Some(snapshot) = content.try_snapshot()? else {
            return Ok(FramePreparation::Deferred);
        };
        Ok(FramePreparation::Ready(PreparedFrame {
            painter,
            viewport,
            snapshot,
            deadline,
        }))
    }

    pub(crate) fn try_measure_cells(
        &self,
        viewport: &Viewport,
    ) -> Result<Option<crate::frame::CellLayout>> {
        let gpu = GPU.get_or_try_init(GpuContext::new)?;
        let Some(mut shared) = gpu.try_glyphs()? else {
            return Ok(None);
        };
        GlyphRenderer::measure_cells(&mut shared, viewport).map(Some)
    }
    pub(crate) fn painter<'a>(&self, state: &'a mut DrawState) -> Result<GridPainter<'a>> {
        Ok(GridPainter {
            gpu: GPU.get_or_try_init(GpuContext::new)?,
            state,
        })
    }
}

impl GridPainter<'_> {
    pub(crate) fn try_needs_grid(
        &self,
        revision: u64,
        viewport: &Viewport,
    ) -> Result<Option<bool>> {
        Ok(self.gpu.try_glyphs()?.map(|shared| {
            self.state.rendered_grid
                != Some(RenderedGrid {
                    revision,
                    viewport: *viewport,
                    generation: shared.cache.atlas.generation(),
                })
        }))
    }

    // The platform adapter supplies the texture only after idle/busy and glyph
    // atlas upload checks. Submitted GPU work completes before returning a
    // borrowed native target.
    pub(crate) fn render_grid_with_origin(
        &mut self,
        viewport: &Viewport,
        grid: &GridSnapshot,
        deadline: i64,
        origin: crate::text::TargetOrigin,
        prepare_target: impl FnOnce(&wgpu::Device) -> Result<wgpu::Texture>,
    ) -> Result<bool> {
        self.render_grid_with_expiry(
            viewport,
            grid,
            || crate::frame::expired(deadline),
            origin,
            prepare_target,
        )
    }

    fn render_grid_with_expiry(
        &mut self,
        viewport: &Viewport,
        grid: &GridSnapshot,
        mut is_expired: impl FnMut() -> bool,
        origin: crate::text::TargetOrigin,
        prepare_target: impl FnOnce(&wgpu::Device) -> Result<wgpu::Texture>,
    ) -> Result<bool> {
        self.state.glyphs.origin = origin;
        if is_expired() {
            return Ok(false);
        }
        let Viewport { width, height, .. } = *viewport;
        if width == 0
            || height == 0
            || width > self.gpu.device.limits().max_texture_dimension_2d
            || height > self.gpu.device.limits().max_texture_dimension_2d
        {
            return Err(anyhow!("Invalid terminal texture dimensions"));
        }
        viewport.font_pixels()?;
        let gpu = self.gpu;
        let Some(mut shared) = gpu.try_glyphs()? else {
            return Ok(false);
        };
        if is_expired() {
            return Ok(false);
        }

        // Rasterize and commit any missing glyphs before acquiring a borrowed
        // platform drawable. Hold the shared glyph lock through upload,
        // submission and GPU completion so no other view observes unsubmitted
        // atlas data. If cold rasterization exceeds this frame's deadline, the
        // completed uploads remain valid for the next VSync instead of clearing
        // the atlas and livelocking.
        let uploads_before = shared.cache.atlas.uploads();
        let upload_validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut upload_encoder = gpu.device.create_command_encoder(&Default::default());
        let mut upload_error = None;
        let prepared = match self.state.glyphs.prepare_grid(
            &gpu.device,
            &mut upload_encoder,
            &mut shared,
            viewport,
            grid,
        ) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                upload_error = Some(error);
                None
            }
        };
        let uploads_added = shared.cache.atlas.uploads() != uploads_before;
        if upload_error.is_none() && uploads_added {
            let submission = gpu.queue.submit([upload_encoder.finish()]);
            if let Err(error) = gpu
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: None,
                })
                .context("Wait for terminal glyph upload")
            {
                upload_error = Some(error);
            }
        }
        if let Some(error) = pollster::block_on(upload_validation.pop()) {
            upload_error.get_or_insert_with(|| error.into());
        }
        if let Some(error) = upload_error {
            // Invalidate all views after dropping uploads that may not have completed.
            shared.clear();
            return Err(error);
        }
        let prepared = prepared.expect("Checked upload_error is None");
        if is_expired() {
            self.state.rendered_grid = None;
            return Ok(false);
        }

        let texture = prepare_target(&gpu.device)?;
        if is_expired() {
            self.state.rendered_grid = None;
            return Ok(false);
        }
        let target = texture.create_view(&Default::default());
        let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        let mut result = self.state.glyphs.draw_prepared(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &target,
            &mut shared,
            prepared,
        );
        let expired_before_submit = is_expired();
        if result.is_ok() && !expired_before_submit {
            let submission = gpu.queue.submit([encoder.finish()]);
            // Lynx may swap the borrowed double buffer only after GPU writes finish.
            result = gpu
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    // A frame deadline cannot cancel submitted GPU writes to a borrowed buffer.
                    timeout: None,
                })
                .map(|_| ())
                .context("Wait for terminal GPU submission");
        }
        if let Some(error) = pollster::block_on(validation.pop()) {
            result = Err(error.into());
        }
        if let Err(error) = result {
            shared.clear();
            return Err(error);
        }
        if expired_before_submit || is_expired() {
            // Submitted GPU work has finished (or was never submitted), so the
            // borrowed buffer is safe, but it is too late to present.
            self.state.rendered_grid = None;
            return Ok(false);
        }
        self.state.rendered_grid = Some(RenderedGrid {
            revision: grid.revision,
            viewport: *viewport,
            generation: shared.cache.atlas.generation(),
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_core::grid::{BACKGROUND, DisplayCell, FOREGROUND, GridSize};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn sample_viewport() -> Viewport {
        Viewport {
            width: 320,
            height: 160,
            pixel_ratio: 2.0,
        }
    }

    fn sample_grid(revision: u64, text: &str) -> GridSnapshot {
        let cells = text
            .chars()
            .enumerate()
            .map(|(column, ch)| DisplayCell {
                row: 0,
                column,
                characters: vec![ch],
                foreground: FOREGROUND,
                background: BACKGROUND,
                bold: false,
                wide: false,
                underline: false,
                strikeout: false,
            })
            .collect();
        GridSnapshot {
            size: GridSize::new(40, 10),
            revision,
            cells,
            cursor: None,
            insertion_point: Some((0, text.chars().count())),
            background: BACKGROUND,
        }
    }

    fn offscreen_target(device: &wgpu::Device, viewport: &Viewport) -> Result<wgpu::Texture> {
        Ok(device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Unit test terminal render target"),
            size: wgpu::Extent3d {
                width: viewport.width,
                height: viewport.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        }))
    }

    #[test]
    fn cold_glyph_upload_expiry_keeps_atlas_and_skips_target_acquisition() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let renderer = Renderer::new(
            VsyncObserver::default(),
            Arc::new(AtomicBool::new(true)),
            None,
        );
        let mut draw_state = DrawState::default();
        let viewport = sample_viewport();
        let grid = sample_grid(1, "~ $SHELL abcXYZ0123");

        let gpu = GPU.get_or_try_init(GpuContext::new).expect("init GPU");
        let generation_before = {
            let mut shared = gpu.glyphs.lock().unwrap();
            shared.clear();
            shared.cache.atlas.generation()
        };

        // Checks 1 (entry) and 2 (after lock) pass; check 3 (after glyph upload) expires.
        let checks = AtomicUsize::new(0);
        let target_acquired = AtomicBool::new(false);
        let mut painter = renderer.painter(&mut draw_state).expect("painter");
        let presented = painter
            .render_grid_with_expiry(
                &viewport,
                &grid,
                || checks.fetch_add(1, Ordering::Relaxed) >= 2,
                crate::text::TargetOrigin::TopLeft,
                |device| {
                    target_acquired.store(true, Ordering::Relaxed);
                    offscreen_target(device, &viewport)
                },
            )
            .expect("cold frame upload");

        assert!(!presented, "expired frame must not present");
        assert!(
            !target_acquired.load(Ordering::Relaxed),
            "expired glyph upload must drop before acquiring a target drawable"
        );

        let (generation_after, cached_glyphs, uploads_after_cold) = {
            let shared = gpu.glyphs.lock().unwrap();
            (
                shared.cache.atlas.generation(),
                shared.cache.len(),
                shared.cache.atlas.uploads(),
            )
        };
        assert_eq!(
            generation_after, generation_before,
            "cold glyph upload timeout must not clear the shared atlas"
        );
        assert!(cached_glyphs > 0, "cold glyphs should remain cached");
        assert!(uploads_after_cold > 0, "cold frame should upload glyphs");
        assert_eq!(
            painter.try_needs_grid(grid.revision, &viewport).unwrap(),
            Some(true),
            "dropped frame must remain dirty for retry"
        );

        // Retry frame hits the warm atlas with zero new uploads and presents cleanly.
        let presented = painter
            .render_grid_with_expiry(
                &viewport,
                &grid,
                || false,
                crate::text::TargetOrigin::TopLeft,
                |device| {
                    target_acquired.store(true, Ordering::Relaxed);
                    offscreen_target(device, &viewport)
                },
            )
            .expect("retry frame");

        assert!(presented);
        assert!(target_acquired.load(Ordering::Relaxed));
        assert_eq!(
            gpu.glyphs.lock().unwrap().cache.atlas.uploads(),
            uploads_after_cold,
            "retry should reuse cached glyphs without re-uploading"
        );
        assert_eq!(
            painter.try_needs_grid(grid.revision, &viewport).unwrap(),
            Some(false)
        );
    }

    #[test]
    fn post_target_expiry_keeps_atlas_and_leaves_grid_dirty() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let renderer = Renderer::new(
            VsyncObserver::default(),
            Arc::new(AtomicBool::new(true)),
            None,
        );
        let mut draw_state = DrawState::default();
        let viewport = sample_viewport();
        let grid = sample_grid(2, "prompt>");

        let gpu = GPU.get_or_try_init(GpuContext::new).expect("init GPU");
        let generation_before = gpu.glyphs.lock().unwrap().cache.atlas.generation();

        // Expire right after target acquisition (check #4 = index 3).
        let checks = AtomicUsize::new(0);
        let mut painter = renderer.painter(&mut draw_state).expect("painter");
        let presented = painter
            .render_grid_with_expiry(
                &viewport,
                &grid,
                || checks.fetch_add(1, Ordering::Relaxed) >= 3,
                crate::text::TargetOrigin::TopLeft,
                |device| offscreen_target(device, &viewport),
            )
            .expect("post-target expiry");

        assert!(!presented);
        assert_eq!(
            gpu.glyphs.lock().unwrap().cache.atlas.generation(),
            generation_before,
            "post-target expiry must not invalidate the shared atlas"
        );
        assert_eq!(
            painter.try_needs_grid(grid.revision, &viewport).unwrap(),
            Some(true)
        );
    }
}
