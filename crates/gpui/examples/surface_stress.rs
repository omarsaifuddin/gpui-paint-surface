//! Stress test for `Window::paint_surface` on Windows: N tiles rendered on the GPU every
//! frame, shown either straight from their textures (`GPUI_SURFACE_MODE=surface`, the
//! default) or the way an application has to without surfaces: copied back to the CPU and
//! uploaded again as a new image each frame (`GPUI_SURFACE_MODE=upload`, mapping each copy
//! at once, or `pipelined`, mapping the copy from two frames earlier so the CPU doesn't wait
//! for the GPU).
//!
//! All modes draw the same content on the same device; only how it reaches the screen
//! differs. `GPUI_SURFACE_TILES` sets the tile count (default 16), `GPUI_SURFACE_SIZE` the
//! tile size in pixels, `256` (the default) or `1920x1080`. Every 5 s it prints the frame
//! interval and the CPU time of its own per-frame work (median and 95th percentile) and the
//! process's CPU use. Run with `GPUI_FRAME_TIMING=1` for GPU frame times.
//!
//! `cargo run -p gpui --example surface_stress --release`

#[cfg(target_os = "windows")]
mod stress {
    use std::{cell::RefCell, rc::Rc, sync::Arc, time::Instant};
    use windows::core::Interface as _;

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
        Pipelined,
    }

    /// Staging copies per tile when pipelined: written this frame, mapped two frames on.
    const RING: usize = 3;

    struct Tile {
        texture: ID3D11Texture2D,
        target: ID3D11RenderTargetView,
        view: ID3D11ShaderResourceView,
        staging: Vec<ID3D11Texture2D>,
        image: Option<Arc<RenderImage>>,
    }

    struct Stress {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        tiles: Vec<Tile>,
        width: u32,
        height: u32,
        mode: Mode,
        started: Instant,
        frame: usize,
        stats: Stats,
    }

    /// Frame intervals and work times over the last report period.
    struct Stats {
        since: Instant,
        cpu_since: f64,
        last_frame: Option<Instant>,
        intervals: Vec<f64>,
        work: Vec<f64>,
    }

    impl Stats {
        fn new() -> Self {
            Self {
                since: Instant::now(),
                cpu_since: process_cpu_seconds(),
                last_frame: None,
                intervals: Vec::new(),
                work: Vec::new(),
            }
        }

        fn record(&mut self, started: Instant, work: f64) {
            if let Some(last) = self.last_frame.replace(started) {
                self.intervals.push((started - last).as_secs_f64() * 1e3);
            }
            self.work.push(work * 1e3);
            let elapsed = self.since.elapsed().as_secs_f64();
            if elapsed >= 5. {
                let cpu = process_cpu_seconds();
                let pct = |v: &mut Vec<f64>, p: f64| {
                    v.sort_by(f64::total_cmp);
                    v.get(((v.len() as f64 - 1.) * p).round() as usize)
                        .copied()
                        .unwrap_or(0.)
                };
                let (frames, mut i, mut w) = (
                    self.work.len(),
                    std::mem::take(&mut self.intervals),
                    std::mem::take(&mut self.work),
                );
                println!(
                    "{:.1} fps | interval median {:.2} ms p95 {:.2} ms | work median {:.2} ms p95 {:.2} ms | CPU {:.0}% of a core",
                    frames as f64 / elapsed,
                    pct(&mut i, 0.5),
                    pct(&mut i, 0.95),
                    pct(&mut w, 0.5),
                    pct(&mut w, 0.95),
                    (cpu - self.cpu_since) / elapsed * 100.,
                );
                self.since = Instant::now();
                self.cpu_since = cpu;
            }
        }
    }

    /// User plus kernel time of this process so far.
    fn process_cpu_seconds() -> f64 {
        use windows::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetProcessTimes},
        };
        let (mut a, mut b, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: the pseudo handle needs no closing; the times are written into locals.
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut kernel, &mut user) }
            .ok();
        let secs =
            |t: FILETIME| ((t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64) as f64 * 1e-7;
        secs(kernel) + secs(user)
    }

    fn texture(
        device: &ID3D11Device,
        (width, height): (u32, u32),
        usage: D3D11_USAGE,
        bind: u32,
        cpu: u32,
    ) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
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
            let count: usize = std::env::var("GPUI_SURFACE_TILES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(16);
            let size = std::env::var("GPUI_SURFACE_SIZE").unwrap_or_default();
            let (width, height) = match size.split_once('x') {
                Some((w, h)) => (w.parse().expect("width"), h.parse().expect("height")),
                None => size.parse().map(|s| (s, s)).unwrap_or((256, 256)),
            };
            let mode = match std::env::var("GPUI_SURFACE_MODE").as_deref() {
                Ok("upload") => Mode::Upload,
                Ok("pipelined") => Mode::Pipelined,
                _ => Mode::Surface,
            };
            let copies = match mode {
                Mode::Surface => 0,
                Mode::Upload => 1,
                Mode::Pipelined => RING,
            };
            let tiles = (0..count)
                .map(|_| {
                    let bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
                    let texture = texture(&device, (width, height), D3D11_USAGE_DEFAULT, bind, 0);
                    let staging = (0..copies)
                        .map(|_| texture_staging(&device, (width, height)))
                        .collect();
                    let (mut target, mut view) = (None, None);
                    // SAFETY: the texture was made on `device` with both bindings.
                    unsafe {
                        device
                            .CreateRenderTargetView(&texture, None, Some(&mut target))
                            .expect("target view");
                        device
                            .CreateShaderResourceView(&texture, None, Some(&mut view))
                            .expect("resource view");
                    }
                    Tile {
                        texture,
                        target: target.expect("target"),
                        view: view.expect("view"),
                        staging,
                        image: None,
                    }
                })
                .collect();
            Self {
                device,
                context,
                tiles,
                width,
                height,
                mode,
                started: Instant::now(),
                frame: 0,
                stats: Stats::new(),
            }
        }

        /// Renders this frame's content into every tile on the GPU: a colour moving with time.
        fn render_tiles(&self) {
            let t = self.started.elapsed().as_secs_f32();
            for (i, tile) in self.tiles.iter().enumerate() {
                let phase = t * 0.5 + i as f32 * 0.37;
                let colour = [
                    0.5 + 0.5 * phase.sin(),
                    0.5 + 0.5 * (phase + 2.1).sin(),
                    0.5 + 0.5 * (phase + 4.2).sin(),
                    1.,
                ];
                // SAFETY: the view belongs to this device; GPUI renders on this thread.
                unsafe { self.context.ClearRenderTargetView(&tile.target, &colour) };
            }
        }

        /// The upload paths: each tile copied to the CPU and made a new image, from this
        /// frame's copy, or (pipelined) the one made two frames ago.
        fn read_back(&mut self, window: &mut Window) {
            let (width, height) = (self.width as usize, self.height as usize);
            let (write, read) = match self.mode {
                Mode::Pipelined => (self.frame % RING, (self.frame + 1) % RING),
                _ => (0, 0),
            };
            let ready = self.mode != Mode::Pipelined || self.frame >= RING - 1;
            self.frame += 1;
            for tile in &mut self.tiles {
                let mut pixels = vec![0u8; width * height * 4];
                // SAFETY: the staging textures are CPU-readable and the same size as the tile;
                // the mapped rows are read within the map.
                unsafe {
                    self.context
                        .CopyResource(&tile.staging[write], &tile.texture);
                    if !ready {
                        continue;
                    }
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&tile.staging[read], 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .expect("map");
                    for row in 0..height {
                        let src = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
                        std::ptr::copy_nonoverlapping(
                            src,
                            pixels[row * width * 4..].as_mut_ptr(),
                            width * 4,
                        );
                    }
                    self.context.Unmap(&tile.staging[read], 0);
                }
                let frame = image::RgbaImage::from_raw(self.width, self.height, pixels)
                    .expect("tile pixels");
                if let Some(old) = tile
                    .image
                    .replace(Arc::new(RenderImage::new([image::Frame::new(frame)])))
                {
                    window.drop_image(old).ok();
                }
            }
        }
    }

    fn texture_staging(device: &ID3D11Device, size: (u32, u32)) -> ID3D11Texture2D {
        texture(
            device,
            size,
            D3D11_USAGE_STAGING,
            0,
            D3D11_CPU_ACCESS_READ.0 as u32,
        )
    }

    struct StressView {
        stress: Rc<RefCell<Option<Stress>>>,
    }

    impl Render for StressView {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            window.request_animation_frame();
            let stress = self.stress.clone();
            div().size_full().bg(gpui::black()).child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let mut stress = stress.borrow_mut();
                        let Some((device, context)) = window.d3d11_device() else {
                            return;
                        };
                        // A lost device is made again: textures from the old one can't be drawn.
                        if stress
                            .as_ref()
                            .is_none_or(|s| s.device.as_raw() != device.as_raw())
                        {
                            *stress = Some(Stress::new(device, context));
                        }
                        let stress = stress.as_mut().expect("just made");
                        let started = Instant::now();
                        stress.render_tiles();
                        if stress.mode != Mode::Surface {
                            stress.read_back(window);
                        }
                        let columns = (stress.tiles.len() as f32).sqrt().ceil().max(1.) as usize;
                        let cell = bounds.size.width.min(bounds.size.height) / columns as f32;
                        for (i, tile) in stress.tiles.iter().enumerate() {
                            let at = Bounds::new(
                                point(
                                    bounds.origin.x + cell * (i % columns) as f32,
                                    bounds.origin.y + cell * (i / columns) as f32,
                                ),
                                size(cell, cell),
                            );
                            match (stress.mode, &tile.image) {
                                (Mode::Surface, _) => window.paint_surface(at, tile.view.clone()),
                                (_, Some(image)) => {
                                    window
                                        .paint_image(
                                            at,
                                            at,
                                            Corners::default(),
                                            image.clone(),
                                            0,
                                            false,
                                        )
                                        .ok();
                                }
                                (_, None) => {}
                            }
                        }
                        let work = started.elapsed().as_secs_f64();
                        stress.stats.record(started, work);
                    },
                )
                .size_full(),
            )
        }
    }

    pub fn run() {
        application().run(|cx: &mut App| {
            cx.open_window(
                WindowOptions {
                    focus: true,
                    ..Default::default()
                },
                |_, cx| {
                    cx.new(|_| StressView {
                        stress: Rc::default(),
                    })
                },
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
