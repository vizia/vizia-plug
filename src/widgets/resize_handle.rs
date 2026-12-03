//! A resize handle for uniformly scaling a plugin GUI.
//!
//! Identical in behavior to the original [nih-plug resize handle for vizia](https://github.com/robbert-vdh/nih-plug/blob/master/nih_plug_vizia/src/widgets/resize_handle.rs),
//! slightly adjusted to the newer api.

use vizia::prelude::*;
use vizia::vg;

use super::WindowModel;

const MIN_SCALE_FACTOR: f64 = 0.5;

/// Applied while the cursor is over the triangle. Style this instead of `:hover`,
/// which applies to the whole rectangle.
const TRIANGLE_HOVER_CLASS: &str = "triangle-hover";

/// A resize handle placed at the bottom right of the window that lets you resize the window.
///
/// This changes the GUI's user scale factor.
/// The handle emits [`WindowEvent::SetUserScale`].
pub struct GlobalScaleResizeHandle {
    /// Will be set to `true` when dragging.
    drag_active: bool,

    /// The user scale factor when we started dragging.
    start_scale_factor: f64,
    /// The cursor position in physical window pixels when the drag started.
    start_physical_coordinates: (f32, f32),
    /// The last scale factor that was emitted.
    last_scale_factor: f64,
}

impl GlobalScaleResizeHandle {
    /// Create a resize handle at the bottom right of the window. This should be created at the top
    /// level. Dragging this handle around will cause the window to be resized.
    pub fn new(cx: &mut Context) -> Handle<'_, Self> {
        // Styling is done in the style sheet
        GlobalScaleResizeHandle {
            drag_active: false,
            start_scale_factor: 1.0,
            start_physical_coordinates: (0.0, 0.0),
            last_scale_factor: 1.0,
        }
        .build(cx, |_| {})
    }
}

impl GlobalScaleResizeHandle {
    fn update_triangle_hover(&self, cx: &mut EventContext, x: f32, y: f32) {
        if !cx.is_hovered() {
            cx.toggle_class(TRIANGLE_HOVER_CLASS, false);
            return;
        }

        let is_hovered = intersects_triangle(cx.bounds(), (x, y));
        cx.toggle_class(TRIANGLE_HOVER_CLASS, is_hovered);

        let cursor_icon = match is_hovered {
            true => CursorIcon::NwseResize,
            false => CursorIcon::Default,
        };
        cx.emit(WindowEvent::SetCursor(cursor_icon));
    }
}

