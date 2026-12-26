//! GPU surfaces on D3D11, drawn headlessly into a hidden window's target and read back:
//! orientation and channel order, opacity, alpha modes, sRGB views, corners, clipping, draw
//! order among surfaces, images and glyph-like sprites, a view of a lower mip, offscreen passes
//! and their state isolation, device recovery, and sources the renderer must skip.

// D3D11 passes aren't Send: GPUI runs them on its render thread.
#![allow(clippy::arc_with_non_send_sync)]

use std::{borrow::Cow, sync::Arc};

use gpui::{
    AlphaMode, AtlasKey, Bounds, ContentMask, Corners, DevicePixels, Hsla, ImageId,
    MonochromeSprite, PaintSurface, PolychromeSprite, Primitive, RenderImageParams,
    RenderSvgParams, ScaledPixels, Scene, SurfaceSource, SurfaceTexture, TransformationMatrix,
    WindowBackgroundAppearance, point, size,
};
use image::RgbaImage;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
};
use windows::core::{Interface as _, w};

use crate::{D3D11Renderer, D3D11Session, FontRenderingParams};

const SIDE: i32 = 64;
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

struct Harness {
    renderer: D3D11Renderer,
    device: ID3D11Device,
    hwnd: windows::Win32::Foundation::HWND,
}

impl Drop for Harness {
    fn drop(&mut self) {
        // SAFETY: the window was made by this harness, on this thread.
        unsafe { DestroyWindow(self.hwnd).ok() };
    }
}

fn harness() -> Harness {
    harness_on(&D3D11Session::new(true).expect("D3D11 session"))
}

fn harness_on(session: &D3D11Session) -> Harness {
    // SAFETY: a hidden popup of a system class, destroyed with the harness.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            SIDE,
            SIDE,
            None,
            None,
            None,
            None,
        )
    }
    .expect("window");
    let params = FontRenderingParams {
        gamma_ratios: [0.; 4],
        grayscale_enhanced_contrast: 1.,
        subpixel_enhanced_contrast: 1.,
        is_bgr: false,
    };
    let mut renderer = session.create_renderer(hwnd, params).expect("renderer");
    renderer.resize(size(DevicePixels(SIDE), DevicePixels(SIDE)));
    let (device, _) = renderer.device().expect("device");
    Harness {
        renderer,
        device,
        hwnd,
    }
}

/// A texture of `mips` (each level's texels, top row first), and a view of level `view_mip`.
fn texture(
    device: &ID3D11Device,
    width: u32,
    mips: &[Vec<[u8; 4]>],
    view_mip: u32,
) -> ID3D11ShaderResourceView {
    let height = mips[0].len() as u32 / width;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: mips.len() as u32,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data: Vec<D3D11_SUBRESOURCE_DATA> = mips
        .iter()
        .enumerate()
        .map(|(level, texels)| D3D11_SUBRESOURCE_DATA {
            pSysMem: texels.as_ptr().cast(),
            SysMemPitch: (width >> level).max(1) * 4,
            SysMemSlicePitch: 0,
        })
        .collect();
    let view_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: view_mip,
                MipLevels: 1,
            },
        },
    };
    // SAFETY: `data` points at live texels of each level's size for the call.
    unsafe {
        let mut tex = None;
        device
            .CreateTexture2D(&desc, Some(data.as_ptr()), Some(&mut tex))
            .unwrap();
        let mut view = None;
        device
            .CreateShaderResourceView(&tex.unwrap(), Some(&view_desc), Some(&mut view))
            .unwrap();
        view.unwrap()
    }
}

fn solid(device: &ID3D11Device, color: [u8; 4]) -> ID3D11ShaderResourceView {
    texture(device, 1, &[vec![color]], 0)
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<ScaledPixels> {
    Bounds {
        origin: point(ScaledPixels(x), ScaledPixels(y)),
        size: size(ScaledPixels(w), ScaledPixels(h)),
    }
}

fn surface(source: impl Into<SurfaceSource>, bounds: Bounds<ScaledPixels>) -> PaintSurface {
    PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
        opacity: 1.,
        alpha_mode: AlphaMode::Straight,
        source: source.into(),
    }
}

fn render(renderer: &mut D3D11Renderer, surfaces: Vec<PaintSurface>) -> RgbaImage {
    render_primitives(
        renderer,
        surfaces.into_iter().map(Primitive::from).collect(),
    )
}

