//! Deterministic headless offscreen `--check-render` pipeline.
//!
//! Renders the live `rune` UI directly into an offscreen `wgpu::Texture` via
//! `rune::runtime::Runtime` + `rune::render::{Gpu, Offscreen, Renderer}` and
//! writes PNG bytes with zero window creation, zero `$DISPLAY` interaction, and
//! zero hardware audio device access. Falls back cleanly to a software `ab_glyph`
//! RGBA rasterizer only if no `wgpu` adapter exists on the host.

use crate::state::{DeskLaunchOptions, DeskState};
use crate::view::desk_view;
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::{Context, Result};
use rune::render::{Gpu, OFFSCREEN_FORMAT, Offscreen, Renderer, write_png};
use rune::runtime::{Env, Runtime};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderBackend {
    WgpuRune,
    SoftwareFallback,
}

#[derive(Clone, Debug)]
pub struct RenderReport {
    pub out_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub backend: RenderBackend,
    pub instance_count: usize,
}

/// Render `state` offscreen into `opts.check_render_out` at `opts.viewport`
/// without opening any GUI window or audio device.
pub fn render_check_png(state: &DeskState, opts: &DeskLaunchOptions) -> Result<RenderReport> {
    let out_str = opts
        .check_render_out
        .as_deref()
        .context("DeskLaunchOptions::check_render_out must be set for headless render")?;
    let out_path = PathBuf::from(out_str);
    let (w, h) = opts.viewport;
    let scale = opts.scale.max(0.5);
    let logical_w = w as f32 / scale;
    let logical_h = h as f32 / scale;

    let mut render_state = state.clone();
    render_state.viewport = (logical_w, logical_h);
    let mut rt = Runtime::new(
        render_state,
        desk_view,
        (logical_w, logical_h),
        Env::new(true, scale),
    );
    rt.frame(0.0);
    rt.frame(0.016);
    let instance_count = rt.instances.len();

    match render_via_wgpu_rune(&mut rt, w, h, &out_path) {
        Ok(()) => Ok(RenderReport {
            out_path,
            width: w,
            height: h,
            backend: RenderBackend::WgpuRune,
            instance_count,
        }),
        Err(_) => {
            render_via_software_fallback(state, w, h, &out_path)?;
            Ok(RenderReport {
                out_path,
                width: w,
                height: h,
                backend: RenderBackend::SoftwareFallback,
                instance_count,
            })
        }
    }
}

fn render_via_wgpu_rune(
    rt: &mut Runtime<DeskState>,
    width: u32,
    height: u32,
    out_path: &Path,
) -> Result<()> {
    let instance = wgpu::Instance::default();
    let gpu = Gpu::try_new(instance, None)
        .map_err(|e| anyhow::anyhow!("headless wgpu adapter unavailable: {e}"))?;

    let target_format = OFFSCREEN_FORMAT;
    let mut renderer = Renderer::new(&gpu.device, target_format);
    let offscreen = Offscreen::with_format(&gpu.device, width, height, target_format);

    renderer.prepare(
        &gpu.device,
        &gpu.queue,
        &mut rt.text.atlas,
        &rt.instances,
        (width, height),
    );

    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("muzdesk-check-render"),
        });
    renderer.draw(&mut encoder, &offscreen.view, rt.clear_color());
    offscreen.copy(&mut encoder);
    gpu.queue.submit(std::iter::once(encoder.finish()));

    let rgba = offscreen.read(&gpu.device);
    write_png(out_path, width, height, &rgba)
        .with_context(|| format!("writing headless PNG to {}", out_path.display()))?;
    Ok(())
}

/// Software fallback rasterizer used only when no Vulkan/GL/lavapipe `wgpu` adapter
/// is present on the host. Uses `ab_glyph` for crisp system TTF typography when found.
fn render_via_software_fallback(
    state: &DeskState,
    width: u32,
    height: u32,
    out_path: &Path,
) -> Result<()> {
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    fill_rect(&mut buf, width, height, 0, 0, width, height, [20, 22, 29, 255]);
    // Top bar
    fill_rect(&mut buf, width, height, 0, 0, width, 44, [29, 32, 41, 255]);
    // Center & rail panels
    let rail_w = if width < 1420 { 318 } else { 392 };
    let center_w = width.saturating_sub(rail_w + 24);
    fill_rect(&mut buf, width, height, 8, 52, center_w, (height - 60) / 3, [28, 31, 40, 255]);
    fill_rect(
        &mut buf,
        width,
        height,
        8,
        52 + (height - 60) / 3 + 8,
        center_w,
        (height - 60) / 3,
        [28, 31, 40, 255],
    );
    fill_rect(&mut buf, width, height, center_w + 16, 52, rail_w, height - 60, [28, 31, 40, 255]);

    if let Some(font_bytes) = load_fallback_font_bytes()
        && let Ok(font) = FontRef::try_from_slice(&font_bytes)
    {
        draw_text_ab_glyph(
            &mut buf,
            width,
            height,
            &font,
            16.0,
            14.0,
            28.0,
            &format!(
                "mz desk | {} | {} | {:.2}s | {}",
                state.topology.piece_name,
                state.playhead_bar_beat(),
                state.playhead_seconds().0,
                if state.silent { "silent (no audio)" } else { "live" }
            ),
            [236, 238, 244],
        );
    }

    write_png(out_path, width, height, &buf)
        .with_context(|| format!("writing fallback PNG to {}", out_path.display()))?;
    Ok(())
}

fn load_fallback_font_bytes() -> Option<Vec<u8>> {
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/TTF/Roboto-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ];
    for p in CANDIDATES {
        if let Ok(bytes) = std::fs::read(p) {
            return Some(bytes);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    rgba: [u8; 4],
) {
    let x1 = (x + w).min(img_w);
    let y1 = (y + h).min(img_h);
    for py in y.min(img_h)..y1 {
        for px in x.min(img_w)..x1 {
            let i = ((py * img_w + px) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&rgba);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_ab_glyph(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    font: &FontRef<'_>,
    px_size: f32,
    start_x: f32,
    baseline_y: f32,
    text: &str,
    rgb: [u8; 3],
) {
    let scaled = font.as_scaled(PxScale::from(px_size));
    let mut cursor_x = start_x;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        let glyph = gid.with_scale_and_position(
            PxScale::from(px_size),
            ab_glyph::point(cursor_x, baseline_y),
        );
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px >= 0 && py >= 0 && (px as u32) < img_w && (py as u32) < img_h {
                    let i = ((py as u32 * img_w + px as u32) * 4) as usize;
                    let a = cov.clamp(0.0, 1.0);
                    for c in 0..3 {
                        buf[i + c] =
                            ((buf[i + c] as f32) * (1.0 - a) + (rgb[c] as f32) * a) as u8;
                    }
                    buf[i + 3] = 255;
                }
            });
        }
        cursor_x += scaled.h_advance(gid);
    }
}
