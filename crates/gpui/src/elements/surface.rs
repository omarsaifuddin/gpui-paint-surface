use crate::{
    AlphaMode, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
    ObjectFit, Pixels, Size, Style, StyleRefinement, Styled, SurfaceSource, Window, gpu_surface,
};
use refineable::Refineable;

/// An element showing GPU content the application renders: a video frame, a texture or an
/// offscreen pass ([`SurfaceSource`]), with the style's corner radii and opacity.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    alpha_mode: AlphaMode,
    style: StyleRefinement,
}

/// Create a new surface element.
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        alpha_mode: AlphaMode::Straight,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the content, used when its size is known (video frames and
    /// textures); a pass fills the bounds.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }

    /// Set how the content's alpha combines with what's beneath it.
    pub fn alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.alpha_mode = alpha_mode;
        self
    }
}

/// The content's size in pixels, where the source knows it.
fn source_size(source: &SurfaceSource) -> Option<Size<crate::DevicePixels>> {
    match source {
        #[cfg(target_vendor = "apple")]
        SurfaceSource::Surface(frame) => Some(crate::size(
            objc2_core_video::CVPixelBufferGetWidth(frame).into(),
            objc2_core_video::CVPixelBufferGetHeight(frame).into(),
        )),
        #[cfg(target_vendor = "apple")]
        SurfaceSource::MetalTexture(texture) => {
            use objc2_metal::MTLTexture as _;
            Some(crate::size(texture.width().into(), texture.height().into()))
        }
        #[cfg(target_os = "windows")]
        SurfaceSource::D3D11Texture(texture) => texture
            .size()
            .map(|(width, height)| crate::size((width as i32).into(), (height as i32).into())),
        _ => None,
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let mut style = Style::default();
        style.refine(&self.style);
        let new_bounds = match source_size(&self.source) {
            Some(size) => self.object_fit.get_bounds(bounds, size),
            None => bounds,
        };
        let corner_radii = style.corner_radii.to_pixels(window.rem_size());
        let surface = gpu_surface(new_bounds, self.source.clone())
            .corner_radii(corner_radii)
            .alpha_mode(self.alpha_mode);
        window.with_element_opacity(style.opacity, |window| window.paint_gpu_surface(surface));
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IntoElement, TestAppContext, canvas, point, px, size};
    use std::sync::Arc;

    fn last_surface(window: &mut crate::VisualTestContext) -> crate::PaintSurface {
        window
            .update(|window, _| window.rendered_frame.scene.surfaces.last().cloned())
            .expect("a surface")
    }

    /// At a fractional scale both edges snap to device pixels, so a surface's size is what
    /// `snapped_size` reports (not its rounded logical width).
    #[crate::test]
    fn surfaces_snap_both_edges_at_fractional_scale(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.5);
        let bounds = Bounds::new(point(px(10.3), px(0.)), size(px(10.3), px(20.)));
        window.draw(
            point(px(0.), px(0.)),
            size(px(100.), px(100.)),
            move |_, _| {
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        window.paint_gpu_surface(gpu_surface(
                            bounds,
                            SurfaceSource::Renderer(Arc::new(())),
                        ));
                    },
                )
                .size_full()
                .into_any_element()
            },
        );
        let snapped = window.update(|window, _| window.snapped_size(bounds));
        let painted = last_surface(window);
        // 10.3..20.6 logical is 15.45..30.9 device: snapped to 15..31, 16 wide (the width
        // alone, 15.45, would round to 15).
        assert_eq!(painted.bounds.origin.x.0, 15.);
        assert_eq!(painted.bounds.size.width.0, 16.);
        assert_eq!(snapped.width.0, 16);
    }

    /// The element passes on its style's corner radii (scaled) and opacity, and its alpha
    /// mode, whatever the platform.
    #[crate::test]
    fn the_element_carries_corners_opacity_and_alpha_mode(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.5);
        window.draw(point(px(0.), px(0.)), size(px(40.), px(40.)), |_, _| {
            surface(SurfaceSource::Renderer(Arc::new(())))
                .size_full()
                .rounded(px(4.))
                .opacity(0.5)
                .alpha_mode(AlphaMode::Premultiplied)
                .into_any_element()
        });
        let painted = last_surface(window);
        assert_eq!(painted.corner_radii.top_left.0, 6.);
        assert_eq!(painted.opacity, 0.5);
        assert_eq!(painted.alpha_mode, AlphaMode::Premultiplied);
    }
}