impl View for GlobalScaleResizeHandle {
    fn element(&self) -> Option<&'static str> {
        Some("global-scale-resize-handle")
    }

    fn event(&mut self, cx: &mut EventContext, event: &mut Event) {
        event.map(|window_event, meta| match *window_event {
            WindowEvent::MouseDown(MouseButton::Left) => {
                // The handle is a triangle, so we should also interact with it as if it was a
                // triangle
                if intersects_triangle(cx.bounds(), (cx.mouse().cursor_x, cx.mouse().cursor_y)) {
                    cx.capture();
                    cx.set_active(true);
                    cx.emit(WindowEvent::SetCursor(CursorIcon::NwseResize));
                    cx.lock_cursor_icon();

                    self.drag_active = true;
                    self.start_scale_factor = cx
                        .try_data::<WindowModel>()
                        .map(|model| model.vizia_state.user_scale_factor())
                        .unwrap_or(1.0);
                    self.last_scale_factor = self.start_scale_factor;
                    self.start_physical_coordinates = (cx.mouse().cursor_x, cx.mouse().cursor_y);

                    meta.consume();
                } else {
                    // TODO: The click should be forwarded to the element behind the triangle
                }
            }
            WindowEvent::MouseUp(MouseButton::Left) => {
                if self.drag_active {
                    cx.release();
                    cx.set_active(false);
                    cx.unlock_cursor_icon();

                    self.drag_active = false;
                    self.update_triangle_hover(cx, cx.mouse().cursor_x, cx.mouse().cursor_y);
                }
            }
            WindowEvent::MouseLeave => {
                if !self.drag_active {
                    cx.toggle_class(TRIANGLE_HOVER_CLASS, false);
                }
            }
            WindowEvent::MouseMove(x, y) => {
                if !self.drag_active {
                    self.update_triangle_hover(cx, x, y);
                }

                if self.drag_active {
                    // Cursor positions are in physical pixels relative to the window's top left
                    // corner, so they don't change meaning when the scale factor changes.
                    // TODO: This may start doing fun things when the window grows so large that it
                    //       gets pushed upwards or leftwards
                    let (start_physical_x, start_physical_y) = self.start_physical_coordinates;
                    let new_scale_factor = (self.start_scale_factor
                        * (x / start_physical_x).max(y / start_physical_y) as f64)
                        .max(MIN_SCALE_FACTOR);

                    if new_scale_factor != self.last_scale_factor {
                        self.last_scale_factor = new_scale_factor;
                        // `WindowModel` stores this in the `ViziaState`, and the window is resized
                        // at the end of the frame
                        cx.emit(WindowEvent::SetUserScale(new_scale_factor));
                    }
                }
            }
            _ => {}
        });
    }

    fn draw(&self, cx: &mut DrawContext, canvas: &Canvas) {
        // We'll draw the handle directly as styling elements for this is going to be a bit tricky

        // These basics are taken directly from the default implementation of this function
        let bounds = cx.bounds();
        if bounds.w == 0.0 || bounds.h == 0.0 {
            return;
        }

        // Vizia applies the `opacity` style itself when drawing this view.
        let background_color = cx.background_color();
        let border_color = cx.border_color();
        let border_width = cx.border_width();

        let x = bounds.x + border_width / 2.0;
        let y = bounds.y + border_width / 2.0;
        let w = bounds.w - border_width;
        let h = bounds.h - border_width;

        let mut path = vg::PathBuilder::new();
        path.move_to((x, y));
        path.line_to((x, y + h));
        path.line_to((x + w, y + h));
        path.line_to((x + w, y));
        path.line_to((x, y));
        path.close();
        let path = path.snapshot();

        // Fill with background color
        let mut paint = vg::Paint::default();
        paint.set_color(background_color);
        paint.set_anti_alias(true);
        canvas.draw_path(&path, &paint);

        // Borders are only supported to make debugging easier
        if border_width > 0.0 {
            let mut paint = vg::Paint::default();
            paint.set_color(border_color);
            paint.set_anti_alias(true);
            paint.set_stroke_width(border_width);
            paint.set_style(vg::PaintStyle::Stroke);
            canvas.draw_path(&path, &paint);
        }

        // We'll draw a simple triangle, since we're going flat everywhere anyways and that style
        // tends to not look too tacky
        let mut path = vg::PathBuilder::new();
        path.move_to((x, y + h));
        path.line_to((x + w, y + h));
        path.line_to((x + w, y));
        path.close();

        let mut paint = vg::Paint::default();
        paint.set_color(cx.font_color());
        paint.set_anti_alias(true);
        canvas.draw_path(&path.snapshot(), &paint);
    }
}

/// Test whether a point intersects with the triangle of this resize handle.
fn intersects_triangle(bounds: BoundingBox, (x, y): (f32, f32)) -> bool {
    // We could also compute Barycentric coordinates, but this is simple and I like not having to
    // think. Just check if (going clockwise), the point is on the right of each of all of the
    // triangle's edges. We can compute this using the determinant of the 2x2 matrix formed by two
    // column vectors, aka the perp dot product, aka the wedge product.
    // NOTE: Since this element is positioned in the bottom right corner we would technically only
    //       have to calculate this for `v1`
    let (p1x, p1y) = bounds.bottom_left();
    let (p2x, p2y) = bounds.top_right();

    let (v1x, v1y) = (p2x - p1x, p2y - p1y);

    ((x - p1x) * v1y) - ((y - p1y) * v1x) <= 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triangle_intersection() {
        let bbox = BoundingBox {
            x: 10.0,
            y: 10.0,
            w: 10.0,
            h: 10.0,
        };

        assert!(!intersects_triangle(bbox, (10.0, 10.0)));
        assert!(intersects_triangle(bbox, (20.0, 10.0)));
        assert!(intersects_triangle(bbox, (10.0, 20.0)));
        assert!(intersects_triangle(bbox, (20.0, 20.0)));

        assert!(intersects_triangle(bbox, (15.0, 15.0)));
        assert!(!intersects_triangle(bbox, (14.9, 15.0)));
        assert!(!intersects_triangle(bbox, (15.0, 14.9)));
    }
}
