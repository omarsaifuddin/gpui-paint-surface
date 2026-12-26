//! GPU content an application renders itself, composited by the window's renderer like an
//! image: an existing texture, or an offscreen pass the renderer runs on its own device and
//! frame (so the pass is replayed with the scene and GPUI keeps control of submission).
//!
//! Each renderer draws the source it knows: Direct3D 11 the `D3D11*` sources, Metal the
//! `Metal*` sources and Core Video frames, and wgpu (Linux, and Windows when chosen) a
//! [`SurfaceSource::Renderer`] payload made by `gpui_renderer_wgpu`. A renderer skips a source
//! it can't draw, with a warning.

use std::{any::Any, fmt, sync::Arc};

use crate::{Bounds, Corners, Pixels};

/// How a surface's colour and alpha channels combine with what's beneath it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AlphaMode {
    /// Colour isn't multiplied by alpha, as in GPUI's own images.
    #[default]
    Straight,
    /// Colour is already multiplied by alpha (browser engines, vector renderers, most
    /// transparent render targets).
    Premultiplied,
    /// Alpha is ignored: the surface covers what's beneath it.
    Opaque,
}

impl AlphaMode {
    /// The mode in the low two bits of a surface's shader flags.
    #[doc(hidden)]
    pub fn shader_bits(self) -> u32 {
        match self {
            AlphaMode::Straight => 0,
            AlphaMode::Premultiplied => 1,
            AlphaMode::Opaque => 2,
        }
    }
}

/// Shader flag: the texture is sampled through an sRGB view, so the sampler returns linear
/// values that must be encoded again to match GPUI's (gamma-encoded) colours.
#[doc(hidden)]
pub const SURFACE_SRGB_FLAG: u32 = 4;

/// What a surface draws.
#[derive(Clone)]
pub enum SurfaceSource {
    /// A Core Video frame (NV12, full range), as video players produce.
    #[cfg(target_vendor = "apple")]
    Surface(objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>),
    /// A shader-readable 2D Metal texture made on the window's device.
    #[cfg(target_vendor = "apple")]
    MetalTexture(objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>>),
    /// An offscreen pass the Metal renderer encodes before the window pass.
    #[cfg(target_vendor = "apple")]
    Metal(Arc<dyn MetalSurface>),
    /// A validated view of a 2D texture made on the window's D3D11 device.
    #[cfg(target_os = "windows")]
    D3D11Texture(SurfaceTexture),
    /// An offscreen pass the D3D11 renderer runs before drawing the frame.
    #[cfg(target_os = "windows")]
    D3D11(Arc<dyn D3D11Surface>),
    /// A payload for a renderer outside `gpui` (wgpu: see `gpui_renderer_wgpu::surface`).
    Renderer(Arc<dyn Any + Send + Sync>),
}

impl fmt::Debug for SurfaceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_vendor = "apple")]
            SurfaceSource::Surface(_) => f.write_str("Surface"),
            #[cfg(target_vendor = "apple")]
            SurfaceSource::MetalTexture(_) => f.write_str("MetalTexture"),
            #[cfg(target_vendor = "apple")]
            SurfaceSource::Metal(pass) => f.debug_tuple("Metal").field(pass).finish(),
            #[cfg(target_os = "windows")]
            SurfaceSource::D3D11Texture(texture) => {
                f.debug_tuple("D3D11Texture").field(texture).finish()
            }
            #[cfg(target_os = "windows")]
            SurfaceSource::D3D11(pass) => f.debug_tuple("D3D11").field(pass).finish(),
            SurfaceSource::Renderer(_) => f.write_str("Renderer"),
        }
    }
}

/// A replayable offscreen Metal pass. Encode on the window's device and command buffer,
/// end your encoders and leave submission to GPUI. Return a shader-readable 2D texture,
/// unique to this surface (two surfaces drawing into one texture overwrite each other,
/// since every pass is encoded before the window pass).
#[cfg(target_vendor = "apple")]
pub trait MetalSurface: fmt::Debug + Send + Sync {
    /// Encode offscreen passes on the window's device and command buffer.
    fn encode(
        &self,
        device: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>,
        commands: &objc2::runtime::ProtocolObject<dyn objc2_metal::MTLCommandBuffer>,
    ) -> anyhow::Result<
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>>,
    >;
}

