//! Background layout worker and van Wijk hierarchical parabolic cushion
//! rasterizer for the interactive treemap.
//!
//! Keeps the egui UI thread responsive at 60 FPS during window resizing,
//! zooming, and multi-million-node scans by offloading Squarified layout and
//! RGBA cushion shading onto a dedicated latest-wins background thread (with
//! synchronous inline fallback on `wasm32`).

use std::sync::Arc;

use eframe::egui::{Color32, ColorImage, Rect};

use super::treemap::{TreemapBlock, TreemapStyle, compute_blocks_for_rect};
use crate::arena::FileArenaSnapshot;

/// Maximum raster dimension along either axis to bound texture upload cost
/// while preserving exact aspect ratio.
const MAX_RASTER_DIM: f32 = 2560.0;

/// Accumulated 2D quadratic surface coefficients for van Wijk cushion shading:
/// `z(x, y) = ax * x^2 + bx * x + ay * y^2 + by * y + const`.
#[derive(Debug, Default, Clone, Copy)]
pub struct CushionSurface {
    pub ax: f32,
    pub bx: f32,
    pub ay: f32,
    pub by: f32,
}

impl CushionSurface {
    /// Adds one hierarchical parabolic ridge across `rect` with peak height `height`.
    #[inline]
    pub fn add_ridge(&mut self, rect: Rect, height: f32) {
        let w = rect.width();
        if w > 1e-3 {
            let k = 4.0 * height / (w * w);
            self.ax -= k;
            self.bx = k.mul_add(rect.min.x + rect.max.x, self.bx);
        }
        let h = rect.height();
        if h > 1e-3 {
            let k = 4.0 * height / (h * h);
            self.ay -= k;
            self.by = k.mul_add(rect.min.y + rect.max.y, self.by);
        }
    }

    /// Evaluates directional Phong/Lambert shading intensity at world point `(x, y)`.
    #[inline]
    #[must_use]
    pub fn shade_at(&self, x: f32, y: f32) -> f32 {
        // Directional light from upper-left front, pre-normalized.
        const LX: f32 = -0.350_07;
        const LY: f32 = -0.350_07;
        const LZ: f32 = 0.868_74;
        const AMBIENT: f32 = 0.28;
        const DIFFUSE: f32 = 0.86;

        let nx = -(2.0 * self.ax).mul_add(x, self.bx);
        let ny = -(2.0 * self.ay).mul_add(y, self.by);
        let inv_len = ny.mul_add(ny, nx.mul_add(nx, 1.0)).sqrt().recip();
        let dot = (nx.mul_add(LX, ny.mul_add(LY, LZ)) * inv_len).max(0.0);
        DIFFUSE.mul_add(dot, AMBIENT).clamp(0.0, 1.35)
    }
}

