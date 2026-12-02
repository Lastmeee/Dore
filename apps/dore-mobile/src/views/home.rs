//! Home view: spinning rainbow My Wave vinyl orb + mood chips, playlist carousel, and recent tracks.

use dioxus::prelude::*;
use dore_core::{LoadStatus, PlaybackStatus, UiCommand};
use dore_domain::{PlaylistOrigin, WaveSeed, WaveSettings};

use crate::components::icons::{IconPause, IconPlay};
use crate::components::track_row::MobileTrackRow;
use crate::state::{MobileCtx, MobileRoute};

#[component]
pub fn MobileHomeView() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let wave = ctx.wave.read().clone();
    let app = ctx.app.read();
    let recent = app.library.recent_tracks.clone();
    let playlists = app.library.playlists.clone();
    let is_auth = app.auth.is_authenticated();
    let playing = app.playback == PlaybackStatus::Playing;
    let current_track = app.current_track.clone();
    drop(app);

    let wave_playing = wave.active && playing;
    let settings = wave.settings.clone();

    let mood_options: &[(&str, &str)] = &[
        ("all", "Любое"),
        ("active", "Бодрое"),
        ("calm", "Спокойное"),
        ("happy", "Весёлое"),
        ("sad", "Грустное"),
    ];

    let active_mood = settings
        .mood_energy
        .clone()
        .unwrap_or_else(|| "all".to_owned());

    let vibe_summary = wave
        .vibe_summary
        .clone()
        .unwrap_or_else(|| "Бесконечный поток под ваш вкус".to_owned());

    rsx! {
        div { class: "m-page-stack",
            // My Wave Vinyl Hero Card
            section { class: "m-card m-wave-card",
                div { class: "m-wave-hero-row",
                    div { class: if wave_playing { "m-vinyl-wrap playing" } else { "m-vinyl-wrap" },
                        div { class: "m-vinyl-ring r1", aria_hidden: "true" }
                        div { class: "m-vinyl-ring r2", aria_hidden: "true" }
                        div { class: "m-vinyl-ring r3", aria_hidden: "true" }
                        button {
                            class: if wave_playing { "m-vinyl-btn playing" } else { "m-vinyl-btn" },
                            aria_label: if wave_playing { "Пауза Моей волны" } else { "Запустить Мою волну" },
                            onclick: {
                                let wave_active = wave.active;
                                let settings_clone = settings.clone();
                                move |_| {
                                    if wave_active {
                                        ctx.dispatch(UiCommand::TogglePlayPause);
                                    } else if is_auth {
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
                            },
                            div { class: "m-vinyl-disc", aria_hidden: "true",
                                div { class: "m-vinyl-grooves" }
                                div { class: "m-vinyl-sheen" }
                            }
                            div { class: "m-vinyl-center",
                                if wave.status == LoadStatus::Loading {
                                    span { style: "font-size: 13px; font-weight: 700;", "…" }
                                } else if wave_playing {
                                    IconPause { size: 22 }
                                } else {
                                    IconPlay { size: 22 }
                                }
                            }
                        }
                    }

                    div { class: "m-wave-meta",
                        div { class: "m-wave-eyebrow",
                            span { "МОЯ ВОЛНА" }
                            if wave.demo_mode {
                                span { class: "m-badge m-badge-accent", "Демо" }
                            } else if wave.active {
                                span { class: "m-badge m-badge-ym", "В эфире" }
                            }
                        }
                        h2 { class: "m-wave-title",
                            if wave.active {
                                if let Some(tr) = &current_track {
                                    "{tr.title}"
                                } else {
                                    "Моя волна"
                                }
                            } else {
                                "Поток под ваш вкус"
                            }
                        }
                        p { class: "m-wave-sub",
                            if wave.active {
                                if let Some(tr) = &current_track {
                                    "{tr.artists_display()}"
                                } else {
                                    "{vibe_summary}"
                                }
                            } else {
                                "{vibe_summary}"
                            }
                        }
                    }
                }

                // Mood tuning chips
                div { class: "m-chips-row",
                    for (code, label) in mood_options {
                        {
                            let is_active = active_mood == *code;
                            let code_owned = (*code).to_owned();
                            let mut next_settings: WaveSettings = settings.clone();
                            let wave_active = wave.active;
                            rsx! {
                                button {
                                    key: "{code}",
                                    class: if is_active { "m-chip active" } else { "m-chip" },
                                    onclick: move |_| {
                                        next_settings.mood_energy = if code_owned == "all" {
                                            None
                                        } else {
                                            Some(code_owned.clone())
                                        };
                                        if wave_active {
                                            ctx.dispatch(UiCommand::UpdateWaveSettings(next_settings.clone()));
                                        } else if is_auth {
                                            ctx.dispatch(UiCommand::StartWave {
                                                seeds: vec![WaveSeed::OnYourWave],
                                                settings: next_settings.clone(),
                                            });
                                        } else {
                                            ctx.dispatch(UiCommand::StartDemoWave {
                                                settings: next_settings.clone(),
                                            });
                                        }
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }

            // Horizontal Playlists Carousel
            if !playlists.is_empty() {
                section { class: "m-section",
                    div { class: "m-section-head",
                        h3 { class: "m-section-title", "Плейлисты" }
                        button {
                            class: "m-text-accent-btn",
                            onclick: move |_| ctx.route.set(MobileRoute::Library),
                            "Все →"
                        }
                    }
                    div { class: "m-pl-carousel",
                        for (idx, pl) in playlists.into_iter().take(8).enumerate() {
                            {
                                let pid = pl.id.clone();
                                let kind_label = match pl.origin {
                                    PlaylistOrigin::DoreHybrid => "Гибридный",
                                    PlaylistOrigin::YandexCloud => "ЯМ",
                                };
                                let grad_cls = match idx % 4 {
                                    0 => "m-pl-cover m-grad-1",
                                    1 => "m-pl-cover m-grad-2",
                                    2 => "m-pl-cover m-grad-3",
                                    _ => "m-pl-cover m-grad-4",
                                };
                                rsx! {
                                    div {
                                        key: "{pl.id}",
                                        class: "m-pl-card",
                                        onclick: move |_| ctx.open_playlist(pid.clone()),
                                        if let Some(cover) = &pl.cover_url {
                                            div { class: "m-pl-cover",
                                                img { class: "m-pl-cover-img", src: "{cover}", alt: "{pl.title}" }
                                                span { class: "m-pl-kind-pill", "{kind_label}" }
                                            }
                                        } else {
                                            div { class: "{grad_cls}",
                                                span { class: "m-pl-kind-pill", "{kind_label}" }
                                            }
                                        }
                                        div { class: "m-pl-card-title", "{pl.title}" }
                                        div { class: "m-pl-card-sub", "{pl.track_count} треков" }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Recently Played
            if !recent.is_empty() {
                section { class: "m-section",
                    div { class: "m-section-head",
                        h3 { class: "m-section-title", "Недавно прослушано" }
                    }
                    div { class: "m-card m-list-card",
                        for (idx, track) in recent.iter().take(12).cloned().enumerate() {
                            MobileTrackRow {
                                key: "{track.uri}-{idx}",
                                track,
                                queue: recent.clone(),
                                index: idx,
                            }
                        }
                    }
                }
            }
        }
    }
}
