#![cfg(target_os = "windows")]

mod directx_atlas;
mod directx_devices;
mod directx_renderer;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;

use directx_devices::{DirectXDevices, try_to_recover_from_device_lost};
pub use directx_renderer::D3D11Renderer;

/// The renderer's D3D11 device, for an application that draws its own content into textures
/// and paints them with `Window::paint_surface`, which only draws textures made on this
/// device. Render on the thread GPUI renders on.
pub mod external {
    use std::sync::Mutex;
    use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};

    struct Shared {
        device: Option<(ID3D11Device, ID3D11DeviceContext)>,
        /// Bumped when the device is replaced: textures made on the old one are gone.
        generation: u64,
    }

    // SAFETY: the device is free-threaded; the context is only used on the thread GPUI
    // renders on, as the module's contract says.
    unsafe impl Send for Shared {}

    static SHARED: Mutex<Shared> = Mutex::new(Shared { device: None, generation: 0 });

    /// The renderer's device and its immediate context, and which device it is (it changes
    /// when the device is lost and made again).
    pub fn device() -> Option<(ID3D11Device, ID3D11DeviceContext, u64)> {
        let s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        s.device.clone().map(|(d, c)| (d, c, s.generation))
    }

    pub(crate) fn set_device(device: &ID3D11Device, context: &ID3D11DeviceContext) {
        let mut s = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        s.device = Some((device.clone(), context.clone()));
        s.generation += 1;
    }
}

/// Text rendering preferences used by the D3D11 glyph shaders.
#[derive(Clone, Copy)]
pub struct FontRenderingParams {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

/// Shared D3D11 devices for windows in one graphics session.
#[derive(Clone)]
pub struct D3D11Session {
    devices: DirectXDevices,
    disable_direct_composition: bool,
    invalidate_devices: Arc<AtomicBool>,
}

impl D3D11Session {
    /// Creates the device set shared by the windows of a platform instance.
    pub fn new(disable_direct_composition: bool) -> Result<Self> {
        Ok(Self {
            devices: DirectXDevices::new().context("Creating DirectX devices")?,
            disable_direct_composition,
            invalidate_devices: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether windows need a DirectComposition presentation target.
    pub fn uses_direct_composition(&self) -> bool {
        !self.disable_direct_composition
    }

    /// Creates the renderer for a window with the platform's font preferences.
    pub fn create_renderer(
        &self,
        hwnd: HWND,
        font_params: FontRenderingParams,
    ) -> Result<D3D11Renderer> {
        D3D11Renderer::new(
            hwnd,
            &self.devices,
            self.disable_direct_composition,
            font_params,
            self.invalidate_devices.clone(),
        )
        .context("Creating DirectX renderer")
    }

    /// Rebuilds one window's resources using the recovered session's devices.
    pub fn recover_renderer(&self, renderer: &mut D3D11Renderer) -> Result<()> {
        renderer.handle_device_lost(&self.devices)
    }

    /// True for snapshots of the same session, including after device replacement.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.invalidate_devices, &other.invalidate_devices)
    }

    /// Returns a check for the frame thread. On device loss the callback receives
    /// the replacement session snapshot to install before drawing again.
    pub fn device_monitor(
        &self,
        on_recovered: impl Fn(&D3D11Session) + Send + 'static,
    ) -> impl FnMut() -> Result<()> + Send + 'static {
        let mut graphics = self.clone();
        move || {
            let device_lost = unsafe { graphics.devices.device.GetDeviceRemovedReason() };
            if let Err(error) = device_lost {
                log::error!("DirectX device lost detected: {error:?}");
            } else if !graphics.invalidate_devices.swap(false, Ordering::Acquire) {
                return Ok(());
            }

            // Recreating the device too soon after loss can leave windows blank.
            std::thread::sleep(Duration::from_millis(350));
            graphics.devices = try_to_recover_from_device_lost(|| {
                DirectXDevices::new()
                    .context("Failed to recreate new DirectX devices after device lost")
            })?;
            log::info!("DirectX devices successfully recreated.");

            on_recovered(&graphics);
            Ok(())
        }
    }
}
