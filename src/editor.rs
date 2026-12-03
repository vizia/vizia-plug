//! The [`Editor`] trait implementation for Vizia editors.

use crossbeam::atomic::AtomicCell;
use nice_plug_core::context::gui::GuiContext;
use nice_plug_core::debug::*;
use nice_plug_core::editor::dpi::{LogicalSize, NativeSize, Size};
use nice_plug_core::editor::{
    Editor, EditorHandle, HostMethods, Modifiers, ParentWindowHandle, ResizeHint, SpawnedEditor,
    VirtualKeyCode,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vizia::prelude::*;
use vizia::views::TextEvent;

use crate::widgets::RawParamEvent;
use crate::widgets::param_registry::ParamRegistry;
use crate::{ViziaState, ViziaTheming, widgets};

/// A key-down event queued by the host-thread
/// `Editor::on_virtual_key_from_host` callback, waiting for the next
/// `on_idle` tick to dispatch on the GUI thread.
///
/// Split between character input (goes through `TextEvent::InsertText`)
/// and non-printable control keys (goes through `WindowEvent::KeyDown`)
/// so the GUI-thread drain stays trivially correct without having to
/// re-guess a key's semantics: the classification is made on the host
/// thread from the host's virtual key code.
pub(crate) enum KeyInject {
    /// A printable character (derived from a virtual key that maps 1:1
    /// to a printable character: Space, Numpad0..Numpad9, the numpad
    /// operator keys, Equals). Dispatched as `TextEvent::InsertText`.
    Char(char),
    /// A non-printable key (Backspace, Enter, Tab, Escape, arrows,
    /// Home/End, Delete, F-keys, etc.). Dispatched as
    /// `WindowEvent::KeyDown(code, Some(key))` so the target view's
    /// own key handling (e.g. textbox's `WindowEvent::KeyDown`
    /// match arm) runs.
    ControlKey(Code, Key),
}

/// State shared between [`ViziaEditor`] (invoked from the host UI
/// thread) and the vizia `on_idle` callback (invoked on the GUI thread).
///
/// The `Editor::on_virtual_key_from_host` callback runs on the host
/// thread and cannot reach into the live vizia `Context`. Instead, it
/// consults `text_focused` (kept in sync from `on_idle`) to decide
/// whether to claim the key, and pushes a [`KeyInject`] into `pending`.
/// The next `on_idle` tick drains the queue and dispatches each entry
/// to the currently focused entity.
pub(crate) struct KeyInjectState {
    /// `true` while the vizia focused view reports element name `"textbox"`.
    /// Updated on every `on_idle` tick.
    text_focused: AtomicBool,
    /// Keys the host delivered via the virtual-key hook that still need
    /// to be dispatched into the focused view on the next idle tick.
    pending: Mutex<VecDeque<KeyInject>>,
}

impl KeyInjectState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            text_focused: AtomicBool::new(false),
            pending: Mutex::new(VecDeque::new()),
        })
    }
}

/// Contains scale factors from the different sources.
/// This is used in an attempt to fix initial window size and
/// DPI changes.
//
// This is only a concern for __plugins__, where hosts interact
// differently with clap vs vst3.
//
// The initial window size depends on advertised values for fallback scale factor and window size.
// These can be "suggested" by the host or provided by baseview.
// Under different types of hosts and plugin formats, the data is reported differently.
pub(crate) struct SystemScalingContext {
    /// The host reported scale factor.
    /// Preferred until [`SystemScalingContext::scale_factor`] is provided.
    fallback_scale_factor: AtomicCell<Option<f64>>,
    /// The baseview reported scale factor.
    /// This exists after being provided a parent handle.
    scale_factor: AtomicCell<Option<f64>>,
    /// A flag which disables window size adjustments after the first window show.
    settled: AtomicBool,
    /// Set when the host applied a size the GUI doesn't want before the size [`SystemScalingContext::settled`].
    pending_correction: AtomicBool,
}

