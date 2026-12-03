//! [VIZIA](https://github.com/vizia/vizia) editor support for NIH plug.

// See the comment in the main `nice_plug` crate
#![allow(clippy::type_complexity)]

use crossbeam::atomic::AtomicCell;
use nice_plug_core::context::gui::GuiContext;
use nice_plug_core::editor::ResizeHint;
use nice_plug_core::params::persist::PersistentField;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vizia::prelude::*;

// Re-export for convenience
pub use vizia;

mod editor;
pub use editor::ViziaEditor;

pub mod widgets;

use widgets::param_registry::ParamRegistry;

/// Create an [`Editor`] instance using a [`vizia`][::vizia] GUI. The [`ViziaState`] passed to this
/// function contains the GUI's initial size and user scale factor, and both are kept in sync
/// whenever the host resizes the GUI or the GUI emits [`WindowEvent::SetSize`] or
/// [`WindowEvent::SetUserScale`]. You can also use this to know if the GUI is open, so you can
/// avoid performing potentially expensive calculations while the GUI is not open. If you want the
/// size and scale to be persisted when restoring a plugin instance, then you can store the state
/// in a `#[persist = "key"]` field on your parameters struct.
///
/// The [`GuiContext`] is also passed to the app function. This is only meant for saving and
/// restoring state as part of your plugin's preset handling. You should not interact with this
/// directly to set parameters. Use the [`ParamEvent`][widgets::ParamEvent]s to change parameter
/// values, and [`GuiContextEvent`] to trigger window resizes.
///
/// The `theming` argument controls what level of theming to apply. If you use
/// [`ViziaTheming::Custom`], then you **need** to call
/// [`vizia_plug::assets::register_noto_sans_light()`][assets::register_noto_sans_light()] at
/// the start of your app function. Vizia's included fonts are also not registered by default. If
/// you use the Roboto font that normally comes with Vizia or any of its emoji or icon fonts, you
/// also need to register those using the functions in
/// [`vizia_plug::vizia_assets`][crate::vizia_assets].
///
/// See [VIZIA](https://github.com/vizia/vizia)'s repository for examples on how to use this.
pub fn create_vizia_editor<F>(
    vizia_state: Arc<ViziaState>,
    theming: ViziaTheming,
    app: F,
) -> Option<ViziaEditor>
where
    F: Fn(&mut Context, GuiContext) + 'static + Send + Sync,
{
    Some(ViziaEditor {
        vizia_state,
        app: Arc::new(app),
        theming,

        scaling_ctx: editor::SystemScalingContext::new(),

        emit_parameters_changed_event: Arc::new(AtomicBool::new(false)),
        param_registry: ParamRegistry::new(),
        key_inject: editor::KeyInjectState::new(),
    })
}

/// Controls what level of theming to apply to the editor.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Default)]
pub enum ViziaTheming {
    /// Disable both `vizia_plug`'s and vizia's built-in theming.
    None,
    /// Disable `vizia_plug`'s custom theming. Vizia's included fonts are also not registered by
    /// default. If you use the Roboto font that normally comes with Vizia or any of its emoji or
    /// icon fonts, you need to register those using the functions in
    /// [`vizia_plug::vizia_assets`][crate::vizia_assets].
    Builtin,
    /// Apply `vizia_plug`'s custom theming. This is the default. You **need** to call
    /// [`vizia_plug::assets::register_noto_sans_light()`][assets::register_noto_sans_light()]
    /// at the start of your app function for the font to work correctly.
    #[default]
    Custom,
}