/// A replayable offscreen Direct3D 11 pass. Render with the window's device and immediate
/// context (restore no state: GPUI sets all it needs afterwards) and return the texture to
/// draw. Run before the frame is drawn, in paint order.
#[cfg(target_os = "windows")]
pub trait D3D11Surface: fmt::Debug {
    /// Legacy hint. The renderer ignores this because the device can change during replay.
    #[deprecated(note = "implement needs_encode_on to check the current device")]
    fn needs_encode(&self) -> bool {
        true
    }

    /// Return false only if `encode` can return a cached texture on this device without
    /// touching the context. GPUI still calls `encode` but can skip the context state swap.
    fn needs_encode_on(
        &self,
        _device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ) -> bool {
        true
    }

    /// Render on the window's device and context.
    fn encode(
        &self,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ) -> anyhow::Result<SurfaceTexture>;
}

/// A view of a 2D texture, checked once when it's made: its device, the size of the mip it
/// shows, and whether it's an sRGB view.
#[cfg(target_os = "windows")]
#[derive(Clone)]
pub struct SurfaceTexture {
    view: windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView,
    info: Result<SurfaceTextureInfo, &'static str>,
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug)]
struct SurfaceTextureInfo {
    device: usize,
    width: u32,
    height: u32,
    srgb: bool,
}

#[cfg(target_os = "windows")]
impl SurfaceTexture {
    /// Checks `view`: it must be a shader resource view of a single 2D texture (not an
    /// array or multisampled), and its most detailed mip is what's drawn.
    pub fn new(
        view: windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView,
    ) -> anyhow::Result<Self> {
        let texture = Self::from_view(view);
        texture.info.map_err(|why| anyhow::anyhow!("{why}"))?;
        Ok(texture)
    }

    /// Like [`SurfaceTexture::new`], keeping an unusable view (the renderer skips it).
    pub fn from_view(view: windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView) -> Self {
        let info = Self::inspect(&view);
        Self { view, info }
    }

    fn inspect(
        view: &windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView,
    ) -> Result<SurfaceTextureInfo, &'static str> {
        use windows::Win32::Graphics::{Direct3D::*, Direct3D11::*, Dxgi::Common::*};
        use windows::core::Interface as _;
        // SAFETY: these calls only read the view and its resource, adding references to them.
        unsafe {
            let device = view.GetDevice().map_err(|_| "has no device")?;
            let mut desc = D3D11_SHADER_RESOURCE_VIEW_DESC::default();
            view.GetDesc(&mut desc);
            if desc.ViewDimension != D3D11_SRV_DIMENSION_TEXTURE2D {
                return Err("isn't a view of a single 2D texture");
            }
            let mip = desc.Anonymous.Texture2D.MostDetailedMip;
            let texture = view
                .GetResource()
                .and_then(|resource| resource.cast::<ID3D11Texture2D>())
                .map_err(|_| "isn't a view of a 2D texture")?;
            let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut texture_desc);
            let srgb = matches!(
                desc.Format,
                DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                    | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                    | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB
                    | DXGI_FORMAT_BC1_UNORM_SRGB
                    | DXGI_FORMAT_BC2_UNORM_SRGB
                    | DXGI_FORMAT_BC3_UNORM_SRGB
                    | DXGI_FORMAT_BC7_UNORM_SRGB
            );
            Ok(SurfaceTextureInfo {
                device: device.as_raw() as usize,
                width: (texture_desc.Width >> mip).max(1),
                height: (texture_desc.Height >> mip).max(1),
                srgb,
            })
        }
    }

    /// The view.
    pub fn view(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView {
        &self.view
    }

    /// The drawn mip's size, if the view is usable.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.info.ok().map(|info| (info.width, info.height))
    }

    /// Whether the view reads sRGB-encoded texels (the sampler decodes them).
    pub fn is_srgb(&self) -> bool {
        self.info.is_ok_and(|info| info.srgb)
    }

    /// Why the view can't be drawn on `device` (made on another device, or unusable).
    #[doc(hidden)]
    pub fn check(
        &self,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ) -> Result<(u32, u32), &'static str> {
        use windows::core::Interface as _;
        let info = self.info?;
        if info.device != device.as_raw() as usize {
            return Err("is from another D3D11 device than the window's");
        }
        Ok((info.width, info.height))
    }
}

