//! GPU surfaces on the wgpu renderer, drawn headlessly and read back: orientation, opacity,
//! alpha modes, sRGB textures, corners, clipping, passes recorded into the frame, and sources
//! that must be skipped (another device, another renderer's payload).

use std::sync::Arc;

use gpui::{
    AlphaMode, Bounds, ContentMask, Corners, DevicePixels, PaintSurface, PlatformHeadlessRenderer,
    ScaledPixels, Scene, SurfaceSource, point, size,
};

use super::WgpuHeadlessRenderer;
use crate::{WgpuSurfacePass, WgpuTexture, surface};

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

fn renderer() -> WgpuHeadlessRenderer {
    WgpuHeadlessRenderer::new().expect("headless wgpu renderer")
}

fn device(r: &WgpuHeadlessRenderer) -> (wgpu::Device, wgpu::Queue) {
    ((*r.context.device).clone(), (*r.context.queue).clone())
}

/// A `width`-wide texture of RGBA texels (top row first).
fn texture(
    r: &WgpuHeadlessRenderer,
    width: u32,
    texels: &[[u8; 4]],
    format: wgpu::TextureFormat,
) -> WgpuTexture {
    let (device, queue) = device(r);
    texture_on(&device, &queue, width, texels, format)
}

fn texture_on(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    texels: &[[u8; 4]],
    format: wgpu::TextureFormat,
) -> WgpuTexture {
    let height = texels.len() as u32 / width;
    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test surface"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let bytes: Vec<u8> = texels.iter().flatten().copied().collect();
    queue.write_texture(
        texture.as_image_copy(),
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: None,
        },
        extent,
    );
    WgpuTexture::new(device, &texture).unwrap()
}

fn solid(r: &WgpuHeadlessRenderer, color: [u8; 4]) -> SurfaceSource {
    surface(texture(r, 1, &[color], wgpu::TextureFormat::Rgba8Unorm))
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<ScaledPixels> {
    Bounds {
        origin: point(ScaledPixels(x), ScaledPixels(y)),
        size: size(ScaledPixels(w), ScaledPixels(h)),
    }
}

fn paint(source: SurfaceSource, bounds: Bounds<ScaledPixels>) -> PaintSurface {
    PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
        opacity: 1.,
        alpha_mode: AlphaMode::Straight,
        source,
    }
}

fn render(r: &mut WgpuHeadlessRenderer, surfaces: Vec<PaintSurface>) -> image::RgbaImage {
    let mut scene = Scene::default();
    for s in surfaces {
        scene.insert_primitive(s);
    }
    scene.finish();
    r.render_scene_to_image(&scene, size(DevicePixels(64), DevicePixels(64)))
        .expect("render")
}

#[track_caller]
fn assert_near(image: &image::RgbaImage, x: u32, y: u32, want: [u8; 4]) {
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
    let mut r = renderer();
    let rows = [[RED, RED, GREEN, GREEN], [BLUE, BLUE, WHITE, WHITE]];
    let texels: Vec<_> = (0..4).flat_map(|y| rows[y / 2]).collect();
    let quad = surface(texture(&r, 4, &texels, wgpu::TextureFormat::Rgba8Unorm));
    let image = render(&mut r, vec![paint(quad, rect(0., 0., 64., 64.))]);
    assert_near(&image, 16, 16, RED);
    assert_near(&image, 48, 16, GREEN);
    assert_near(&image, 16, 48, BLUE);
    assert_near(&image, 48, 48, WHITE);
}

#[test]
fn bgra_textures_read_as_colours_too() {
    let mut r = renderer();
    // B, G, R, A in memory.
    let red = surface(texture(
        &r,
        1,
        &[[0, 0, 255, 255]],
        wgpu::TextureFormat::Bgra8Unorm,
    ));
    let image = render(&mut r, vec![paint(red, rect(0., 0., 64., 64.))]);
    assert_near(&image, 32, 32, RED);
}

#[test]
fn opacity_and_alpha_modes() {
    let mut r = renderer();
    let base = paint(solid(&r, WHITE), rect(0., 0., 64., 64.));
    let mut faded = paint(solid(&r, RED), rect(0., 0., 64., 16.));
    faded.opacity = 0.5;
    let mut straight = paint(solid(&r, [0, 0, 255, 128]), rect(0., 16., 64., 16.));
    straight.alpha_mode = AlphaMode::Straight;
    let mut premultiplied = paint(solid(&r, [0, 0, 128, 128]), rect(0., 32., 64., 16.));
    premultiplied.alpha_mode = AlphaMode::Premultiplied;
    let mut opaque = paint(solid(&r, [0, 255, 0, 0]), rect(0., 48., 64., 16.));
    opaque.alpha_mode = AlphaMode::Opaque;
    let image = render(&mut r, vec![base, faded, straight, premultiplied, opaque]);
    assert_near(&image, 32, 8, [255, 128, 128, 255]);
    assert_near(&image, 32, 24, [127, 127, 255, 255]);
    assert_near(&image, 32, 40, [127, 127, 255, 255]);
    assert_near(&image, 32, 56, GREEN);
}

#[test]
fn srgb_textures_show_their_stored_texels() {
    let mut r = renderer();
    let grey = [100, 150, 200, 255];
    let srgb = surface(texture(&r, 1, &[grey], wgpu::TextureFormat::Rgba8UnormSrgb));
    let image = render(&mut r, vec![paint(srgb, rect(0., 0., 64., 64.))]);
    assert_near(&image, 32, 32, grey);
}

