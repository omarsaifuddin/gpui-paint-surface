//! Stress test for `Window::paint_surface` on Windows: N tiles rendered on the GPU every
//! frame, shown either straight from their textures (`GPUI_SURFACE_MODE=surface`, the
//! default) or the way an application has to without surfaces: copied back to the CPU and
//! uploaded again as a new image each frame (`GPUI_SURFACE_MODE=upload`).
//!
//! Both modes draw the same content on the same device; only how it reaches the screen
//! differs. `GPUI_SURFACE_TILES` sets the tile count (default 16), `GPUI_SURFACE_SIZE` the
//! tile size in pixels (default 256). Run with `GPUI_FRAME_TIMING=1` for GPU frame times.
//!
//! `cargo run -p gpui --example surface_stress --release`

#[cfg(target_os = "windows")]
mod stress {
    use std::{cell::RefCell, rc::Rc, sync::Arc, time::Instant};

    use gpui::{
        App, Bounds, Context, Corners, RenderImage, Window, WindowOptions, canvas, div, point,
        prelude::*, size,
    };
    use gpui_platform::application;
    use windows::Win32::Graphics::{
        Direct3D11::*,
        Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
    };

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Surface,
        Upload,
    }

    struct Tile {
        texture: ID3D11Texture2D,
        target: ID3D11RenderTargetView,
        view: ID3D11ShaderResourceView,
        staging: ID3D11Texture2D,
        image: Option<Arc<RenderImage>>,
    }

    struct Stress {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        tiles: Vec<Tile>,
        side: u32,
        mode: Mode,
        started: Instant,
    }

    fn texture(device: &ID3D11Device, side: u32, usage: D3D11_USAGE, bind: u32, cpu: u32) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: side,
            Height: side,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` outlives the call; no initial data.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.expect("create texture");
        texture.expect("texture")
    }

    impl Stress {
        fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
            let count: usize = std::env::var("GPUI_SURFACE_TILES").ok().and_then(|v| v.parse().ok()).unwrap_or(16);
            let side: u32 = std::env::var("GPUI_SURFACE_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(256);
            let mode = match std::env::var("GPUI_SURFACE_MODE").as_deref() {
                Ok("upload") => Mode::Upload,
                _ => Mode::Surface,
            };
            let tiles = (0..count)
                .map(|_| {
                    let bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
                    let texture = texture(&device, side, D3D11_USAGE_DEFAULT, bind, 0);
                    let staging = texture_staging(&device, side);
                    let (mut target, mut view) = (None, None);
                    // SAFETY: the texture was made on `device` with both bindings.
                    unsafe {
                        device.CreateRenderTargetView(&texture, None, Some(&mut target)).expect("target view");
                        device.CreateShaderResourceView(&texture, None, Some(&mut view)).expect("resource view");
                    }
                    Tile { texture, target: target.expect("target"), view: view.expect("view"), staging, image: None }
                })
                .collect();
            Self { device, context, tiles, side, mode, started: Instant::now() }
        }

        /// Renders this frame's content into every tile on the GPU: a colour moving with time.
        fn render_tiles(&self) {
            let t = self.started.elapsed().as_secs_f32();
            for (i, tile) in self.tiles.iter().enumerate() {
                let phase = t * 0.5 + i as f32 * 0.37;
                let colour = [0.5 + 0.5 * phase.sin(), 0.5 + 0.5 * (phase + 2.1).sin(), 0.5 + 0.5 * (phase + 4.2).sin(), 1.];
                // SAFETY: the view belongs to this device; GPUI renders on this thread.
                unsafe { self.context.ClearRenderTargetView(&tile.target, &colour) };
            }
        }

        /// The upload path: each tile copied to the CPU and made a new image.
        fn read_back(&mut self, window: &mut Window) {
            let side = self.side as usize;
            for tile in &mut self.tiles {
                let mut pixels = vec![0u8; side * side * 4];
                // SAFETY: the staging texture is CPU-readable and the same size as the tile;
                // the mapped rows are read within the map.
                unsafe {
                    self.context.CopyResource(&tile.staging, &tile.texture);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context.Map(&tile.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).expect("map");
                    for row in 0..side {
                        let src = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                        std::ptr::copy_nonoverlapping(src, pixels[row * side * 4..].as_mut_ptr(), side * 4);
                    }
                    self.context.Unmap(&tile.staging, 0);
                }
                let frame = image::RgbaImage::from_raw(self.side, self.side, pixels).expect("tile pixels");
                if let Some(old) = tile.image.replace(Arc::new(RenderImage::new([image::Frame::new(frame)]))) {
                    window.drop_image(old).ok();
                }
            }
        }
    }

    fn texture_staging(device: &ID3D11Device, side: u32) -> ID3D11Texture2D {
        texture(device, side, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)
    }

    struct StressView {
        stress: Rc<RefCell<Option<Stress>>>,
    }

    impl Render for StressView {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            window.request_animation_frame();
            let stress = self.stress.clone();
            div().size_full().bg(gpui::black()).child(
                canvas(|_, _, _| {}, move |bounds, _, window, _| {
                    let mut stress = stress.borrow_mut();
                    if stress.is_none() {
                        let Some((device, context, _)) = gpui_renderer_d3d11::external::device() else { return };
                        *stress = Some(Stress::new(device, context));
                    }
                    let stress = stress.as_mut().expect("just made");
                    stress.render_tiles();
                    if stress.mode == Mode::Upload {
                        stress.read_back(window);
                    }
                    let columns = (stress.tiles.len() as f32).sqrt().ceil().max(1.) as usize;
                    let cell = bounds.size.width.min(bounds.size.height) / columns as f32;
                    for (i, tile) in stress.tiles.iter().enumerate() {
                        let at = Bounds::new(
                            point(bounds.origin.x + cell * (i % columns) as f32, bounds.origin.y + cell * (i / columns) as f32),
                            size(cell, cell),
                        );
                        match (stress.mode, &tile.image) {
                            (Mode::Surface, _) => window.paint_surface(at, tile.view.clone()),
                            (Mode::Upload, Some(image)) => {
                                window.paint_image(at, at, Corners::default(), image.clone(), 0, false).ok();
                            }
                            (Mode::Upload, None) => {}
                        }
                    }
                })
                .size_full(),
            )
        }
    }

    pub fn run() {
        application().run(|cx: &mut App| {
            cx.open_window(
                WindowOptions { focus: true, ..Default::default() },
                |_, cx| cx.new(|_| StressView { stress: Rc::default() }),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    stress::run();
    #[cfg(not(target_os = "windows"))]
    eprintln!("surface_stress draws D3D11 surfaces and runs on Windows only.");
}