impl SystemScalingContext {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            fallback_scale_factor: AtomicCell::new(None),
            scale_factor: AtomicCell::new(None),
            settled: AtomicBool::new(false),
            pending_correction: AtomicBool::new(false),
        })
    }

    /// Reset values when a window is created or closed.
    fn reset(&self) {
        self.scale_factor.store(None);
        self.settled.store(false, Ordering::Release);
        self.pending_correction.store(false, Ordering::Release);
    }

    /// The best known system scale factor.
    fn scale_factor(&self) -> f64 {
        self.scale_factor
            .load()
            .or(self.fallback_scale_factor.load())
            .unwrap_or(1.0)
    }

    /// The size in native pixels, and the system scale factor used to compute it.
    fn size_of(&self, vizia_state: &ViziaState) -> (NativeSize<u32>, f64) {
        let (width, height) = vizia_state.inner_logical_size();
        let user_scale = vizia_state.user_scale_factor();
        let scale_factor = self.scale_factor();
        let size = NativeSize::from_size(
            Size::Logical(LogicalSize::new(
                width as f64 * user_scale,
                height as f64 * user_scale,
            )),
            scale_factor,
        );

        (size, scale_factor)
    }

    fn matches(&self, vizia_state: &ViziaState, next: NativeSize<u32>) -> bool {
        if self.settled.load(Ordering::Acquire) {
            return true;
        }

        let (now, _) = self.size_of(vizia_state);
        return now.width == next.width && now.height == next.height;
    }
}

/// An [`Editor`] implementation that calls a vizia draw loop.
pub struct ViziaEditor {
    pub(crate) vizia_state: Arc<ViziaState>,
    /// The user's app function.
    pub(crate) app: Arc<dyn Fn(&mut Context, GuiContext) + 'static + Send + Sync>,
    /// What level of theming to apply. See [`ViziaEditorTheming`].
    pub(crate) theming: ViziaTheming,

    /// Scale factors and pending size corrections. See [`SystemScalingContext`].
    pub(crate) scaling_ctx: Arc<SystemScalingContext>,

    /// Whether to emit a parameters changed event during the next idle callback. This is set in the
    /// `parameter_values_changed()` implementation and it can be used by widgets to explicitly
    /// check for new parameter values. This is useful when the parameter value is (indirectly) used
    /// to compute a property in an event handler. Like when positioning an element based on the
    /// display value's width.
    pub(crate) emit_parameters_changed_event: Arc<AtomicBool>,

    /// Shared registry of `SyncSignal<f32>`s tracking each parameter's live value. Widgets
    /// subscribe via `cx.data::<ParamRegistry>()`; the editor calls `flush_all()` from the
    /// `parameter_value_changed` / `parameter_values_changed` hooks so the reactive graph picks
    /// up value changes that nice-plug reports.
    pub(crate) param_registry: ParamRegistry,

    /// Shared state bridging the host-thread
    /// `on_virtual_key_from_host` callback with the GUI-thread
    /// `on_idle` callback. See [`KeyInjectState`].
    pub(crate) key_inject: Arc<KeyInjectState>,
}

impl Editor for ViziaEditor {
    type Handle = ViziaEditorHandle;