/// State for an `vizia_plug` editor. The user scale factor can be changed at runtime by emitting
/// [`WindowEvent::SetUserScale`] from the GUI.
#[derive(Serialize, Deserialize)]
pub struct ViziaState {
    /// The window's initial size in logical pixels, used until a size has been stored.
    #[serde(skip)]
    default_size: (u32, u32),
    /// The window's size in logical pixels before the user scale factor.
    #[serde(
        default,
        with = "nice_plug_core::params::persist::serialize_atomic_cell"
    )]
    size: AtomicCell<Option<(u32, u32)>>,
    /// A scale factor that should be applied to `size` separate from from any system HiDPI scaling.
    /// This can be used to allow GUIs to be scaled uniformly.
    #[serde(with = "nice_plug_core::params::persist::serialize_atomic_cell")]
    scale_factor: AtomicCell<f64>,
    /// Resize configuration.
    #[serde(skip)]
    resize_hint: AtomicCell<ResizeHint>,
    /// Whether the editor's window is currently open.
    #[serde(skip)]
    open: AtomicBool,
}

impl Debug for ViziaState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViziaState")
            .field("default_size", &self.default_size)
            .field("size", &self.size.load())
            .field("scale_factor", &self.scale_factor)
            .field("resize_hint", &self.resize_hint.load())
            .field("open", &self.open)
            .finish()
    }
}

impl<'a> PersistentField<'a, ViziaState> for Arc<ViziaState> {
    fn set(&self, new_value: ViziaState) {
        self.size.store(new_value.size.load());
        self.scale_factor.store(new_value.scale_factor.load());
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&ViziaState) -> R,
    {
        f(self)
    }
}

impl ViziaState {
    /// Initialize the GUI's state. This value can be passed to [`create_vizia_editor()`].
    pub fn new(size: (u32, u32)) -> Arc<ViziaState> {
        Arc::new(ViziaState {
            default_size: size,
            size: AtomicCell::new(None),
            scale_factor: AtomicCell::new(1.0),
            resize_hint: AtomicCell::new(ResizeHint::default()),
            open: AtomicBool::new(false),
        })
    }

    /// Configures the initial user scale factor.
    pub fn with_user_scale_factor(self: Arc<Self>, factor: f64) -> Arc<Self> {
        self.set_user_scale_factor(factor);
        self
    }

    /// Configures how the host may resize the editor.
    pub fn with_resize_hint(self: Arc<Self>, resize_hint: ResizeHint) -> Arc<Self> {
        self.set_resize_hint(resize_hint);
        self
    }

    pub fn resize_hint(&self) -> ResizeHint {
        self.resize_hint.load()
    }

    /// Change how the host may resize the editor.
    pub fn set_resize_hint(&self, resize_hint: ResizeHint) {
        self.resize_hint.store(resize_hint);
    }

    /// Returns a `(width, height)` pair for the current size of the GUI in logical pixels, after
    /// applying the user scale factor.
    pub fn scaled_logical_size(&self) -> (u32, u32) {
        let (logical_width, logical_height) = self.inner_logical_size();
        let scale_factor = self.scale_factor.load();

        (
            (logical_width as f64 * scale_factor).round() as u32,
            (logical_height as f64 * scale_factor).round() as u32,
        )
    }

    /// Returns a `(width, height)` pair for the current size of the GUI in logical pixels before
    /// applying the user scale factor.
    pub fn inner_logical_size(&self) -> (u32, u32) {
        self.size.load().unwrap_or(self.default_size)
    }

    /// Store the GUI's size in logical pixels before applying the user scale factor.
    pub fn set_inner_logical_size(&self, size: (u32, u32)) {
        self.size.store(Some(size));
    }

    /// Get the non-DPI related uniform scaling factor the GUI's size will be multiplied with. This
    /// changes when the GUI emits [`WindowEvent::SetUserScale`].
    pub fn user_scale_factor(&self) -> f64 {
        self.scale_factor.load()
    }

    /// Store the GUI's user scale factor.
    pub fn set_user_scale_factor(&self, factor: f64) {
        self.scale_factor.store(factor);
    }

    /// Whether the GUI is currently visible.
    // Called `is_open()` instead of `open()` to avoid the ambiguity.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}
