//! Living "Моя волна" hero component with bass-reactive orb (`--bass-energy`) and Rotor tuning chips.

use dioxus::prelude::*;
use dore_core::{LoadStatus, PlaybackStatus, UiCommand};
use dore_domain::{WaveSeed, WaveSettings};

use crate::components::icons::{IconPause, IconPlay, IconThumbsDown};
use crate::state::{AppRoute, UiContext};

#[component]
pub fn MyWaveHeroButton() -> Element {
    let mut ctx = use_context::<UiContext>();
    let wave = ctx.wave.read().clone();
    let app = ctx.app.read();
    let is_authenticated = app.auth.is_authenticated();
    let playback = app.playback.clone();
    let current_track = app.current_track.clone();
    drop(app);

    let wave_playing = wave.active && playback == PlaybackStatus::Playing;
    let settings = wave.settings.clone();

    let toggle_wave = {
        let wave_active = wave.active;
        let settings_clone = settings.clone();
        move |_| {
            if wave_active {
                ctx.dispatch(UiCommand::TogglePlayPause);
            } else if is_authenticated {
                ctx.dispatch(UiCommand::StartWave {
                    seeds: vec![WaveSeed::OnYourWave],
                    settings: settings_clone.clone(),
                });
            } else {
                ctx.dispatch(UiCommand::StartDemoWave {
                    settings: settings_clone.clone(),
                });
            }
        }
    };

    let diversity_options: &[(&str, &str)] = &[
        ("default", "Баланс"),
        ("favorite", "Любимое"),
        ("discover", "Незнакомое"),
        ("popular", "Популярное"),
    ];
    let mood_options: &[(&str, &str)] = &[
        ("all", "Любое"),
        ("active", "Бодрое"),
        ("calm", "Спокойное"),
        ("happy", "Весёлое"),
        ("sad", "Грустное"),
    ];
    let lang_options: &[(&str, &str)] = &[
        ("any", "Все языки"),
        ("russian", "Русский"),
        ("not-russian", "Иностранный"),
        ("without-words", "Без слов"),
    ];

    rsx! {
        section { class: "wave-hero",
            div { class: if wave_playing { "wave-orb-wrap playing" } else { "wave-orb-wrap" },
                div { class: "wave-orb-halo", aria_hidden: "true" }
                div { class: "vinyl-pulse-ring ring-1", aria_hidden: "true" }
                div { class: "vinyl-pulse-ring ring-2", aria_hidden: "true" }
                div { class: "vinyl-pulse-ring ring-3", aria_hidden: "true" }
                button {
                    class: if wave_playing { "wave-orb-btn playing" } else { "wave-orb-btn" },
                    title: if wave_playing { "Пауза «Моей волны»" } else { "Запустить «Мою волну»" },
                    onclick: toggle_wave,
                    div { class: "vinyl-disc", aria_hidden: "true",
                        div { class: "vinyl-grooves" }
                        div { class: "vinyl-sheen" }
                    }
                    div { class: "wave-orb-inner",
                        div { class: "vinyl-spindle-ring", aria_hidden: "true" }
                        if wave.status == LoadStatus::Loading {
                            span { style: "font-size: 12px; font-weight: 700; position: relative;", "…" }
                        } else if wave_playing {
                            IconPause { size: 26 }
                        } else {
                            IconPlay { size: 26 }
                        }
                    }
                }
            }

            div { class: "wave-hero-content",
                div { class: "wave-eyebrow",
                    span { "Моя волна · Rotor" }
                    if wave.demo_mode {
                        span { class: "badge badge-hybrid", "Демо-режим" }
                    } else if wave.active {
                        span { class: "badge badge-yandex", "В эфире · в очереди +{wave.upcoming_count}" }
                    }
                }

                h1 { class: "wave-title",
                    if wave.active {
                        if let Some(track) = &current_track {
                            "{track.title}"
                        } else {
                            "Моя волна"
                        }
                    } else {
                        "Бесконечный поток под ваш вкус"
                    }
                }

                p { class: "wave-subtitle",
                    if wave.active {
                        if let Some(track) = &current_track {
                            "{track.artists_display()} · {wave.vibe_summary.as_deref().unwrap_or_default()}"
                        } else {
                            "{wave.vibe_summary.as_deref().unwrap_or_default()}"
                        }
                    } else if !is_authenticated {
                        "Войдите в Яндекс Музыку для персональной «Моей волны» по Rotor API или нажмите на сферу, чтобы проверить живую анимацию и 60 Гц спектр в демо-режиме."
                    } else {
                        "Сессионный протокол Rotor с мгновенным feedback (skip, like, dislike) и автоматической подгрузкой батчей."
                    }
                }

                if let LoadStatus::Error(err) = &wave.status {
                    div { style: "display: flex; align-items: center; gap: 10px; color: #fca5a5; font-size: 12.5px;",
                        span { "Ошибка волны: {err}" }
                        button {
                            class: "btn btn-secondary btn-sm",
                            onclick: {
                                let s = settings.clone();
                                move |_| ctx.dispatch(UiCommand::StartWave {
                                    seeds: vec![WaveSeed::OnYourWave],
                                    settings: s.clone(),
                                })
                            },
                            "Повторить"
                        }
                    }
                }

                // Action row
                div { style: "display: flex; flex-wrap: wrap; align-items: center; gap: 10px;",
                    if !is_authenticated {
                        button {
                            class: "btn btn-primary",
                            onclick: move |_| ctx.navigate(AppRoute::Login),
                            "Войти для персональной волны"
                        }
                        button {
                            class: "btn btn-secondary",
                            onclick: {
                                let s = settings.clone();
                                move |_| ctx.dispatch(UiCommand::StartDemoWave { settings: s.clone() })
                            },
                            if wave.demo_mode { "Перезапустить демо-волну" } else { "Запустить демо-волну" }
                        }
                    } else {
                        button {
                            class: "btn btn-primary",
                            onclick: {
                                let s = settings.clone();
                                let active = wave.active;
                                move |_| {
                                    if active {
                                        ctx.dispatch(UiCommand::TogglePlayPause);
                                    } else {
                                        ctx.dispatch(UiCommand::StartWave {
                                            seeds: vec![WaveSeed::OnYourWave],
                                            settings: s.clone(),
                                        });
                                    }
                                }
                            },
                            if wave_playing { "Пауза" } else { "Слушать «Мою волну»" }
                        }
                    }

                    if wave.active {
                        button {
                            class: "btn btn-secondary btn-sm",
                            title: "Не нравится — пропустить и перенастроить волну",
                            onclick: move |_| ctx.dispatch(UiCommand::WaveDislikeCurrent),
                            IconThumbsDown { size: 14 }
                            "Не моё"
                        }
                    }
                }

                // Tuning chips: Diversity, Mood, Language
                div { style: "display: flex; flex-direction: column; gap: 6px; margin-top: 4px;",
                    div { class: "chip-row",
                        for &(code, label) in diversity_options {
                            {
                                let current_val = settings.diversity.as_deref().unwrap_or("default");
                                let active = current_val == code;
                                let next_settings = WaveSettings {
                                    diversity: if code == "default" { None } else { Some(code.to_owned()) },
                                    ..settings.clone()
                                };
                                rsx! {
                                    button {
                                        key: "div-{code}",
                                        class: if active { "chip active" } else { "chip" },
                                        onclick: move |_| ctx.dispatch(UiCommand::UpdateWaveSettings(next_settings.clone())),
                                        "{label}"
                                    }
                                }
                            }
                        }
                        span { style: "width: 1px; background: var(--border-subtle); margin: 2px 4px;" }
                        for &(code, label) in mood_options {
                            {
                                let current_val = settings.mood_energy.as_deref().unwrap_or("all");
                                let active = current_val == code;
                                let next_settings = WaveSettings {
                                    mood_energy: if code == "all" { None } else { Some(code.to_owned()) },
                                    ..settings.clone()
                                };
                                rsx! {
                                    button {
                                        key: "mood-{code}",
                                        class: if active { "chip active" } else { "chip" },
                                        onclick: move |_| ctx.dispatch(UiCommand::UpdateWaveSettings(next_settings.clone())),
                                        "{label}"
                                    }
                                }
                            }
                        }
                        span { style: "width: 1px; background: var(--border-subtle); margin: 2px 4px;" }
                        for &(code, label) in lang_options {
                            {
                                let current_val = settings.language.as_deref().unwrap_or("any");
                                let active = current_val == code;
                                let next_settings = WaveSettings {
                                    language: if code == "any" { None } else { Some(code.to_owned()) },
                                    ..settings.clone()
                                };
                                rsx! {
                                    button {
                                        key: "lang-{code}",
                                        class: if active { "chip active" } else { "chip" },
                                        onclick: move |_| ctx.dispatch(UiCommand::UpdateWaveSettings(next_settings.clone())),
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