/// Rasterizes all `blocks` within `bounds` into a van Wijk parabolic cushion
/// RGBA `ColorImage`, preserving exact aspect ratio.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn rasterize_cushion_hq(
    bounds: Rect,
    blocks: &[TreemapBlock],
    draw_borders: bool,
) -> Option<ColorImage> {
    let bw = bounds.width();
    let bh = bounds.height();
    if bw < 1.0 || bh < 1.0 {
        return None;
    }

    // Preserve aspect ratio when clamping extreme high-DPI viewports.
    let scale = if bw > MAX_RASTER_DIM || bh > MAX_RASTER_DIM {
        (MAX_RASTER_DIM / bw).min(MAX_RASTER_DIM / bh)
    } else {
        1.0
    };
    let img_w = ((bw * scale).round() as usize).max(1);
    let img_h = ((bh * scale).round() as usize).max(1);
    let inv_scale = 1.0 / scale;

    let mut pixels = vec![Color32::BLACK; img_w.saturating_mul(img_h)];
    let border_color = crate::colors::get_treemap_border_color();

    for block in blocks {
        let rel_min_x = (block.rect.min.x - bounds.min.x) * scale;
        let rel_min_y = (block.rect.min.y - bounds.min.y) * scale;
        let rel_max_x = (block.rect.max.x - bounds.min.x) * scale;
        let rel_max_y = (block.rect.max.y - bounds.min.y) * scale;

        let x0 = (rel_min_x.floor().max(0.0) as usize).min(img_w);
        let y0 = (rel_min_y.floor().max(0.0) as usize).min(img_h);
        let x1 = (rel_max_x.ceil().max(0.0) as usize).min(img_w);
        let y1 = (rel_max_y.ceil().max(0.0) as usize).min(img_h);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        let has_border = draw_borders && (x1 - x0) > 2 && (y1 - y0) > 2;
        let base_r = f32::from(block.color.r());
        let base_g = f32::from(block.color.g());
        let base_b = f32::from(block.color.b());
        let base_a = block.color.a();

        for py in y0..y1 {
            let wy = (py as f32 + 0.5).mul_add(inv_scale, bounds.min.y);
            let row_start = py * img_w;
            let is_y_border = has_border && (py == y0 || py + 1 == y1);
            for px in x0..x1 {
                if is_y_border || (has_border && (px == x0 || px + 1 == x1)) {
                    pixels[row_start + px] = border_color;
                    continue;
                }
                let wx = (px as f32 + 0.5).mul_add(inv_scale, bounds.min.x);
                let intensity = block.surface.shade_at(wx, wy);
                pixels[row_start + px] = Color32::from_rgba_unmultiplied(
                    (base_r * intensity).clamp(0.0, 255.0) as u8,
                    (base_g * intensity).clamp(0.0, 255.0) as u8,
                    (base_b * intensity).clamp(0.0, 255.0) as u8,
                    base_a,
                );
            }
        }
    }

    Some(ColorImage {
        size: [img_w, img_h],
        source_size: eframe::egui::vec2(img_w as f32, img_h as f32),
        pixels,
    })
}

/// Request payload dispatched to the treemap background worker.
pub struct TreemapJobRequest {
    pub generation: u64,
    pub snapshot: Arc<FileArenaSnapshot>,
    pub snapshot_ptr: usize,
    pub rect: Rect,
    pub zoom_root: u32,
    pub use_allocated: bool,
    pub style: TreemapStyle,
    pub draw_borders: bool,
    pub egui_ctx: eframe::egui::Context,
}

/// Completed layout + optional van Wijk RGBA raster returned to the UI thread.
pub struct TreemapJobResult {
    pub generation: u64,
    pub snapshot_ptr: usize,
    pub rect: Rect,
    pub zoom_root: u32,
    pub use_allocated: bool,
    pub style: TreemapStyle,
    pub draw_borders: bool,
    pub blocks: Vec<TreemapBlock>,
    pub raster: Option<ColorImage>,
}

fn execute_job(req: &TreemapJobRequest) -> TreemapJobResult {
    let blocks = compute_blocks_for_rect(
        &req.snapshot,
        req.zoom_root,
        req.rect,
        req.use_allocated,
    );
    let raster = if req.style == TreemapStyle::CushionHq {
        rasterize_cushion_hq(req.rect, &blocks, req.draw_borders)
    } else {
        None
    };
    TreemapJobResult {
        generation: req.generation,
        snapshot_ptr: req.snapshot_ptr,
        rect: req.rect,
        zoom_root: req.zoom_root,
        use_allocated: req.use_allocated,
        style: req.style,
        draw_borders: req.draw_borders,
        blocks,
        raster,
    }
}

#[cfg(not(target_family = "wasm"))]
mod native_worker {
    use std::sync::Arc;

    use parking_lot::{Condvar, Mutex};

    use super::{TreemapJobRequest, TreemapJobResult, execute_job};

    struct Mailbox {
        pending: Option<TreemapJobRequest>,
        shutdown: bool,
    }

    /// Single persistent latest-wins background worker thread for treemap layout & rasterization.
    pub struct TreemapWorker {
        mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
        completed: Arc<Mutex<Option<TreemapJobResult>>>,
    }

