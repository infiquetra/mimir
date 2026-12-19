//! Wave 3A GPU and vector canvases: the radial fitting
//! wheel and WGSL polar envelope (#640), the Sankey-DAG
//! industry canvas (#643), and the 2D/3D star map (#645).
//! Canvas colors come from [`crate::ui::tokens::TOKENS`]
//! like every other surface.

pub mod polar_wgpu;
pub mod radial_fit;
pub mod sankey_dag;
pub mod star_map_wgpu;

/// Keep software Vulkan device creation and teardown serial within the library test binary.
#[cfg(test)]
pub(crate) fn lock_wgpu_test() -> std::sync::MutexGuard<'static, ()> {
    static WGPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    WGPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The frame's actual GPU formats (#645 repair, P0-1):
/// the color target format from `RenderState`, plus the
/// depth-stencil format the egui pass attaches. Custom
/// pipelines must declare depth state matching `depth`
/// exactly (`None` = the pass has no depth attachment,
/// as in headless kittest) or wgpu validation rejects
/// the frame. egui-wgpu 0.37 exposes no depth accessor
/// on `RenderState`/`Renderer` (the renderer's options
/// are private), so the shell derives `depth` with the
/// same public `egui_wgpu::depth_format_from_bits` call
/// eframe itself uses on `NativeOptions::{depth_buffer,
/// stencil_buffer}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFormats {
    pub color: eframe::egui_wgpu::wgpu::TextureFormat,
    pub depth: Option<eframe::egui_wgpu::wgpu::TextureFormat>,
}
