//! The layer, the imported IOSurfaces and the queue all use eframe's device.
//! No surface mapping, pixel inspection or CPU fallback for live samples.

use super::Leases;
use eframe::egui_wgpu::RenderState;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::NSView;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained};
use objc2_io_surface::{
    kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
    IOSurfaceRef,
};
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use objc2_quartz_core::CAMetalLayer;
use std::{ptr::NonNull, sync::Arc};
use wgpu::hal::api::Metal;

const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// Main-thread scratch space. Metal copies the descriptor when making
/// a texture. Keep the descriptor, never the producer's previous frame.
pub(crate) struct Importer {
    desc: Retained<MTLTextureDescriptor>,
    size: (usize, usize),
}

impl Importer {
    pub(crate) fn new() -> Self {
        let desc = MTLTextureDescriptor::new();
        desc.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        desc.setTextureType(MTLTextureType::Type2D);
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(MTLTextureUsage::ShaderRead);
        Self { desc, size: (0, 0) }
    }

    fn texture(
        &mut self,
        device: &wgpu::Device,
        surface: &IOSurfaceRef,
    ) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
        let (w, h) = (surface.width(), surface.height());
        let limit = device.limits().max_texture_dimension_2d as usize;
        if w == 0
            || h == 0
            || w > limit
            || h > limit
            || surface.pixel_format() != BGRA
            || surface.plane_count() != 0
            || surface.bytes_per_element() != 4
            || surface.bytes_per_row() < w * 4
        {
            return None;
        }
        if self.size != (w, h) {
            // SAFETY: both positive dimensions match this surface and are within
            // the device's validated two-dimensional texture limits.
            unsafe {
                self.desc.setWidth(w);
                self.desc.setHeight(h);
            }
            self.size = (w, h);
        }
        // SAFETY: borrow the guarded device solely to allocate a texture on it.
        // Neither the device nor any of its handles are destroyed or transferred.
        let metal = unsafe { device.as_hal::<Metal>() }?;
        metal
            .raw_device()
            .newTextureWithDescriptor_iosurface_plane(&self.desc, surface, 0)
    }
}

/// The Metal texture owns the IOSurface. For live streams the HAL drop guard
/// also pins the original sample so the capture pool cannot recycle it early.
pub(crate) struct Preview {
    view: wgpu::TextureView,
    aspect: f32,
}

impl Preview {
    pub(crate) fn import(
        importer: &mut Importer,
        device: &wgpu::Device,
        surface: &IOSurfaceRef,
        owner: Option<wgpu::hal::DropCallback>,
    ) -> Option<Self> {
        let raw = importer.texture(device, surface)?;
        let size = wgpu::Extent3d {
            width: importer.size.0 as u32,
            height: importer.size.1 as u32,
            depth_or_array_layers: 1,
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("Vardis full-window preview"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // SAFETY: the retained Metal texture was just created on this device
        // using the identical packed BGRA format, extent, one layer and mip.
        // The frame is complete before publication and only ever sampled.
        // Metal uses no explicit layout transition for this read-only import.
        let imported = unsafe {
            let hal = wgpu::hal::metal::Device::texture_from_raw(
                raw,
                FORMAT,
                MTLTextureType::Type2D,
                1,
                1,
                size.into(),
                owner,
            );
            device.create_texture_from_hal::<Metal>(hal, &desc, wgpu::TextureUses::RESOURCE)
        };
        Some(Self {
            view: imported.create_view(&Default::default()),
            aspect: size.width as f32 / size.height as f32,
        })
    }
}

/// Demo fixtures are *also* IOSurfaces, exercising exactly the live Metal
/// import and retirement path. Fill each immutable test image only once.
pub(crate) struct Fixture(CFRetained<IOSurfaceRef>);

impl Fixture {
    pub(crate) fn new(
        importer: &mut Importer,
        device: &wgpu::Device,
        width: u32,
        index: usize,
        bar: fn(usize) -> egui::Color32,
    ) -> Option<Self> {
        if !matches!(width, 160 | 240 | 320) {
            return None;
        }
        let height = width * 9 / 16;
        // SAFETY: these are system CFString constants, and the dictionary
        // retains its integer values. There are no external buffer pointers.
        let backing = unsafe {
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
            ];
            let values = [width, height, 4, BGRA].map(|n| CFNumber::new_i32(n as i32));
            let dict = CFDictionary::from_slices(&keys, &values.each_ref().map(|v| &**v));
            IOSurfaceRef::new(dict.as_opaque())?
        };
        let raw = importer.texture(device, &backing)?;
        let (w, h) = (width as usize, height as usize);
        let line: Vec<_> = (0..w)
            .map(|x| {
                let [r, g, b, _] = bar((index + x * 7 / w) % 7).to_array();
                [b, g, r, 255u8]
            })
            .collect();
        let mut pixels = line.repeat(h);
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: w,
                height: h,
                depth: 1,
            },
        };
        // SAFETY: this fresh synthetic texture has no readers yet. The
        // contiguous w*h BGRA vector lives through this synchronous upload.
        unsafe {
            raw.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::new(pixels.as_mut_ptr().cast())?,
                w * 4,
            )
        };
        Some(Self(backing))
    }
    pub(crate) fn import(&self, importer: &mut Importer, device: &wgpu::Device) -> Option<Preview> {
        Preview::import(importer, device, &self.0, None)
    }
}