fn render_primitives(renderer: &mut D3D11Renderer, primitives: Vec<Primitive>) -> RgbaImage {
    let mut scene = Scene::default();
    for primitive in primitives {
        scene.insert_primitive(primitive);
    }
    scene.finish();
    renderer
        .render_to_image(&scene, WindowBackgroundAppearance::Opaque)
        .expect("render")
}

/// A texture of one format and colour, viewed as `view_format`.
fn formatted(
    device: &ID3D11Device,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    view_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    texel: [u8; 4],
) -> ID3D11ShaderResourceView {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: texel.as_ptr().cast(),
        SysMemPitch: 4,
        SysMemSlicePitch: 0,
    };
    let view_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: view_format,
        ViewDimension: windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    // SAFETY: `data` points at the live texel for the call.
    unsafe {
        let mut tex = None;
        device
            .CreateTexture2D(&desc, Some(&data), Some(&mut tex))
            .unwrap();
        let mut view = None;
        device
            .CreateShaderResourceView(&tex.unwrap(), Some(&view_desc), Some(&mut view))
            .unwrap();
        view.unwrap()
    }
}

/// A polychrome atlas image of one BGRA colour, as GPUI draws `img`.
fn image(
    renderer: &D3D11Renderer,
    id: usize,
    bgra: [u8; 4],
    bounds: Bounds<ScaledPixels>,
) -> Primitive {
    let bytes: Vec<u8> = (0..16).flat_map(|_| bgra).collect();
    let tile = renderer
        .sprite_atlas()
        .get_or_insert_with(
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            }),
            &mut || {
                Ok(Some((
                    size(DevicePixels(4), DevicePixels(4)),
                    Cow::Owned(bytes.clone()),
                )))
            },
        )
        .unwrap()
        .unwrap();
    PolychromeSprite {
        order: 0,
        pad: 0,
        tile,
        grayscale: false.into(),
        opacity: 1.,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
    }
    .into()
}

/// A solid monochrome atlas sprite, the way text glyphs are drawn.
fn glyph(renderer: &D3D11Renderer, color: Hsla, bounds: Bounds<ScaledPixels>) -> Primitive {
    let tile = renderer
        .sprite_atlas()
        .get_or_insert_with(
            AtlasKey::Svg(RenderSvgParams {
                path: "solid".into(),
                size: size(DevicePixels(4), DevicePixels(4)),
            }),
            &mut || {
                Ok(Some((
                    size(DevicePixels(4), DevicePixels(4)),
                    Cow::Owned(vec![255; 16]),
                )))
            },
        )
        .unwrap()
        .unwrap();
    MonochromeSprite {
        order: 0,
        animation: Default::default(),
        tile,
        bounds,
        content_mask: ContentMask { bounds },
        color,
        transformation: TransformationMatrix::unit(),
    }
    .into()
}

/// A pass that clears its own target to a colour, leaving odd state bound behind it.
#[derive(Debug)]
struct ClearPass {
    texture: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    view: ID3D11ShaderResourceView,
    color: [f32; 4],
    runs: std::cell::Cell<u32>,
}

impl ClearPass {
    fn new(device: &ID3D11Device, color: [f32; 4]) -> Self {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 8,
            Height: 8,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            ..Default::default()
        };
        // SAFETY: plain creation on the test's device.
        unsafe {
            let mut texture = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .unwrap();
            let texture = texture.unwrap();
            let (mut target, mut view) = (None, None);
            device
                .CreateRenderTargetView(&texture, None, Some(&mut target))
                .unwrap();
            device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .unwrap();
            Self {
                texture,
                target: target.unwrap(),
                view: view.unwrap(),
                color,
                runs: Default::default(),
            }
        }
    }
}

impl gpui::D3D11Surface for ClearPass {
    fn encode(
        &self,
        _device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> anyhow::Result<SurfaceTexture> {
        let _ = &self.texture;
        self.runs.set(self.runs.get() + 1);
        // SAFETY: the target belongs to the window's device; the bindings are left behind
        // on purpose, to show GPUI's own state comes back.
        unsafe {
            context.ClearRenderTargetView(&self.target, &self.color);
            context.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: 1.,
                Height: 1.,
                MaxDepth: 1.,
                ..Default::default()
            }]));
            // GPUI sets its rasterizer state once, not per frame: a scissor left here would
            // clip everything it draws, unless the pass ran in a state of its own.
            let desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            _device.CreateRasterizerState(&desc, Some(&mut rasterizer))?;
            context.RSSetState(rasterizer.as_ref());
            context.RSSetScissorRects(Some(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            }]));
        }
        SurfaceTexture::new(self.view.clone())
    }
}