    fn spawn(
        &self,
        parent: Option<ParentWindowHandle>,
        wait_for_parent: bool,
        fallback_scale_factor: Option<f64>,
        gui_context: GuiContext,
        host: Option<HostMethods>,
    ) -> Result<SpawnedEditor<Self::Handle>, Box<dyn std::error::Error>> {
        let app = self.app.clone();
        let vizia_state = self.vizia_state.clone();
        let theming = self.theming;
        let param_registry = self.param_registry.clone();
        let param_registry_for_build = param_registry.clone();

        // Prevent stale runtime-bound signals from previous editor instances from being reused.
        param_registry.clear_signals();

        let (unscaled_width, unscaled_height) = vizia_state.inner_logical_size();
        let user_scale_factor = vizia_state.user_scale_factor();

        let mut application = Application::new(move |cx| {
            // Set some default styles to match the iced integration
            //if theming >= ViziaTheming::Custom {
            // NOTE: `Context::set_default_font` was removed upstream as a deprecated API
            // (vizia commit ff943a0b, "Context: remove deprecated APIs and clarify docs").
            // The default font is now controlled through stylesheets — `theme.css` below
            // can set `* { font-family: ...; }` if a specific font is required.
            if let Err(err) = cx.add_stylesheet(include_style!("src/assets/theme.css")) {
                nice_error!("Failed to load stylesheet: {err:?}");
                panic!();
            }

            // There doesn't seem to be any way to bundle styles with a widget, so we'll always
            // include the style sheet for our custom widgets at context creation
            widgets::register_theme(cx);
            //}

            // Install the parameter signal registry so widgets can find it via
            // `cx.data::<ParamRegistry>()`. `ParamRegistry` is a cheap handle (Arc internally),
            // so the editor keeps a clone for flushing on parameter changes.
            param_registry_for_build.clone().build(cx);

            // Any widget can change the parameters by emitting `ParamEvent` events. This model will
            // handle them automatically.
            widgets::ParamModel {
                context: gui_context.clone(),
            }
            .build(cx);

            widgets::WindowModel {
                vizia_state: vizia_state.clone(),
            }
            .build(cx);

            app(cx, gui_context.clone())
        })
        .with_scale_policy(
            fallback_scale_factor
                .map(WindowScalePolicy::ScaleFactor)
                .unwrap_or(WindowScalePolicy::SystemScaleFactor),
        )
        .inner_size((unscaled_width, unscaled_height))
        .user_scale_factor(user_scale_factor)
        .on_idle({
            let emit_parameters_changed_event = self.emit_parameters_changed_event.clone();
            let key_inject = self.key_inject.clone();
            let size_tracking = self.scaling_ctx.clone();
            let vizia_state = self.vizia_state.clone();
            move |cx| {
                // The host applied a size from before a DPI change.
                if size_tracking
                    .pending_correction
                    .swap(false, Ordering::AcqRel)
                {
                    // Correct only once. This avoids feedback loops if the host refuses to resize.
                    size_tracking.settled.store(true, Ordering::Release);
                    let (width, height) = vizia_state.inner_logical_size();
                    EventContext::new(cx).emit_to(
                        Entity::root(),
                        WindowEvent::SetSize(WindowSize::new(width, height)),
                    );
                }

                if emit_parameters_changed_event
                    .compare_exchange(true, false, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    cx.emit_custom(
                        Event::new(RawParamEvent::ParametersChanged)
                            .propagate(Propagation::Subtree),
                    );
                }

                // Keep `text_focused` in sync so the host-thread
                // `on_virtual_key_from_host` callback can decide
                // synchronously whether to claim a key. The element
                // name `"textbox"` is set by
                // `vizia::views::Textbox::element()`.
                key_inject
                    .text_focused
                    .store(cx.focused_element() == Some("textbox"), Ordering::Release);

                // Drain any keys queued by `on_virtual_key_from_host`
                // and dispatch them to the focused view. Buffered
                // inside a short-lived lock to keep the critical
                // section bounded.
                //
                // `on_virtual_key_from_host` has already classified
                // each item on the host thread using the VST3
                // `key_code`, so the drain just mechanically
                // dispatches each variant: chars via
                // `TextEvent::InsertText`, control keys via
                // `WindowEvent::KeyDown` so the focused view's own
                // key handler (e.g. textbox's `KeyDown` match arm)
                // runs.
                let drained: Vec<KeyInject> = {
                    let mut q = key_inject.pending.lock().unwrap_or_else(|e| e.into_inner());
                    q.drain(..).collect()
                };
                if !drained.is_empty() {
                    let mut ec = EventContext::new(cx);
                    let target = ec.focused();
                    for entry in drained {
                        match entry {
                            KeyInject::Char(c) => {
                                ec.emit_to(target, TextEvent::InsertText(c.to_string()));
                            }
                            KeyInject::ControlKey(code, key) => {
                                ec.emit_to(target, WindowEvent::KeyDown(code, Some(key)));
                            }
                        }
                    }
                }
            }
        });

        // This way the plugin can decide to use none of the built in theming
        if theming == ViziaTheming::None {
            application = application.ignore_default_theme();
        }

        let parenting = match (parent, wait_for_parent) {
            (Some(parent), _) => WindowParentingPolicy::attached(&parent),
            (None, true) => WindowParentingPolicy::Deferred,
            (None, false) => WindowParentingPolicy::Detached,
        };

        self.scaling_ctx.reset();
        if let Some(scale_factor) = fallback_scale_factor {
            self.scaling_ctx
                .fallback_scale_factor
                .store(Some(scale_factor));
        }

        let window = application.create_window(
            parenting,
            host.map(|host| host_adapter(host, self.scaling_ctx.clone())),
        )?;

        // If already parented, the scale factor can be queried and set.
        if parent.is_some() {
            self.scaling_ctx
                .scale_factor
                .store(Some(window.size().scale_factor));
        }

        self.vizia_state.open.store(true, Ordering::Release);
        Ok(SpawnedEditor {
            handle: ViziaEditorHandle {
                vizia_state: self.vizia_state.clone(),
                scaling_ctx: self.scaling_ctx.clone(),
                emit_parameters_changed_event: self.emit_parameters_changed_event.clone(),
                param_registry,
                key_inject: self.key_inject.clone(),
            },
            window,
        })
    }

