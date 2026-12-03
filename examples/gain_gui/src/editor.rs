use nice_plug::editor::ResizeHint;
use nice_plug::prelude::util;
use nice_plug::util::AtomicF32;
use std::sync::Arc;
use std::time::Duration;
use vizia_plug::vizia::prelude::*;
use vizia_plug::{create_vizia_editor, ViziaState, ViziaTheming};
use vizia_plug::{widgets::*, ViziaEditor};

use crate::GainParams;

pub const NOTO_SANS: &str = "Noto Sans";

// Makes sense to also define this here — easier to keep track of.
pub(crate) fn default_state() -> Arc<ViziaState> {
    ViziaState::new((225, 150)).with_resize_hint(ResizeHint::non_resizable())
}

pub(crate) fn create(
    params: Arc<GainParams>,
    peak_meter: Arc<AtomicF32>,
    editor_state: Arc<ViziaState>,
) -> Option<ViziaEditor> {
    create_vizia_editor(editor_state, ViziaTheming::Custom, move |cx, _| {
        // Read directly from the shared peak-meter atomic inside the widget's draw path.
        // This avoids editor-local timer callbacks that can be sensitive to host behavior.
        let meter_source = {
            let peak_meter = peak_meter.clone();
            move || util::gain_to_db(peak_meter.load(std::sync::atomic::Ordering::Relaxed))
        };

        VStack::new(cx, |cx| {
            Label::new(cx, "Gain GUI")
                .font_family(vec![FamilyOwned::Named(String::from(NOTO_SANS))])
                .font_weight(FontWeightKeyword::Light)
                .font_size(30.0)
                .height(Pixels(50.0))
                .alignment(Alignment::BottomCenter);

            Label::new(cx, "Gain");
            ParamSlider::new(cx, &params.gain);

            PeakMeter::new_with_getter(cx, meter_source, Some(Duration::from_millis(600)));
        })
        .alignment(Alignment::TopCenter);

        // example of user scale buttons
        HStack::new(cx, |cx| {
            for (label, factor) in [("1x", 1.0), ("1.5x", 1.5), ("2x", 2.0)] {
                Button::new(cx, |cx| Label::new(cx, label).font_size(10.0))
                    .height(Pixels(16.0))
                    .padding_left(Pixels(4.0))
                    .padding_right(Pixels(4.0))
                    .on_press(move |cx| cx.emit(WindowEvent::SetUserScale(factor)));
            }
        })
        .position_type(PositionType::Absolute)
        .left(Pixels(4.0))
        .top(Pixels(4.0))
        .size(Auto)
        .gap(Pixels(2.0));

        GlobalScaleResizeHandle::new(cx);
    })
}