#[track_caller]
fn assert_near(image: &RgbaImage, x: u32, y: u32, want: [u8; 4]) {
    let got = image.get_pixel(x, y).0;
    let close = got
        .iter()
        .zip(want)
        .take(3)
        .all(|(&g, w)| g.abs_diff(w) <= 2);
    assert!(close, "pixel ({x}, {y}) is {got:?}, want {want:?}");
}

#[test]
fn orientation_and_channel_order() {
    let mut h = harness();
    // Top left red, top right green, bottom left blue, bottom right white, two texels each
    // way so linear filtering doesn't mix quadrants at the pixels tested.
    let rows = [[RED, RED, GREEN, GREEN], [BLUE, BLUE, WHITE, WHITE]];
    let texels = (0..4).flat_map(|y| rows[y / 2]).collect();
    let quad = texture(&h.device, 4, &[texels], 0);
    let image = render(&mut h.renderer, vec![surface(quad, rect(0., 0., 64., 64.))]);
    assert_near(&image, 16, 16, RED);
    assert_near(&image, 48, 16, GREEN);
    assert_near(&image, 16, 48, BLUE);
    assert_near(&image, 48, 48, WHITE);
}

#[test]
fn opacity_blends_over_what_is_beneath() {
    let mut h = harness();
    let mut red = surface(solid(&h.device, RED), rect(0., 0., 64., 64.));
    red.opacity = 0.5;
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            red,
        ],
    );
    assert_near(&image, 32, 32, [255, 128, 128, 255]);
}

#[test]
fn straight_alpha_texels_blend_like_an_image() {
    let mut h = harness();
    let half_blue = solid(&h.device, [0, 0, 255, 128]);
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            surface(half_blue, rect(0., 0., 64., 64.)),
        ],
    );
    assert_near(&image, 32, 32, [127, 127, 255, 255]);
}

#[test]
fn content_mask_clips() {
    let mut h = harness();
    let mut green = surface(solid(&h.device, GREEN), rect(0., 0., 64., 64.));
    green.content_mask = ContentMask {
        bounds: rect(0., 0., 32., 64.),
    };
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            green,
        ],
    );
    assert_near(&image, 16, 32, GREEN);
    assert_near(&image, 48, 32, WHITE);
}

#[test]
fn later_surfaces_draw_over_earlier_ones() {
    let mut h = harness();
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, RED), rect(0., 0., 40., 64.)),
            surface(solid(&h.device, BLUE), rect(24., 0., 40., 64.)),
        ],
    );
    assert_near(&image, 8, 32, RED);
    assert_near(&image, 32, 32, BLUE);
    assert_near(&image, 56, 32, BLUE);
}

#[test]
fn a_view_of_a_lower_mip_draws_that_level() {
    let mut h = harness();
    // Level 1 in quadrants: sized as level 0, it would be drawn twice too large.
    let rows = [[GREEN, GREEN, BLUE, BLUE], [RED, RED, WHITE, WHITE]];
    let level1 = (0..4).flat_map(|y| rows[y / 2]).collect();
    let view = texture(&h.device, 8, &[vec![RED; 64], level1], 1);
    let image = render(&mut h.renderer, vec![surface(view, rect(0., 0., 64., 64.))]);
    assert_near(&image, 16, 16, GREEN);
    assert_near(&image, 48, 16, BLUE);
    assert_near(&image, 48, 48, WHITE);
}

#[test]
fn a_view_from_another_device_is_skipped_and_the_rest_still_draw() {
    let mut h = harness();
    let mut other = None;
    // SAFETY: a plain device of its own; WARP if there's no second hardware device.
    unsafe {
        let made = D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut other),
            None,
            None,
        );
        if made.is_err() {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut other),
                None,
                None,
            )
            .unwrap();
        }
    }
    let foreign = solid(&other.unwrap(), RED);
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            surface(foreign, rect(0., 0., 64., 32.)),
            surface(solid(&h.device, GREEN), rect(0., 32., 64., 32.)),
        ],
    );
    assert_near(&image, 32, 16, WHITE);
    assert_near(&image, 32, 48, GREEN);
}