#[test]
fn corners_and_clipping() {
    let mut r = renderer();
    let base = paint(solid(&r, WHITE), rect(0., 0., 64., 64.));
    let mut rounded = paint(solid(&r, RED), rect(0., 0., 64., 64.));
    rounded.corner_radii = Corners::all(ScaledPixels(20.));
    let mut clipped = paint(solid(&r, GREEN), rect(0., 0., 64., 64.));
    clipped.content_mask = ContentMask {
        bounds: rect(24., 24., 16., 16.),
    };
    let image = render(&mut r, vec![base, rounded, clipped]);
    assert_near(&image, 1, 1, WHITE);
    assert_near(&image, 10, 32, RED);
    assert_near(&image, 32, 32, GREEN);
}

#[derive(Debug)]
struct ClearPass {
    texture: wgpu::Texture,
    color: wgpu::Color,
    runs: std::sync::atomic::AtomicU32,
}

impl WgpuSurfacePass for ClearPass {
    fn encode(&self, ctx: &mut crate::WgpuSurfaceContext<'_>) -> anyhow::Result<WgpuTexture> {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let view = self.texture.create_view(&Default::default());
        ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(self.color),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            ..Default::default()
        });
        WgpuTexture::from_view(ctx.device, &self.texture, view)
    }
}

#[test]
fn passes_record_into_the_frame_and_replay() {
    let mut r = renderer();
    let (device, _) = device(&r);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pass target"),
        size: wgpu::Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let pass = Arc::new(ClearPass {
        texture: target,
        color: wgpu::Color::BLUE,
        runs: Default::default(),
    });
    let mut first = Scene::default();
    first.insert_primitive(paint(solid(&r, WHITE), rect(0., 0., 64., 64.)));
    first.insert_primitive(paint(
        surface(pass.clone() as Arc<dyn WgpuSurfacePass>),
        rect(0., 0., 32., 64.),
    ));
    first.finish();
    let mut second = Scene::default();
    second.replay(0..first.len(), &first);
    second.finish();
    let frame = size(DevicePixels(64), DevicePixels(64));
    r.render_scene_to_image(&first, frame).unwrap();
    let image = r.render_scene_to_image(&second, frame).unwrap();
    assert_near(&image, 16, 32, BLUE);
    assert_near(&image, 48, 32, WHITE);
    assert_eq!(pass.runs.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[test]
fn sources_it_cant_draw_are_skipped() {
    let mut r = renderer();
    let base = paint(solid(&r, WHITE), rect(0., 0., 64., 64.));
    let other_renderer = paint(
        SurfaceSource::Renderer(Arc::new(())),
        rect(0., 0., 64., 64.),
    );
    let (other_device, other_queue) = gpui::block_on(async {
        r.context
            .adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
    })
    .expect("a second device");
    let foreign = paint(
        surface(texture_on(
            &other_device,
            &other_queue,
            1,
            &[RED],
            wgpu::TextureFormat::Rgba8Unorm,
        )),
        rect(0., 0., 64., 32.),
    );
    let green = paint(solid(&r, GREEN), rect(0., 32., 64., 32.));
    let image = render(&mut r, vec![base, other_renderer, foreign, green]);
    assert_near(&image, 32, 16, WHITE);
    assert_near(&image, 32, 48, GREEN);
}

#[test]
#[ignore = "registration trusts the device supplied alongside the texture"]
fn regression_mislabelled_texture_is_rejected() {
    let r = renderer();
    let (local, _) = device(&r);
    let (other, queue) = gpui::block_on(async {
        r.context
            .adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
    })
    .expect("a second device");
    let foreign = texture_on(&other, &queue, 1, &[RED], wgpu::TextureFormat::Rgba8Unorm);
    assert!(WgpuTexture::new(&local, foreign.view.texture()).is_err());
}

#[test]
fn textures_it_cant_sample_are_rejected_when_made() {
    let r = renderer();
    let (device, _) = device(&r);
    let no_binding = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    assert!(WgpuTexture::new(&device, &no_binding).is_err());
    let array = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 2,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    assert!(WgpuTexture::new(&device, &array).is_err());
}

#[test]
fn dropped_surface_textures_are_pruned_from_bind_group_cache() {
    let mut r = renderer();
    for step in 0..20u8 {
        let transient = surface(texture(
            &r,
            1,
            &[[step, 0, 0, 255]],
            wgpu::TextureFormat::Rgba8Unorm,
        ));
        render(&mut r, vec![paint(transient, rect(0., 0., 64., 64.))]);
    }
    let live = solid(&r, WHITE);
    render(&mut r, vec![paint(live, rect(0., 0., 64., 64.))]);
    assert_eq!(r.core.resources.surface_bind_groups.len(), 1);
    render(&mut r, vec![]);
    assert!(r.core.resources.surface_bind_groups.is_empty());
}

#[test]
fn premultiplied_surfaces_preserve_additive_glow_and_bright_highlights() {
    let mut r = renderer();
    let base = paint(solid(&r, [0, 0, 0, 255]), rect(0., 0., 64., 64.));
    let mut additive = paint(
        surface(texture(
            &r,
            1,
            &[[200, 100, 0, 0]],
            wgpu::TextureFormat::Rgba8Unorm,
        )),
        rect(0., 0., 64., 32.),
    );
    additive.alpha_mode = AlphaMode::Premultiplied;
    let mut bright = paint(
        surface(texture(
            &r,
            1,
            &[[200, 0, 0, 51]],
            wgpu::TextureFormat::Rgba8Unorm,
        )),
        rect(0., 32., 64., 32.),
    );
    bright.alpha_mode = AlphaMode::Premultiplied;
    let image = render(&mut r, vec![base, additive, bright]);
    assert_near(&image, 32, 16, [200, 100, 0, 255]);
    assert_near(&image, 32, 48, [200, 0, 0, 255]);
}
