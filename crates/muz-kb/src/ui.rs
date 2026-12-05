//! Embeddable Rune virtual keyboard strip component (`view_strip`) for `muzdesk`.

use crate::keyboard::{
    KeyCapRect, KeyboardEvent, KeyboardLayout, KeyboardState, KeyboardTheme, note_name,
};
use rune::{Color, Cursor, El, Phase, TextStyle, col, el, row, text};
use std::rc::Rc;

pub type KbMutFn<S> = Rc<dyn Fn(&mut S) -> &mut KeyboardState>;
pub type EventFn<S> = Rc<dyn Fn(&mut S, KeyboardEvent)>;
pub type ActionFn<S> = Rc<dyn Fn(&mut S)>;

#[derive(Clone, Debug)]
pub struct StripOptions {
    pub width: f32,
    pub key_height: f32,
    pub theme: KeyboardTheme,
    pub show_bar: bool,
    pub show_keycaps: bool,
    pub show_note_names: bool,
    pub key_prefix: String,
}

impl Default for StripOptions {
    fn default() -> Self {
        Self::compact_dark(720.0)
    }
}

impl StripOptions {
    pub fn compact_dark(width: f32) -> Self {
        Self {
            width: width.max(320.0),
            key_height: 68.0,
            theme: KeyboardTheme::dark(),
            show_bar: true,
            show_keycaps: true,
            show_note_names: true,
            key_prefix: "muz-kb".into(),
        }
    }
}

pub struct StripBindings<S: 'static> {
    pub kb_mut: KbMutFn<S>,
    pub on_event: EventFn<S>,
    pub on_change: Option<ActionFn<S>>,
}