#[test]
fn a_view_of_a_texture_array_is_skipped() {
    let mut h = harness();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 2,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let texels = [RED, RED];
    let data = [0, 1].map(|i| D3D11_SUBRESOURCE_DATA {
        pSysMem: texels[i].as_ptr().cast(),
        SysMemPitch: 4,
        SysMemSlicePitch: 0,
    });
    // SAFETY: `data` points at live texels for the call.
    let view = unsafe {
        let mut tex = None;
        h.device
            .CreateTexture2D(&desc, Some(data.as_ptr()), Some(&mut tex))
            .unwrap();
        let mut view = None;
        h.device
            .CreateShaderResourceView(&tex.unwrap(), None, Some(&mut view))
            .unwrap();
        view.unwrap()
    };
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            surface(view, rect(0., 0., 64., 64.)),
        ],
    );
    assert_near(&image, 32, 32, WHITE);
}

#[test]
fn replaying_a_scene_draws_its_surfaces_again() {
    let mut h = harness();
    let mut first = Scene::default();
    first.insert_primitive(surface(solid(&h.device, BLUE), rect(0., 0., 64., 64.)));
    first.finish();
    let mut second = Scene::default();
    second.replay(0..first.len(), &first);
    second.finish();
    let image = h
        .renderer
        .render_to_image(&second, WindowBackgroundAppearance::Opaque)
        .unwrap();
    assert_near(&image, 32, 32, BLUE);
}

#[test]
fn the_window_device_is_the_session_device() {
    let session = D3D11Session::new(true).unwrap();
    let (a, b) = (harness_on(&session), harness_on(&session));
    assert_eq!(a.device.as_raw(), b.device.as_raw());
}

#[test]
fn premultiplied_texels_blend_like_their_straight_equivalent() {
    let mut h = harness();
    // Blue at half alpha, premultiplied: (0, 0, 128, 128).
    let mut half_blue = surface(solid(&h.device, [0, 0, 128, 128]), rect(0., 0., 64., 64.));
    half_blue.alpha_mode = AlphaMode::Premultiplied;
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            half_blue,
        ],
    );
    assert_near(&image, 32, 32, [127, 127, 255, 255]);
}

#[test]
fn opaque_surfaces_ignore_texel_alpha() {
    let mut h = harness();
    let mut clear_red = surface(solid(&h.device, [255, 0, 0, 0]), rect(0., 0., 64., 64.));
    clear_red.alpha_mode = AlphaMode::Opaque;
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            clear_red,
        ],
    );
    assert_near(&image, 32, 32, RED);
}

#[test]
fn srgb_views_show_the_stored_texels() {
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    };
    let mut h = harness();
    let grey = [100, 150, 200, 255];
    let srgb = formatted(
        &h.device,
        DXGI_FORMAT_R8G8B8A8_TYPELESS,
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        grey,
    );
    assert!(SurfaceTexture::new(srgb.clone()).unwrap().is_srgb());
    let image = render(&mut h.renderer, vec![surface(srgb, rect(0., 0., 64., 64.))]);
    assert_near(&image, 32, 32, grey);
}

#[test]
fn rounded_corners_clip_like_an_image() {
    let mut h = harness();
    let mut red = surface(solid(&h.device, RED), rect(0., 0., 64., 64.));
    red.corner_radii = Corners::all(ScaledPixels(20.));
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            red,
        ],
    );
    assert_near(&image, 1, 1, WHITE);
    assert_near(&image, 62, 62, WHITE);
    assert_near(&image, 32, 32, RED);
    assert_near(&image, 32, 1, RED);
}

#[test]
fn surfaces_interleave_with_images_and_glyphs() {
    let mut h = harness();
    let red_glyph = glyph(&h.renderer, gpui::red(), rect(16., 16., 32., 32.));
    let green_image = image(&h.renderer, 1, [0, 255, 0, 255], rect(0., 0., 32., 64.));
    let primitives = vec![
        surface(solid(&h.device, BLUE), rect(0., 0., 64., 64.)).into(),
        // Text over the surface…
        red_glyph,
        // …an image over both on the left, and a surface over all of it at the bottom right.
        green_image,
        surface(solid(&h.device, WHITE), rect(40., 40., 24., 24.)).into(),
    ];
    let image = render_primitives(&mut h.renderer, primitives);
    assert_near(&image, 56, 8, BLUE);
    assert_near(&image, 36, 24, RED);
    assert_near(&image, 8, 24, GREEN);
    assert_near(&image, 24, 24, GREEN);
    assert_near(&image, 52, 52, WHITE);
}