pub(crate) struct Canvas {
    surface: wgpu::Surface<'static>,
    _layer: Retained<CAMetalLayer>,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    config: wgpu::SurfaceConfiguration,
}

impl Canvas {
    pub(crate) fn new(state: &RenderState, view: &NSView, width: u32, height: u32) -> Option<Self> {
        let layer = CAMetalLayer::new();
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        let ptr = Retained::as_ptr(&layer).cast_mut().cast();
        // SAFETY: only called on the AppKit thread with a fresh CAMetalLayer.
        // The view hosts it, and Canvas keeps a +1 retain until after its
        // surface is dropped. This never reuses eframe's root window layer.
        let surface = unsafe {
            state
                .instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(ptr))
        }
        .ok()?;
        let mut config = surface.get_default_config(&state.adapter, width, height)?;
        if !surface
            .get_capabilities(&state.adapter)
            .formats
            .contains(&FORMAT)
        {
            return None;
        }
        config.format = FORMAT;
        surface.configure(&state.device, &config);
        let shader = state
            .device
            .create_shader_module(wgpu::include_wgsl!("preview.wgsl"));
        let pipeline = state
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Vardis preview strip"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    targets: &[Some(FORMAT.into())],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
        Some(Self {
            surface,
            _layer: layer,
            layout: pipeline.get_bind_group_layout(0),
            pipeline,
            config,
        })
    }

    pub(crate) fn draw(
        &self,
        state: &RenderState,
        ids: &[u32],
        frames: &Leases<Preview>,
    ) -> Option<bool> {
        use wgpu::CurrentSurfaceTexture as Output;
        let image = match self.surface.get_current_texture() {
            Output::Success(t) | Output::Suboptimal(t) => t,
            Output::Timeout | Output::Occluded => return Some(false),
            Output::Lost | Output::Outdated => {
                self.surface.configure(&state.device, &self.config);
                return Some(false);
            }
            _ => return None,
        };
        let target = image.texture.create_view(&Default::default());
        let mut encoder = state.device.create_command_encoder(&Default::default());
        let mut submitted = Vec::with_capacity(ids.len());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Vardis dock strip"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            let cell = self.config.width as f32 / ids.len() as f32;
            let height = self.config.height as f32;
            for (i, id) in ids.iter().enumerate() {
                let Some(frame) = frames.current(*id) else {
                    continue;
                };
                let group = state.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Full client"),
                    layout: &self.layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&frame.view),
                    }],
                });
                // Fit the entire window including portrait and ultrawide
                // clients. Unused space is letterboxed, never clipped.
                let w = cell.min(height * frame.aspect);
                let h = height.min(cell / frame.aspect);
                pass.set_viewport(
                    i as f32 * cell + (cell - w) * 0.5,
                    (height - h) * 0.5,
                    w,
                    h,
                    0.,
                    1.,
                );
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
                submitted.push(Arc::clone(frame));
            }
        }
        state.queue.submit([encoder.finish()]);
        state.queue.on_submitted_work_done(move || drop(submitted));
        state.queue.present(image);
        Some(true)
    }
}
