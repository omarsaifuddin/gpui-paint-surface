//! `Window::paint_surface` on D3D11, drawn headlessly into a hidden window's target and read
//! back: orientation and channel order, opacity over what's beneath, clipping, draw order, a
//! view of a lower mip, and views the renderer must skip.

use gpui::{
    Bounds, ContentMask, DevicePixels, PaintSurface, ScaledPixels, Scene,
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

fn surface(texture: ID3D11ShaderResourceView, bounds: Bounds<ScaledPixels>) -> PaintSurface {
    PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        opacity: 1.,
        texture,
    }
}

fn render(renderer: &mut D3D11Renderer, surfaces: Vec<PaintSurface>) -> RgbaImage {
    let mut scene = Scene::default();
    for s in surfaces {
        scene.insert_primitive(s);
    }
    scene.finish();
    renderer
        .render_to_image(&scene, WindowBackgroundAppearance::Opaque)
        .expect("render")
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
