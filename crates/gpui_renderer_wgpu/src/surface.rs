//! GPU surfaces on GPUI's wgpu renderer: textures the application renders on the window's
//! device, and offscreen passes the renderer records into its own frame. Paint them with
//! `Window::paint_gpu_surface(gpui::gpu_surface(bounds, surface(...)))`.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use anyhow::{Result, ensure};

/// A 2D texture made on the window's device, checked once: its device, its size, and
/// whether it's sampled through an sRGB format (the sampler decodes those).
#[derive(Clone, Debug)]
pub struct WgpuTexture {
    pub(crate) view: wgpu::TextureView,
    pub(crate) device: wgpu::Device,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) srgb: bool,
    pub(crate) token: Arc<()>,
}

impl WgpuTexture {
    /// Checks `texture` (2D, one layer, single-sampled, `TEXTURE_BINDING`) made on `device`
    /// and views the whole of its first mip.
    pub fn new(device: &wgpu::Device, texture: &wgpu::Texture) -> Result<Self> {
        Self::check(texture)?;
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("gpui surface"),
            mip_level_count: Some(1),
            ..Default::default()
        });
        Self::from_view_unchecked(device, texture, view)
    }

    /// Like [`WgpuTexture::new`], reusing an existing [`wgpu::TextureView`] on `texture`.
    pub fn from_view(
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        view: wgpu::TextureView,
    ) -> Result<Self> {
        Self::check(texture)?;
        Self::from_view_unchecked(device, texture, view)
    }

    fn check(texture: &wgpu::Texture) -> Result<()> {
        ensure!(
            texture.dimension() == wgpu::TextureDimension::D2
                && texture.depth_or_array_layers() == 1,
            "a surface texture must be a single 2D texture"
        );
        ensure!(
            texture.sample_count() == 1,
            "a surface texture can't be multisampled"
        );
        ensure!(
            texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING),
            "a surface texture needs TEXTURE_BINDING usage"
        );
        ensure!(
            texture
                .format()
                .sample_type(None, None)
                .is_some_and(|ty| matches!(
                    ty,
                    wgpu::TextureSampleType::Float { filterable: true }
                )),
            "a surface texture must be of a filterable float format, not {:?}",
            texture.format()
        );
        Ok(())
    }

    fn from_view_unchecked(
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        view: wgpu::TextureView,
    ) -> Result<Self> {
        Ok(Self {
            view,
            device: device.clone(),
            width: texture.width(),
            height: texture.height(),
            srgb: texture.format().remove_srgb_suffix() != texture.format(),
            token: Arc::new(()),
        })
    }

    /// The texture's size.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// Tracks whether a frame's command buffer was submitted or dropped before submission.
#[derive(Debug, Default)]
pub struct FrameSubmitted(AtomicU8);

impl FrameSubmitted {
    const PENDING: u8 = 0;
    const SUBMITTED: u8 = 1;
    const DROPPED: u8 = 2;

    /// Creates a new pending frame-submission token and a guard that marks it dropped unless
    /// [`FrameSubmittedGuard::mark_submitted`] is called.
    pub fn new() -> (Arc<Self>, FrameSubmittedGuard) {
        let token = Arc::new(Self(AtomicU8::new(Self::PENDING)));
        (token.clone(), FrameSubmittedGuard(token))
    }

    /// Returns `true` if the frame was dropped without submitting its command buffer.
    pub fn is_dropped(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::DROPPED
    }
}

/// Marks a [`FrameSubmitted`] token as dropped if dropped before [`Self::mark_submitted`].
pub struct FrameSubmittedGuard(Arc<FrameSubmitted>);

impl FrameSubmittedGuard {
    /// Marks the frame as submitted and disarms the drop guard.
    pub fn mark_submitted(self) {
        self.0.0.store(FrameSubmitted::SUBMITTED, Ordering::Release);
        std::mem::forget(self);
    }
}

impl Drop for FrameSubmittedGuard {
    fn drop(&mut self) {
        self.0.0.store(FrameSubmitted::DROPPED, Ordering::Release);
    }
}

/// Frame resources passed to [`WgpuSurfacePass::encode`].
pub struct WgpuSurfaceContext<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub staging_belt: &'a mut wgpu::util::StagingBelt,
    /// Shared per-frame submission token; becomes [`FrameSubmitted::is_dropped`] if the frame
    /// is abandoned before submission.
    pub submitted: &'a Arc<FrameSubmitted>,
}

/// A replayable offscreen pass, recorded into the renderer's frame before the window pass:
/// record on `ctx.encoder` (submitted by GPUI) and return the texture to draw.
pub trait WgpuSurfacePass: fmt::Debug + Send + Sync {
    /// Record the pass on the window's device.
    fn encode(&self, ctx: &mut WgpuSurfaceContext<'_>) -> Result<WgpuTexture>;
}

/// What a wgpu surface draws.
#[derive(Clone, Debug)]
pub enum WgpuSurface {
    /// A texture already rendered (submit its work before the frame is drawn).
    Texture(WgpuTexture),
    /// A pass recorded into the frame.
    Pass(Arc<dyn WgpuSurfacePass>),
}

impl From<WgpuTexture> for WgpuSurface {
    fn from(texture: WgpuTexture) -> Self {
        WgpuSurface::Texture(texture)
    }
}

impl From<Arc<dyn WgpuSurfacePass>> for WgpuSurface {
    fn from(pass: Arc<dyn WgpuSurfacePass>) -> Self {
        WgpuSurface::Pass(pass)
    }
}

/// A surface source for the wgpu renderer (other renderers skip it).
pub fn surface(surface: impl Into<WgpuSurface>) -> gpui::SurfaceSource {
    gpui::SurfaceSource::Renderer(Arc::new(surface.into()))
}

/// The wgpu device and queue a window renders with.
#[derive(Clone, Debug)]
pub struct WgpuDevice {
    /// The device.
    pub device: wgpu::Device,
    /// Its queue.
    pub queue: wgpu::Queue,
}

/// The wgpu device and queue `window` renders with, if it renders with wgpu.
pub fn context(window: &gpui::Window) -> Option<WgpuDevice> {
    match window.gpu_context()? {
        gpui::GpuContext::Renderer(context) => context.downcast_ref::<WgpuDevice>().cloned(),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}
