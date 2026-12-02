use dioxus::prelude::*;
use dore_core::{EQ_BAND_LABELS, EQUALIZER_PRESETS, UiCommand};

use crate::components::icons::IconClose;
use crate::state::UiContext;

fn format_db(db: f32) -> String {
    if db.abs() < 0.05 {
        "0.0".to_owned()
    } else if db > 0.0 {
        format!("+{db:.1}")
    } else {
        format!("{db:.1}")
    }
}

#[component]
pub fn EqualizerPanel(#[props(default = false)] compact: bool) -> Element {
    let ctx = use_context::<UiContext>();
    let settings = ctx.app.read().settings.clone();
    let eq = settings.equalizer.clone();
    let is_custom = eq.preset == "custom"
        || !EQUALIZER_PRESETS.iter().any(|p| p.id == eq.preset);

    let save_eq = {
        let base = settings.clone();
        move |next_eq: dore_core::EqualizerSettings| {
            let mut next = base.clone();
            next.equalizer = next_eq;
            ctx.dispatch(UiCommand::UpdateSettings(next));
        }
    };

    rsx! {
        div { class: if eq.enabled { "eq-panel" } else { "eq-panel eq-disabled" },
            div { class: "eq-toolbar",
                div { class: "eq-toolbar-left",
                    button {
                        class: if eq.enabled { "toggle-switch on" } else { "toggle-switch" },
                        title: if eq.enabled { "Выключить эквалайзер" } else { "Включить эквалайзер" },
                        onclick: {
                            let mut next_eq = eq.clone();
                            let save = save_eq.clone();
                            move |_| {
                                next_eq.enabled = !next_eq.enabled;
                                save(next_eq.clone());
                            }
                        },
                        div { class: "toggle-knob" }
                    }
                    span { class: "eq-status-label",
                        if eq.enabled { "Эквалайзер включён" } else { "Эквалайзер выключен" }
                    }
                    if is_custom {
                        span { class: "badge badge-accent", "Свой" }
                    }
                }
                button {
                    class: "btn btn-secondary btn-sm",
                    onclick: {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        move |_| {
                            next_eq.apply_preset("flat");
                            save(next_eq.clone());
                        }
                    },
                    "Сбросить"
                }
            }

            div { class: "eq-presets",
                for preset in EQUALIZER_PRESETS.iter() {
                    {
                        let active = eq.preset == preset.id;
                        let preset_id = preset.id;
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        rsx! {
                            button {
                                key: "{preset.id}",
                                class: if active { "chip active" } else { "chip" },
                                onclick: move |_| {
                                    next_eq.apply_preset(preset_id);
                                    next_eq.enabled = true;
                                    save(next_eq.clone());
                                },
                                "{preset.label}"
                            }
                        }
                    }
                }
            }

            div { class: "eq-preamp-row",
                span { class: "eq-preamp-label", "Предусиление" }
                input {
                    r#type: "range",
                    class: "range-slider eq-preamp-slider",
                    min: "-12",
                    max: "12",
                    step: "0.5",
                    value: "{eq.preamp_db}",
                    oninput: {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        move |e| {
                            if let Ok(val) = e.value().parse::<f32>() {
                                next_eq.preamp_db = val.clamp(-12.0, 12.0);
                                next_eq.preset = "custom".to_owned();
                                save(next_eq.clone());
                            }
                        }
                    },
                }
                span { class: "eq-db-readout", "{format_db(eq.preamp_db)} дБ" }
            }

            div { class: if compact { "eq-bands-grid compact" } else { "eq-bands-grid" },
                for (idx, (&label, &gain_db)) in EQ_BAND_LABELS.iter().zip(eq.bands_db.iter()).enumerate() {
                    {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        rsx! {
                            div { key: "{idx}", class: "eq-band-col",
                                span { class: "eq-band-val", "{format_db(gain_db)}" }
                                div { class: "eq-slider-wrap",
                                    input {
                                        r#type: "range",
                                        class: "eq-band-slider",
                                        min: "-12",
                                        max: "12",
                                        step: "0.5",
                                        value: "{gain_db}",
                                        oninput: move |e| {
                                            if let Ok(val) = e.value().parse::<f32>()
                                                && let Some(slot) = next_eq.bands_db.get_mut(idx)
                                            {
                                                *slot = val.clamp(-12.0, 12.0);
                                                next_eq.preset = "custom".to_owned();
                                                next_eq.enabled = true;
                                                save(next_eq.clone());
                                            }
                                        },
                                    }
                                }
                                span { class: "eq-band-freq", "{label}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn EqualizerModal() -> Element {
    let mut ctx = use_context::<UiContext>();
    if !*ctx.eq_modal_open.read() {
        return rsx! {};
    }

    rsx! {
        div {
            class: "modal-backdrop",
            onclick: move |_| ctx.eq_modal_open.set(false),
            div {
                class: "modal-card eq-modal-card",
                onclick: move |e| e.stop_propagation(),
                div { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 14px;",
                    div {
                        h3 { style: "font-size: 18px; font-weight: 700; margin: 0;", "10-полосный эквалайзер" }
                        p { style: "color: var(--ink-secondary); font-size: 12px; margin: 4px 0 0;",
                            "Изменения применяются в реальном времени без прерывания звука"
                        }
                    }
                    button {
                        class: "icon-btn",
                        title: "Закрыть",
                        onclick: move |_| ctx.eq_modal_open.set(false),
                        IconClose {}
                    }
                }
                EqualizerPanel { compact: false }
            }
        }
    }
}