    fn size(&self) -> NativeSize<u32> {
        let (size, _) = self.scaling_ctx.size_of(&self.vizia_state);
        size
    }

    fn resize_hint(&self) -> ResizeHint {
        self.vizia_state.resize_hint()
    }

    unsafe fn assume_standalone_in_process(&self) {
        // nice-plug lists 4 safety requirements:
        //
        // 1. The current binary is a plugin that can be loaded into an external host
        // 2. Multiple baseview versions are present in the final binary
        // 3. baseview is being used in conjunction with other platform windowing libraries (e.g. winit, SDL, etc.)
        // 4. The current process may host other plugins that need to interact with the platform's GUI capabilities.
        //
        // The trait guarantees this is called only in standalone mode (1).
        //
        // SAFETY: it's the user's responsability to enable `unsafe_standalone_dpi_fix` according to rules (2) (3) and (4).
        unsafe {
            vizia::baseview::assume_standalone_in_process();
        }
    }
}

/// Same adapter as in [nice-plug-egui](https://codeberg.org/RustAudio/nice-plug/src/commit/93940e8d43c13c909510db089235f3045b02b6a4/crates/nice-plug-egui/src/editor.rs#L196-L238).
fn host_adapter(
    host: HostMethods,
    scaling_ctx: Arc<SystemScalingContext>,
) -> vizia::baseview::host::Host {
    struct HostCallbackAdapter {
        host: Box<dyn nice_plug_core::editor::HostCallbacks>,
        scaling_ctx: Arc<SystemScalingContext>,
    }
    impl vizia::baseview::host::HostCallbacks for HostCallbackAdapter {
        fn request_resize(
            &mut self,
            new_size: vizia::baseview::WindowSize,
        ) -> Result<(), vizia::baseview::HandlerError> {
            let size: Size = new_size.physical.into();
            self.host
                .request_resize(size, new_size.scale_factor)
                .map_err(vizia::baseview::HandlerError::from_boxed)?;

            // This is baseview reported, it's the real system scale factor.
            self.scaling_ctx
                .scale_factor
                .store(Some(new_size.scale_factor));
            Ok(())
        }

        fn destroyed(&mut self) {
            self.host.destroyed();
        }
    }

    struct HostMainThreadCallerAdapter {
        host: Box<dyn nice_plug_core::editor::HostMainThreadCaller>,
    }
    impl vizia::baseview::host::HostMainThreadCaller for HostMainThreadCallerAdapter {
        fn call_main_thread(&mut self) {
            self.host.call_main_thread();
        }
    }

    vizia::baseview::host::Host::new()
        .with_callbacks(HostCallbackAdapter {
            host: host.callbacks,
            scaling_ctx,
        })
        .with_main_thread(HostMainThreadCallerAdapter {
            host: host.main_thread_caller,
        })
}