    impl TreemapWorker {
        #[must_use]
        pub fn spawn() -> Self {
            let mailbox = Arc::new((
                Mutex::new(Mailbox {
                    pending: None,
                    shutdown: false,
                }),
                Condvar::new(),
            ));
            let completed = Arc::new(Mutex::new(None));

            let mb_clone = Arc::clone(&mailbox);
            let done_clone = Arc::clone(&completed);

            let _ = std::thread::Builder::new()
                .name("datatree-treemap".into())
                .spawn(move || {
                    loop {
                        let job = {
                            let (lock, cvar) = &*mb_clone;
                            let mut guard = lock.lock();
                            while guard.pending.is_none() && !guard.shutdown {
                                cvar.wait(&mut guard);
                            }
                            if guard.shutdown {
                                break;
                            }
                            guard.pending.take()
                        };

                        if let Some(req) = job {
                            let ctx = req.egui_ctx.clone();
                            let result = execute_job(&req);
                            *done_clone.lock() = Some(result);
                            ctx.request_repaint();
                        }
                    }
                });

            Self { mailbox, completed }
        }

        /// Submits a new job, overwriting any unstarted older job (latest-wins).
        pub fn submit(&self, req: TreemapJobRequest) {
            let (lock, cvar) = &*self.mailbox;
            lock.lock().pending = Some(req);
            cvar.notify_one();
        }

        /// Takes the most recently finished layout result if available.
        #[must_use]
        pub fn take_result(&self) -> Option<TreemapJobResult> {
            self.completed.lock().take()
        }
    }

    impl Drop for TreemapWorker {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.mailbox;
            {
                let mut guard = lock.lock();
                guard.shutdown = true;
                guard.pending = None;
            }
            cvar.notify_all();
        }
    }
}

#[cfg(target_family = "wasm")]
mod wasm_worker {
    use parking_lot::Mutex;

    use super::{TreemapJobRequest, TreemapJobResult, execute_job};

    pub struct TreemapWorker {
        completed: Mutex<Option<TreemapJobResult>>,
    }

    impl TreemapWorker {
        #[must_use]
        pub fn spawn() -> Self {
            Self {
                completed: Mutex::new(None),
            }
        }

        pub fn submit(&self, req: TreemapJobRequest) {
            *self.completed.lock() = Some(execute_job(&req));
        }

        #[must_use]
        pub fn take_result(&self) -> Option<TreemapJobResult> {
            self.completed.lock().take()
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native_worker::TreemapWorker;
#[cfg(target_family = "wasm")]
pub use wasm_worker::TreemapWorker;

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    #[test]
    fn test_cushion_surface_shading_and_raster_bounds() {
        let rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 100.0));
        let mut surface = CushionSurface::default();
        surface.add_ridge(rect, 0.5);

        // Upper-left lit slope should be brighter than lower-right shadow slope.
        let lit = surface.shade_at(25.0, 25.0);
        let shadow = surface.shade_at(85.0, 85.0);
        assert!(
            lit > shadow,
            "Expected upper-left cushion slope ({lit}) > lower-right ({shadow})"
        );

        let blocks = vec![TreemapBlock {
            rect,
            node_idx: 1,
            color: Color32::from_rgb(120, 160, 210),
            surface,
        }];
        let img = rasterize_cushion_hq(rect, &blocks, true);
        assert!(img.is_some());
        if let Some(ci) = img {
            assert_eq!(ci.size, [100, 100]);
            // Center pixel must be non-black and shaded differently from bottom-right interior.
            assert_ne!(ci.pixels[25 * 100 + 25], ci.pixels[85 * 100 + 85]);
        }

        // Degenerate zero-area rect must return None safely.
        assert!(
            rasterize_cushion_hq(
                Rect::from_min_max(pos2(0.0, 0.0), pos2(0.0, 0.0)),
                &blocks,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn test_raster_clamping_preserves_aspect_ratio() {
        // Wide 4:1 viewport exceeding MAX_RASTER_DIM must keep 4:1 ratio.
        let wide = Rect::from_min_max(pos2(0.0, 0.0), pos2(4000.0, 1000.0));
        let img = rasterize_cushion_hq(wide, &[], false);
        assert!(img.is_some());
        if let Some(ci) = img {
            assert_eq!(ci.size, [2560, 640]);
        }
    }
}