impl<S: 'static> StripBindings<S> {
    pub fn new(
        kb_mut: impl Fn(&mut S) -> &mut KeyboardState + 'static,
        on_event: impl Fn(&mut S, KeyboardEvent) + 'static,
    ) -> Self {
        Self {
            kb_mut: Rc::new(kb_mut),
            on_event: Rc::new(on_event),
            on_change: None,
        }
    }

    pub fn with_on_change(mut self, f: impl Fn(&mut S) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

fn mono(value: impl Into<String>, size: f32, color: Color) -> El {
    text(value.into())
        .font(TextStyle::new(size, 560.0).mono())
        .color(color)
}

fn label(value: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(value.into())
        .font(TextStyle::new(size, weight))
        .color(color)
}

fn dot(size: f32, color: Color) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

fn render_cap(
    cap: &KeyCapRect,
    theme: &KeyboardTheme,
    compact: bool,
    show_keycaps: bool,
    show_note_names: bool,
    prefix: &str,
) -> El {
    let (face, lip, ink, sub) = if cap.disabled {
        (
            theme.disabled_face,
            theme.disabled_lip,
            theme.muted,
            theme.muted,
        )
    } else if cap.is_active {
        (
            theme.accent,
            theme.accent_lip,
            theme.accent_ink,
            theme.accent_ink,
        )
    } else if cap.is_black && cap.in_chord {
        (
            theme.black_chord_face,
            theme.black_chord_lip,
            theme.black_ink,
            theme.black_sub,
        )
    } else if cap.is_black && cap.in_scale {
        (
            theme.black_scale_face,
            theme.black_scale_lip,
            theme.black_ink,
            theme.black_sub,
        )
    } else if cap.is_black {
        (
            theme.black_face,
            theme.black_lip,
            theme.black_ink,
            theme.black_sub,
        )
    } else if cap.in_chord {
        (
            theme.white_chord_face,
            theme.white_chord_lip,
            theme.white_ink,
            theme.white_sub,
        )
    } else if cap.in_scale {
        (
            theme.white_scale_face,
            theme.white_scale_lip,
            theme.white_ink,
            theme.white_sub,
        )
    } else {
        (
            theme.white_face,
            theme.white_lip,
            theme.white_ink,
            theme.white_sub,
        )
    };

    let lip_drop = if cap.is_active {
        1.5
    } else if cap.is_black {
        3.5
    } else {
        3.0
    };
    let face_h = (cap.h - lip_drop).max(4.0);
    let mut top = el().size(cap.w, face_h).radius(3.0).fill(face);

    if show_keycaps && cap.w >= 16.0 && face_h >= 16.0 {
        let sz = if compact {
            if cap.is_black { 9.0 } else { 10.0 }
        } else if cap.is_black {
            10.0
        } else {
            11.0
        };
        let y_from_bottom = if cap.is_black { 14.5 } else { 13.5 };
        top = top.child(mono(cap.keycap, sz, ink).absolute(5.0, (face_h - y_from_bottom).max(2.0)));
    }

    if !cap.is_black && show_note_names && cap.w >= 34.0 && face_h >= 24.0 {
        let x_off = if show_keycaps { 19.0 } else { 5.0 };
        top = top.child(mono(&cap.note_name, 8.5, sub).absolute(x_off, (face_h - 12.5).max(2.0)));
    }

    if (cap.in_chord || cap.in_scale) && !cap.disabled {
        let dot_color = if cap.is_active {
            theme.accent_ink
        } else if cap.in_chord {
            if cap.is_black {
                theme.black_chord_dot
            } else {
                theme.white_chord_dot
            }
        } else if cap.is_black {
            theme.black_scale_dot
        } else {
            theme.white_scale_dot
        };
        let dsz = if cap.is_chord_root { 5.5 } else { 4.0 };
        top = top.child(
            dot(dsz, dot_color)
                .absolute((cap.w - dsz - 4.0).max(2.0), (face_h - dsz - 4.0).max(2.0)),
        );
    }

    el().key(format!("{prefix}-cap-{}", cap.index))
        .size(cap.w, cap.h)
        .radius(3.0)
        .fill(lip)
        .absolute(cap.x, cap.y)
        .child(top)
}

/// Render the embedded `muz-kb` virtual keyboard strip inside a Rune host app.
pub fn view_strip<S: 'static>(
    kb: &KeyboardState,
    options: &StripOptions,
    bindings: StripBindings<S>,
) -> El {
    let theme = &options.theme;
    let total_w = options.width.max(320.0);
    let key_w = (total_w - 4.0).max(316.0);
    let key_h = options.key_height.max(44.0);
    let compact = key_h < 76.0 || total_w < 540.0;
    let prefix = options.key_prefix.as_str();

    let mut root = col().key(format!("{prefix}-strip")).w(total_w).gap(5.0);

    if options.show_bar {
        let pill_btn = |suffix: &str, text_lbl: String, active_fill: Option<Color>| {
            let fill = active_fill.unwrap_or(theme.surface);
            let fg = if active_fill.is_some() {
                theme.accent_ink
            } else {
                theme.ink
            };
            row()
                .key(format!("{prefix}-{suffix}"))
                .h(20.0)
                .px(7.0)
                .radius(4.0)
                .items_center()
                .border(1.0, theme.line)
                .fill(fill)
                .hover(theme.surface_hover)
                .cursor(Cursor::Pointer)
                .child(mono(text_lbl, 10.0, fg))
        };

        let km_dn = bindings.kb_mut.clone();
        let oc_dn = bindings.on_change.clone();
        let oct_dn = pill_btn("oct-dn", "Z-".into(), None).on_press(move |s: &mut S| {
            (km_dn)(s).shift_octave(-1);
            if let Some(cb) = &oc_dn {
                cb(s);
            }
        });

        let km_up = bindings.kb_mut.clone();
        let oc_up = bindings.on_change.clone();
        let oct_up = pill_btn("oct-up", "X+".into(), None).on_press(move |s: &mut S| {
            (km_up)(s).shift_octave(1);
            if let Some(cb) = &oc_up {
                cb(s);
            }
        });

        let km_lay = bindings.kb_mut.clone();
        let oe_lay = bindings.on_event.clone();
        let oc_lay = bindings.on_change.clone();
        let layout_btn =
            pill_btn("layout", kb.layout.label().into(), None).on_press(move |s: &mut S| {
                let next = (km_lay)(s).layout.toggle();
                let evs = (km_lay)(s).set_layout(next);
                for ev in evs {
                    (oe_lay)(s, ev);
                }
                if let Some(cb) = &oc_lay {
                    cb(s);
                }
            });

        let km_vel = bindings.kb_mut.clone();
        let oc_vel = bindings.on_change.clone();
        let vel_btn = pill_btn(
            "vel",
            format!("{} {}", kb.velocity_layer.label(), kb.velocity()),
            None,
        )
        .on_press(move |s: &mut S| {
            let cur = (km_vel)(s).velocity_layer;
            (km_vel)(s).velocity_layer = match cur {
                crate::keyboard::VelocityLayer::Ff => crate::keyboard::VelocityLayer::Pp,
                other => other.step_up(),
            };
            if let Some(cb) = &oc_vel {
                cb(s);
            }
        });

        let km_sus = bindings.kb_mut.clone();
        let oe_sus = bindings.on_event.clone();
        let oc_sus = bindings.on_change.clone();
        let sus_btn = pill_btn(
            "sus",
            "SUS".into(),
            kb.sustain_down.then_some(theme.sustain_badge),
        )
        .on_press(move |s: &mut S| {
            let next = !(km_sus)(s).sustain_down;
            let evs = (km_sus)(s).set_sustain(next);
            for ev in evs {
                (oe_sus)(s, ev);
            }
            if let Some(cb) = &oc_sus {
                cb(s);
            }
        });

        let km_latch = bindings.kb_mut.clone();
        let oe_latch = bindings.on_event.clone();
        let oc_latch = bindings.on_change.clone();
        let latch_btn = pill_btn(
            "latch",
            "CHORD LATCH".into(),
            kb.chord_latch.enabled.then_some(theme.latch_badge),
        )
        .on_press(move |s: &mut S| {
            let next = !(km_latch)(s).chord_latch.enabled;
            let evs = (km_latch)(s).set_chord_latch(next);
            for ev in evs {
                (oe_latch)(s, ev);
            }
            if let Some(cb) = &oc_latch {
                cb(s);
            }
        });

        let range_lbl = match kb.layout {
            KeyboardLayout::Piano => format!(
                "{}-{}",
                note_name(kb.base_midi()),
                note_name((kb.base_midi() as usize + 17).min(127) as u8)
            ),
            KeyboardLayout::Isomorphic => format!(
                "4ths {}-{}",
                note_name(kb.base_midi()),
                note_name((kb.base_midi() as usize + 17).min(127) as u8)
            ),
        };

        let mut right = row().items_center().gap(6.0);
        right = right.child(
            row()
                .items_center()
                .gap(4.0)
                .px(6.0)
                .h(20.0)
                .radius(4.0)
                .fill(theme.surface)
                .child(dot(5.0, theme.black_scale_dot))
                .child(label(kb.guide.key_label(), 10.0, 560.0, theme.ink)),
        );
        if let Some(chord) = &kb.guide.active_chord_symbol {
            right = right.child(
                row()
                    .items_center()
                    .gap(4.0)
                    .px(6.0)
                    .h(20.0)
                    .radius(4.0)
                    .fill(theme.surface)
                    .child(dot(5.0, theme.black_chord_dot))
                    .child(mono(chord.clone(), 10.0, theme.ink)),
            );
        }
        right = right.child(mono(range_lbl, 9.5, theme.muted));

        let bar = row()
            .w(total_w)
            .h(22.0)
            .items_center()
            .justify_between()
            .gap(6.0)
            .child(
                row()
                    .items_center()
                    .gap(4.0)
                    .child(oct_dn)
                    .child(mono(kb.base_octave.label(), 10.5, theme.ink))
                    .child(oct_up)
                    .child(layout_btn)
                    .child(vel_btn)
                    .child(sus_btn)
                    .child(latch_btn),
            )
            .child(right);
        root = root.child(bar);
    }

    let layout = kb.visual_layout(key_w, key_h);
    let layout_for_drag = layout.clone();
    let km_drag = bindings.kb_mut.clone();
    let oe_drag = bindings.on_event.clone();

    let surface = el()
        .size(key_w, key_h)
        .absolute(2.0, 2.0)
        .cursor(Cursor::Pointer)
        .children(layout.caps.iter().map(|cap| {
            render_cap(
                cap,
                theme,
                compact,
                options.show_keycaps,
                options.show_note_names,
                prefix,
            )
        }))
        .on_drag(move |s: &mut S, d, _| {
            let next = if d.phase == Phase::Up {
                None
            } else {
                layout_for_drag.hit_test(d.x, d.y)
            };
            let events = (km_drag)(s).set_mouse_key(next);
            for ev in events {
                (oe_drag)(s, ev);
            }
        });

    root.child(
        el().key(format!("{prefix}-bed"))
            .size(key_w + 4.0, key_h + 4.0)
            .radius(5.0)
            .fill(theme.bed)
            .child(surface),
    )
}
