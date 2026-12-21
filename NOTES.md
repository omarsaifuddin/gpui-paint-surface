# Windows `paint_surface` for GPUI: what was built and measured

Material for a discussion in `zed-industries/gpui` (not `zed`), following its
`docs/feature-process.md`: the evidence and the notes to write it from, not a post.

## Why it matters

An application that produces images on the GPU (video, cameras, 3D views, shader effects)
can only show them on Windows by copying each frame back to the CPU and uploading it again as
a `RenderImage`, because `Window::paint_surface` exists only on macOS (`CVPixelBuffer`) and
the D3D11 renderer's `draw_surfaces` is a stub. Related: zed-industries/zed discussion
#64849 (same contract proposed for D3D11; no maintainer reply as of Oct 28), #60572 (a
wider compositor), #61291 (BGRA `CVPixelBuffer`).

## What it is

`Window::paint_surface(bounds, ID3D11ShaderResourceView)` on Windows, mirroring the macOS
signature: the view must be of a 2D texture made on the window renderer's D3D11 device. The
renderer draws it with the polychrome sprite shaders (same bounds, content mask, straight
alpha blend as an image, no atlas tile), one instance per surface from a buffer of its own,
binding each surface's view. A view from another device is skipped. The application renders
into the texture and finishes writing before the frame is drawn; GPUI adds no
synchronization. The application gets the device from the renderer crate
(`gpui_renderer_d3d11::external::device()` here: a placeholder, see open questions).

Changes in `vendor/gpui`: `gpui/src/scene.rs` (`PaintSurface.texture` on Windows),
`gpui/src/window.rs` (`paint_surface` on Windows), `gpui/Cargo.toml` (Direct3D11 feature),
`gpui_renderer_d3d11/src/directx_renderer.rs` (`draw_surfaces`, `surface_sprite`, the
surface pipeline), `gpui_renderer_d3d11.rs` (device access), `RELEASE_NOTES.md`, and the
example `gpui/examples/surface_stress.rs`.

## Measurements

RTX 3070 Ti, Windows 11, 1600x1000 window on a 144 Hz display, release builds. CPU is one
core, GPU the process's 3D engine utilization; 10 s per run, two rounds, interleaved.

`cargo run -p gpui --example surface_stress --release`: N tiles cleared to a moving colour on
the GPU every frame, shown with `paint_surface` or (`GPUI_SURFACE_MODE=upload`) copied to a
staging texture, mapped, and uploaded as a new `RenderImage` each frame, the only option
today. Both reach the display's 168 fps.

| Tiles | Surface CPU / GPU | Upload CPU / GPU |
|---|---|---|
| 4 x 256² | 4-6% / 3.6-3.7% | 37-38% / 14.3-14.4% |
| 16 x 256² | 5-6% / 7.4-7.5% | 37-40% / 16.6-17.1% |
| 64 x 256² | 6-8% / 10.2-11.8% | 109-110% / 52.5-52.7% |
| 16 x 512² | 4% / 6.3-6.4% | 71-72% / 46.2-46.3% |

In an application (LARPlayer's liquid glass bubbles: ~20 panels rendered per frame by
LiquidGlass's shaders on GPUI's device), switching from an earlier atlas-based route to
`paint_surface` is pixel-identical (every pixel compared) and slightly cheaper at the display
rate: 11.6-12.0% GPU against 13.2-16.3%, GPUI frame GPU time 0.39-0.40 ms against
0.45-0.59 ms (`GPUI_FRAME_TIMING=1`). At 45 fps they're within noise (7.7-9.2% vs 8.6-8.7%).
Before either, the same glass on its own OpenGL context with a read back cost ~137% of a core.

## Open questions for maintainers

- **Getting the device.** The view must be on the renderer's device; how should an
  application reach it? A platform-crate helper keyed by window, rather than the global
  used here.
- **Other backends.** Implemented on D3D11 only. wgpu (Linux) would take a `wgpu::Texture`
  on GPUI's device (#64849 asks for no wgpu types in `gpui`); LARPlayer's wgpu path still uses
  an atlas hook. macOS already has `CVPixelBuffer` surfaces. Not tested: other GPUs,
  WARP, device loss with live surfaces.
- **Synchronization and lifetime.** Same device and immediate context, so command order
  serializes writes before the frame; cross-device textures would need a keyed mutex or
  fence, which #64849 leaves to the caller.
- **Formats.** Any sampleable 2D view is drawn as straight-alpha RGBA; no YUV.
- **Tests.** None yet beyond the example; a headless test drawing a known texture and
  reading the frame back would be the regression test their rules ask for.