#[test]
fn passes_run_in_their_own_state_and_draw() {
    let mut h = harness();
    let pass = Arc::new(ClearPass::new(&h.device, [0., 1., 0., 1.]));
    let image = render(
        &mut h.renderer,
        vec![
            surface(
                pass.clone() as Arc<dyn gpui::D3D11Surface>,
                rect(0., 0., 32., 64.),
            ),
            // Drawn after the pass left its 1x1 viewport and own target bound.
            surface(solid(&h.device, BLUE), rect(32., 0., 32., 64.)),
        ],
    );
    assert_near(&image, 16, 32, GREEN);
    assert_near(&image, 48, 32, BLUE);
    assert_eq!(pass.runs.get(), 1);
}

#[test]
fn regression_pass_does_not_inherit_another_pass_viewport() {
    #[derive(Debug)]
    struct Probe {
        clear: ClearPass,
        inherited: std::cell::Cell<Option<bool>>,
    }

    impl gpui::D3D11Surface for Probe {
        fn encode(
            &self,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
        ) -> anyhow::Result<SurfaceTexture> {
            let mut viewport = D3D11_VIEWPORT::default();
            let mut count = 1;
            // SAFETY: count describes one writable viewport, alive through the call.
            unsafe { context.RSGetViewports(&mut count, Some(&mut viewport)) };
            self.inherited.set(Some(
                count == 1 && viewport.Width == 1. && viewport.Height == 1.,
            ));
            gpui::D3D11Surface::encode(&self.clear, device, context)
        }
    }

    let mut h = harness();
    let first = Arc::new(ClearPass::new(&h.device, [1., 0., 0., 1.]));
    let second = Arc::new(Probe {
        clear: ClearPass::new(&h.device, [0., 1., 0., 1.]),
        inherited: Default::default(),
    });
    let passes = vec![
        surface(
            first.clone() as Arc<dyn gpui::D3D11Surface>,
            rect(0., 0., 64., 64.),
        ),
        surface(
            second.clone() as Arc<dyn gpui::D3D11Surface>,
            rect(0., 0., 32., 32.),
        ),
    ];
    let image = render(&mut h.renderer, passes);
    assert_near(&image, 16, 16, GREEN);
    assert_eq!(first.runs.get(), 1);
    assert_eq!(second.inherited.get(), Some(false));
}

#[test]
fn a_replayed_scene_runs_its_passes_again() {
    let mut h = harness();
    let pass = Arc::new(ClearPass::new(&h.device, [1., 0., 0., 1.]));
    let mut first = Scene::default();
    first.insert_primitive(surface(
        pass.clone() as Arc<dyn gpui::D3D11Surface>,
        rect(0., 0., 64., 64.),
    ));
    first.finish();
    let mut second = Scene::default();
    second.replay(0..first.len(), &first);
    second.finish();
    h.renderer
        .render_to_image(&first, WindowBackgroundAppearance::Opaque)
        .unwrap();
    let image = h
        .renderer
        .render_to_image(&second, WindowBackgroundAppearance::Opaque)
        .unwrap();
    assert_near(&image, 32, 32, RED);
    assert_eq!(pass.runs.get(), 2);
}

#[test]
fn sources_for_other_renderers_are_skipped() {
    let mut h = harness();
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, WHITE), rect(0., 0., 64., 64.)),
            surface(
                SurfaceSource::Renderer(Arc::new(())),
                rect(0., 0., 64., 64.),
            ),
            surface(solid(&h.device, GREEN), rect(0., 32., 64., 32.)),
        ],
    );
    assert_near(&image, 32, 16, WHITE);
    assert_near(&image, 32, 48, GREEN);
}