#[cfg(target_os = "windows")]
impl fmt::Debug for SurfaceTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SurfaceTexture").field(&self.info).finish()
    }
}

#[cfg(target_os = "windows")]
impl From<SurfaceTexture> for SurfaceSource {
    fn from(texture: SurfaceTexture) -> Self {
        SurfaceSource::D3D11Texture(texture)
    }
}

#[cfg(target_os = "windows")]
impl From<windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView> for SurfaceSource {
    fn from(view: windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView) -> Self {
        SurfaceSource::D3D11Texture(SurfaceTexture::from_view(view))
    }
}

#[cfg(target_os = "windows")]
impl From<Arc<dyn D3D11Surface>> for SurfaceSource {
    fn from(pass: Arc<dyn D3D11Surface>) -> Self {
        SurfaceSource::D3D11(pass)
    }
}

#[cfg(target_vendor = "apple")]
impl From<Arc<dyn MetalSurface>> for SurfaceSource {
    fn from(pass: Arc<dyn MetalSurface>) -> Self {
        SurfaceSource::Metal(pass)
    }
}

#[cfg(target_vendor = "apple")]
impl From<objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>>>
    for SurfaceSource
{
    fn from(
        texture: objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLTexture>>,
    ) -> Self {
        SurfaceSource::MetalTexture(texture)
    }
}

#[cfg(target_vendor = "apple")]
impl From<objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>> for SurfaceSource {
    fn from(frame: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>) -> Self {
        SurfaceSource::Surface(frame)
    }
}

/// A GPU surface to paint: see [`crate::Window::paint_gpu_surface`].
#[derive(Clone, Debug)]
pub struct PaintGpuSurface {
    /// Where the surface is drawn; the whole texture is stretched over it.
    pub bounds: Bounds<Pixels>,
    /// Rounded corners, as for an image.
    pub corner_radii: Corners<Pixels>,
    /// How its alpha combines with what's beneath.
    pub alpha_mode: AlphaMode,
    /// What it draws.
    pub source: SurfaceSource,
}

/// A surface over `bounds`, straight alpha and square corners.
pub fn gpu_surface(bounds: Bounds<Pixels>, source: impl Into<SurfaceSource>) -> PaintGpuSurface {
    PaintGpuSurface {
        bounds,
        corner_radii: Corners::default(),
        alpha_mode: AlphaMode::Straight,
        source: source.into(),
    }
}

impl PaintGpuSurface {
    /// Sets the corner radii.
    pub fn corner_radii(mut self, corner_radii: impl Into<Corners<Pixels>>) -> Self {
        self.corner_radii = corner_radii.into();
        self
    }

    /// Sets the alpha mode.
    pub fn alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.alpha_mode = alpha_mode;
        self
    }
}

/// The device a window renders with, for an application rendering its own surfaces.
#[derive(Clone)]
#[non_exhaustive]
pub enum GpuContext {
    /// Direct3D 11: the device and its immediate context. Use the context on the window's
    /// thread, in prepaint or paint (GPUI draws later with the same context, so work
    /// submitted there finishes, in order, before the surface is sampled).
    #[cfg(target_os = "windows")]
    D3D11 {
        /// The device.
        device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
        /// Its immediate context.
        context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    },
    /// Metal: the device.
    #[cfg(target_vendor = "apple")]
    Metal(objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLDevice>>),
    /// A renderer outside `gpui` (wgpu: see `gpui_renderer_wgpu::context`).
    Renderer(Arc<dyn Any + Send + Sync>),
}

impl fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_os = "windows")]
            GpuContext::D3D11 { .. } => f.write_str("D3D11"),
            #[cfg(target_vendor = "apple")]
            GpuContext::Metal(_) => f.write_str("Metal"),
            GpuContext::Renderer(_) => f.write_str("Renderer"),
        }
    }
}