/// The window handle used for [`ViziaEditor`].
pub struct ViziaEditorHandle {
    vizia_state: Arc<ViziaState>,
    /// Shared with [`ViziaEditor::scaling_ctx`].
    scaling_ctx: Arc<SystemScalingContext>,
    emit_parameters_changed_event: Arc<AtomicBool>,
    param_registry: ParamRegistry,
    key_inject: Arc<KeyInjectState>,
}

impl ViziaEditorHandle {
    fn parameters_changed(&self) {
        // Push the new value into the registry's signals — observers bound via `Binding::new`
        // wake up and rebuild. Also flag a `ParametersChanged` idle event for any widgets that
        // still rely on the older (pre-signal) notification path.
        self.param_registry.flush_all();
        self.emit_parameters_changed_event
            .store(true, Ordering::Relaxed);
    }
}

impl EditorHandle for ViziaEditorHandle {
    type Window = Window;
    type Error = ApplicationError;

    fn run_until_closed(window: Self::Window) -> Result<(), Self::Error> {
        Ok(window.run_until_closed()?)
    }

    fn set_parent(
        &self,
        parent: ParentWindowHandle,
        window: &Self::Window,
    ) -> Result<(), Self::Error> {
        window.set_parent(&parent)?;

        // This is baseview reported, it's the real system scale factor.
        self.scaling_ctx
            .scale_factor
            .store(Some(window.size().scale_factor));

        Ok(())
    }

    fn show(&self, window: &Self::Window) -> Result<(), Self::Error> {
        Ok(window.show()?)
    }

    fn hide(&self, window: &Self::Window) -> Result<(), Self::Error> {
        Ok(window.hide()?)
    }

    fn set_size(
        &self,
        new_size: NativeSize<u32>,
        window: &Self::Window,
    ) -> Result<(), Self::Error> {
        let overridden = !self.scaling_ctx.matches(&self.vizia_state, new_size);

        window.resize(new_size)?;

        if overridden {
            // This can be the size cached at another DPI scale.
            // on next idle tick the correction should apply
            self.scaling_ctx
                .pending_correction
                .store(true, Ordering::Release);
            return Ok(());
        }

        self.scaling_ctx.settled.store(true, Ordering::Release);

        let scale_factor = self.scaling_ctx.scale_factor();
        let logical: LogicalSize<f64> = Size::from(new_size).to_logical(scale_factor);
        let user_scale_factor = self.vizia_state.user_scale_factor();
        self.vizia_state.set_inner_logical_size((
            (logical.width / user_scale_factor).round() as u32,
            (logical.height / user_scale_factor).round() as u32,
        ));

        Ok(())
    }

    fn adjust_size(
        &self,
        new_size: NativeSize<u32>,
        window: &Self::Window,
    ) -> Option<NativeSize<u32>> {
        // This can be the size cached at another DPI scale.
        if !self.scaling_ctx.matches(&self.vizia_state, new_size) {
            let (size, _) = self.scaling_ctx.size_of(&self.vizia_state);
            return Some(size);
        }

        let current_size = window.size();
        Some(self.vizia_state.resize_hint().adjust_size(
            new_size,
            NativeSize::from_logical_or_physical(current_size.logical, current_size.physical),
            current_size.scale_factor,
        ))
    }

    fn set_fallback_scale_factor(
        &self,
        scale_factor: f64,
        window: &Self::Window,
    ) -> Result<(), Self::Error> {
        window.suggest_fallback_scale_factor(scale_factor)?;
        self.scaling_ctx
            .fallback_scale_factor
            .store(Some(scale_factor));
        // A parented window may apply the suggestion right away, so pick up its scale factor.
        // Before parenting it only reports a placeholder scale factor.
        if self.scaling_ctx.scale_factor.load().is_some() {
            self.scaling_ctx
                .scale_factor
                .store(Some(window.size().scale_factor));
        }
        Ok(())
    }

    fn host_main_thread_callback(&self, window: &Self::Window) {
        window.host_main_thread_callback();
    }

    fn state_changed(&self) {
        self.parameters_changed();
    }

    fn param_value_changed(&self, _id: &str, _normalized_value: f32) {
        self.parameters_changed();
    }

    fn param_modulation_changed(&self, _id: &str, _modulation_offset: f32) {
        self.parameters_changed();
    }