#[test]
fn after_device_recovery_old_textures_are_skipped_and_new_ones_draw() {
    let mut h = harness();
    let old = solid(&h.device, RED);
    let old_pass = Arc::new(ClearPass::new(&h.device, [1., 0., 0., 1.]));
    render(
        &mut h.renderer,
        vec![surface(
            old_pass as Arc<dyn gpui::D3D11Surface>,
            rect(0., 0., 8., 8.),
        )],
    );
    let replacement = D3D11Session::new(true).unwrap();
    replacement.recover_renderer(&mut h.renderer).unwrap();
    h.renderer.mark_drawable();
    let (device, _) = h.renderer.device().unwrap();
    assert_ne!(
        device.as_raw(),
        h.device.as_raw(),
        "recovery made a new device"
    );
    let pass = Arc::new(ClearPass::new(&device, [0., 0., 1., 1.]));
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&device, WHITE), rect(0., 0., 64., 64.)),
            surface(old, rect(0., 0., 64., 32.)),
            surface(pass as Arc<dyn gpui::D3D11Surface>, rect(0., 32., 64., 32.)),
        ],
    );
    assert_near(&image, 32, 16, WHITE);
    assert_near(&image, 32, 48, BLUE);
    h.device = device;
}

#[test]
fn premultiplied_surfaces_preserve_additive_glow_and_bright_highlights() {
    let mut h = harness();
    let mut additive = surface(solid(&h.device, [200, 100, 0, 0]), rect(0., 0., 64., 32.));
    additive.alpha_mode = AlphaMode::Premultiplied;
    let mut bright = surface(solid(&h.device, [200, 0, 0, 51]), rect(0., 32., 64., 32.));
    bright.alpha_mode = AlphaMode::Premultiplied;
    let image = render(
        &mut h.renderer,
        vec![
            surface(solid(&h.device, [0, 0, 0, 255]), rect(0., 0., 64., 64.)),
            additive,
            bright,
        ],
    );
    assert_near(&image, 32, 16, [200, 100, 0, 255]);
    assert_near(&image, 32, 48, [200, 0, 0, 255]);
}

#[test]
fn cached_pass_checking_device_in_needs_encode_on_isolates_state_after_recovery() {
    #[derive(Debug)]
    struct CachedPass {
        cached: std::cell::RefCell<Option<(usize, ClearPass)>>,
    }

    impl gpui::D3D11Surface for CachedPass {
        fn needs_encode_on(&self, device: &ID3D11Device) -> bool {
            self.cached
                .borrow()
                .as_ref()
                .is_none_or(|(id, _)| *id != device.as_raw() as usize)
        }

        fn encode(
            &self,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
        ) -> anyhow::Result<SurfaceTexture> {
            let id = device.as_raw() as usize;
            let mut slot = self.cached.borrow_mut();
            if slot.as_ref().is_none_or(|(made, _)| *made != id) {
                let clear = ClearPass::new(device, [0., 0., 1., 1.]);
                let out = gpui::D3D11Surface::encode(&clear, device, context)?;
                *slot = Some((id, clear));
                return Ok(out);
            }
            SurfaceTexture::new(slot.as_ref().unwrap().1.view.clone())
        }
    }

    let mut h = harness();
    let pass = Arc::new(CachedPass {
        cached: Default::default(),
    });
    // Frame 1 encodes on device 1; Frame 2 skips encoding (needs_encode_on == false).
    for _ in 0..2 {
        let image = render(
            &mut h.renderer,
            vec![surface(
                pass.clone() as Arc<dyn gpui::D3D11Surface>,
                rect(0., 0., 32., 64.),
            )],
        );
        assert_near(&image, 16, 32, BLUE);
    }
    assert_eq!(pass.cached.borrow().as_ref().unwrap().1.runs.get(), 1);

    // Device recovery creates device 2: needs_encode_on(&device2) returns true, so GPUI swaps
    // context state before ClearPass binds its 1x1 scissor rect, leaving the right half intact.
    let replacement = D3D11Session::new(true).unwrap();
    replacement.recover_renderer(&mut h.renderer).unwrap();
    h.renderer.mark_drawable();
    let (device, _) = h.renderer.device().unwrap();
    let image = render(
        &mut h.renderer,
        vec![
            surface(
                pass.clone() as Arc<dyn gpui::D3D11Surface>,
                rect(0., 0., 32., 64.),
            ),
            surface(solid(&device, GREEN), rect(32., 0., 32., 64.)),
        ],
    );
    assert_near(&image, 16, 32, BLUE);
    assert_near(&image, 48, 32, GREEN);
    h.device = device;
}
