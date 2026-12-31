#![cfg(windows)]

use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use slint::wgpu_30::wgpu;
use tracing::{error, warn};
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::DirectComposition::DCompositionCreateSurfaceHandle;
use windows::Win32::System::WinRT::Composition::ICompositorInterop;
use windows::UI::Composition::{CompositionStretch, Compositor, SpriteVisual};
use windows_numerics::Vector2;

const COMPOSITIONOBJECT_ALL_ACCESS: u32 = 0x0003;

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = TaskContext::from_waker(&waker);
    let mut fut = Box::pin(future);
    loop {
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => thread::park(),
        }
    }
}

pub(crate) fn block_on_with_device<F: Future>(device: &wgpu::Device, future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = TaskContext::from_waker(&waker);
    let mut fut = Box::pin(future);
    loop {
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => {
                let _ = device.poll(wgpu::PollType::Poll);
                if let Poll::Ready(out) = Pin::as_mut(&mut fut).poll(&mut cx) {
                    return out;
                }
                thread::park_timeout(Duration::from_millis(2));
            }
        }
    }
}

pub(crate) struct OwnedSurfaceHandle(HANDLE);

impl OwnedSurfaceHandle {
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.0 .0
    }
}

impl Drop for OwnedSurfaceHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Общий контекст wgpu DX12, разделяемый всеми 6 окнами OPVS.
pub(crate) struct SharedGpuContext {
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
}

impl SharedGpuContext {
    pub(crate) fn new() -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });

        let adapter = match block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        })) {
            Ok(adapter) => adapter,
            Err(hw_err) => {
                warn!(
                            "wgpu hardware DX12 adapter unavailable ({hw_err}), falling back to Microsoft WARP"
                        );
                block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    force_fallback_adapter: true,
                    compatible_surface: None,
                    apply_limit_buckets: false,
                }))
                .map_err(|fb_err| {
                    anyhow!("wgpu request_adapter(DX12): hardware={hw_err}; fallback={fb_err}")
                })?
            }
        };

        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .map_err(|e| anyhow!("wgpu request_device: {e}"))?;

        device.on_uncaptured_error(Arc::new(|err| {
            error!("platform_win: wgpu uncaptured error: {err}");
        }));

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

pub(crate) fn create_offscreen_ui_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("opvs-slint-offscreen"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });

    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("opvs-slint-offscreen-init"),
    });
    {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("opvs-slint-offscreen-clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    queue.submit(std::iter::once(encoder.finish()));
    tex
}

pub(crate) fn configure_surface_checked(
    device: &wgpu::Device,
    surface: &wgpu::Surface<'_>,
    config: &wgpu::SurfaceConfiguration,
) -> Result<()> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    surface.configure(device, config);
    if let Some(err) = block_on_with_device(device, scope.pop()) {
        bail!("wgpu Surface::configure validation error: {err}");
    }
    Ok(())
}

/// Поверхность DirectComposition + wgpu DX12 с offscreen-текстурой под SkiaWGPU30Renderer.
/// Строгий порядок Drop: `render_tex` -> `surface` -> `visual` -> `_handle`.
pub(crate) struct DcompSurfaceTarget {
    pub(crate) render_tex: wgpu::Texture,
    pub(crate) surface: wgpu::Surface<'static>,
    pub(crate) config: wgpu::SurfaceConfiguration,
    pub(crate) visual: SpriteVisual,
    _handle: OwnedSurfaceHandle,
}

impl DcompSurfaceTarget {
    pub(crate) fn new(
        gpu: &SharedGpuContext,
        compositor: &Compositor,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);

        let handle = OwnedSurfaceHandle(
            unsafe { DCompositionCreateSurfaceHandle(COMPOSITIONOBJECT_ALL_ACCESS, None) }
                .context("DCompositionCreateSurfaceHandle")?,
        );

        let comp_interop: ICompositorInterop = compositor.cast()?;
        let comp_surface = unsafe { comp_interop.CreateCompositionSurfaceForHandle(handle.raw()) }
            .context("CreateCompositionSurfaceForHandle")?;
        let brush = compositor.CreateSurfaceBrushWithSurface(&comp_surface)?;
        brush.SetStretch(CompositionStretch::Fill)?;

        let visual = compositor.CreateSpriteVisual()?;
        visual.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        visual.SetBrush(&brush)?;

        let surface = unsafe {
            gpu.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::SurfaceHandle(handle.as_ptr()))
        }
        .map_err(|e| anyhow!("wgpu create_surface_unsafe(SurfaceHandle): {e}"))?;

        let caps = surface.get_capabilities(&gpu.adapter);
        let format = if caps.formats.contains(&wgpu::TextureFormat::Rgba8Unorm) {
            wgpu::TextureFormat::Rgba8Unorm
        } else {
            bail!("DX12 surface не поддерживает Rgba8Unorm");
        };
        if !caps.usages.contains(wgpu::TextureUsages::COPY_DST) {
            bail!("DX12 surface не поддерживает COPY_DST");
        }
        let alpha_mode = if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            caps.alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto)
        };

        let mut config = surface
            .get_default_config(&gpu.adapter, w, h)
            .ok_or_else(|| anyhow!("Surface несовместим с DX12-адаптером"))?;
        config.format = format;
        config.usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST;
        config.present_mode = wgpu::PresentMode::Fifo;
        config.alpha_mode = alpha_mode;
        config.desired_maximum_frame_latency = 1;
        configure_surface_checked(&gpu.device, &surface, &config)?;

        let render_tex = create_offscreen_ui_texture(&gpu.device, &gpu.queue, w, h, format);

        Ok(Self {
            render_tex,
            surface,
            config,
            visual,
            _handle: handle,
        })
    }

    pub(crate) fn resize(&mut self, gpu: &SharedGpuContext, width: u32, height: u32) -> Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        if self.config.width == w && self.config.height == h {
            return Ok(());
        }
        let mut next_config = self.config.clone();
        next_config.width = w;
        next_config.height = h;
        configure_surface_checked(&gpu.device, &self.surface, &next_config)?;
        self.render_tex =
            create_offscreen_ui_texture(&gpu.device, &gpu.queue, w, h, next_config.format);
        self.config = next_config;
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        Ok(())
    }
}