    fn on_virtual_key_from_host(
        &self,
        key_code: VirtualKeyCode,
        is_down: bool,
        modifiers: Modifiers,
    ) -> bool {
        // Called from the host's UI thread (e.g. REAPER dispatching
        // `IPlugView::onKeyDown` / `onKeyUp`). Claim the key only when
        // a textbox is currently focused; otherwise the host's
        // accelerator (e.g. space -> transport) should run normally.
        if !self.key_inject.text_focused.load(Ordering::Acquire) {
            return false;
        }

        // Modifier-held combinations (Cmd+A, Cmd+Left, Shift+Arrow,
        // Option+Backspace, etc.) are claimed by the host or handled by
        // AppKit's `keyDown:` + `doCommandBySelector:` path where
        // vizia's textbox reads modifier state for line/word movement.
        // Dispatching through our injection queue here would double-fire
        // and lose modifier context. Return `false` so the host keeps
        // the key and AppKit's normal path runs.
        if !modifiers.is_empty() {
            return false;
        }

        // Classify the virtual key. The host hands us virtual keys that
        // split into two groups vizia consumes differently:
        //
        // - Keys that represent a printable character (Space, numpad
        //   digits/operators, `=`) go in as `TextEvent::InsertText`.
        // - Named control keys (Backspace, Enter, arrows, F-keys,
        //   etc.) go in as `WindowEvent::KeyDown(code, Some(key))` so
        //   the focused view's own key handler (textbox's `KeyDown`
        //   match arm for Backspace / Enter / arrows) runs.
        //
        // Keys we don't enumerate here (media / volume keys, Select,
        // Print, modifier-only presses, Super) fall through to
        // `return false` so the host's own binding runs.
        let inject = match key_code {
            VirtualKeyCode::Space => Some(KeyInject::Char(' ')),
            VirtualKeyCode::Numpad0 => Some(KeyInject::Char('0')),
            VirtualKeyCode::Numpad1 => Some(KeyInject::Char('1')),
            VirtualKeyCode::Numpad2 => Some(KeyInject::Char('2')),
            VirtualKeyCode::Numpad3 => Some(KeyInject::Char('3')),
            VirtualKeyCode::Numpad4 => Some(KeyInject::Char('4')),
            VirtualKeyCode::Numpad5 => Some(KeyInject::Char('5')),
            VirtualKeyCode::Numpad6 => Some(KeyInject::Char('6')),
            VirtualKeyCode::Numpad7 => Some(KeyInject::Char('7')),
            VirtualKeyCode::Numpad8 => Some(KeyInject::Char('8')),
            VirtualKeyCode::Numpad9 => Some(KeyInject::Char('9')),
            VirtualKeyCode::NumpadMultiply => Some(KeyInject::Char('*')),
            VirtualKeyCode::NumpadAdd => Some(KeyInject::Char('+')),
            VirtualKeyCode::NumpadSeparator => Some(KeyInject::Char(',')),
            VirtualKeyCode::NumpadSubtract => Some(KeyInject::Char('-')),
            VirtualKeyCode::NumpadDecimal => Some(KeyInject::Char('.')),
            VirtualKeyCode::NumpadDivide => Some(KeyInject::Char('/')),
            VirtualKeyCode::Equals => Some(KeyInject::Char('=')),

            VirtualKeyCode::Backspace => Some(KeyInject::ControlKey(
                Code::Backspace,
                Key::Named(NamedKey::Backspace),
            )),
            VirtualKeyCode::Tab => {
                Some(KeyInject::ControlKey(Code::Tab, Key::Named(NamedKey::Tab)))
            }
            VirtualKeyCode::Return => Some(KeyInject::ControlKey(
                Code::Enter,
                Key::Named(NamedKey::Enter),
            )),
            VirtualKeyCode::NumpadEnter => Some(KeyInject::ControlKey(
                Code::NumpadEnter,
                Key::Named(NamedKey::Enter),
            )),
            VirtualKeyCode::Pause => Some(KeyInject::ControlKey(
                Code::Pause,
                Key::Named(NamedKey::Pause),
            )),
            VirtualKeyCode::Escape => Some(KeyInject::ControlKey(
                Code::Escape,
                Key::Named(NamedKey::Escape),
            )),
            VirtualKeyCode::End => {
                Some(KeyInject::ControlKey(Code::End, Key::Named(NamedKey::End)))
            }
            VirtualKeyCode::Home => Some(KeyInject::ControlKey(
                Code::Home,
                Key::Named(NamedKey::Home),
            )),
            VirtualKeyCode::ArrowLeft => Some(KeyInject::ControlKey(
                Code::ArrowLeft,
                Key::Named(NamedKey::ArrowLeft),
            )),
            VirtualKeyCode::ArrowUp => Some(KeyInject::ControlKey(
                Code::ArrowUp,
                Key::Named(NamedKey::ArrowUp),
            )),
            VirtualKeyCode::ArrowRight => Some(KeyInject::ControlKey(
                Code::ArrowRight,
                Key::Named(NamedKey::ArrowRight),
            )),
            VirtualKeyCode::ArrowDown => Some(KeyInject::ControlKey(
                Code::ArrowDown,
                Key::Named(NamedKey::ArrowDown),
            )),
            VirtualKeyCode::PageUp => Some(KeyInject::ControlKey(
                Code::PageUp,
                Key::Named(NamedKey::PageUp),
            )),
            VirtualKeyCode::PageDown => Some(KeyInject::ControlKey(
                Code::PageDown,
                Key::Named(NamedKey::PageDown),
            )),
            VirtualKeyCode::Insert => Some(KeyInject::ControlKey(
                Code::Insert,
                Key::Named(NamedKey::Insert),
            )),
            VirtualKeyCode::Delete => Some(KeyInject::ControlKey(
                Code::Delete,
                Key::Named(NamedKey::Delete),
            )),
            VirtualKeyCode::F1 => Some(KeyInject::ControlKey(Code::F1, Key::Named(NamedKey::F1))),
            VirtualKeyCode::F2 => Some(KeyInject::ControlKey(Code::F2, Key::Named(NamedKey::F2))),
            VirtualKeyCode::F3 => Some(KeyInject::ControlKey(Code::F3, Key::Named(NamedKey::F3))),
            VirtualKeyCode::F4 => Some(KeyInject::ControlKey(Code::F4, Key::Named(NamedKey::F4))),
            VirtualKeyCode::F5 => Some(KeyInject::ControlKey(Code::F5, Key::Named(NamedKey::F5))),
            VirtualKeyCode::F6 => Some(KeyInject::ControlKey(Code::F6, Key::Named(NamedKey::F6))),
            VirtualKeyCode::F7 => Some(KeyInject::ControlKey(Code::F7, Key::Named(NamedKey::F7))),
            VirtualKeyCode::F8 => Some(KeyInject::ControlKey(Code::F8, Key::Named(NamedKey::F8))),
            VirtualKeyCode::F9 => Some(KeyInject::ControlKey(Code::F9, Key::Named(NamedKey::F9))),
            VirtualKeyCode::F10 => {
                Some(KeyInject::ControlKey(Code::F10, Key::Named(NamedKey::F10)))
            }
            VirtualKeyCode::F11 => {
                Some(KeyInject::ControlKey(Code::F11, Key::Named(NamedKey::F11)))
            }
            VirtualKeyCode::F12 => {
                Some(KeyInject::ControlKey(Code::F12, Key::Named(NamedKey::F12)))
            }

            _ => None,
        };

        let Some(entry) = inject else {
            return false;
        };

        // Vizia's text-input model is press-driven: TextEvent::InsertText
        // and the textbox's KeyDown handlers run on the press only. Push
        // the queued event on key-down; on key-up, just claim the event
        // so the host doesn't pick the release up as a separate
        // accelerator (BillyDM's reasoning on nice-plug#9).
        if is_down {
            self.key_inject
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(entry);
        }
        true
    }
}

impl Drop for ViziaEditorHandle {
    fn drop(&mut self) {
        self.vizia_state.open.store(false, Ordering::Release);
        self.scaling_ctx.reset();
        self.param_registry.clear_signals();
    }
}
