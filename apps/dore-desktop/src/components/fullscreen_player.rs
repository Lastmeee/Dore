//! Immersive `FullscreenPlayer` overlay with large cover art, 32-band `<canvas>` spectrum, and transport controls.

use dioxus::prelude::*;
use dore_core::{PlaybackStatus, QueueMode, RepeatMode, UiCommand};
use dore_domain::ProviderKind;

use crate::components::icons::{
    IconClose, IconHeart, IconMusic, IconNext, IconPause, IconPlay, IconPrev, IconRepeat,
    IconShuffle, IconThumbsDown,
};
use crate::components::player_bar::IsolatedSeekBar;
use crate::components::spectrum_canvas::{SpectrumCanvas, SpectrumSize};
use crate::state::UiContext;

#[component]
pub fn FullscreenPlayer() -> Element {
    let mut ctx = use_context::<UiContext>();
    if !*ctx.fullscreen_open.read() {
        return rsx! {};
    }

    let app = ctx.app.read();
    let Some(track) = app.current_track.clone() else {
        return rsx! {};
    };
    let is_playing = app.playback == PlaybackStatus::Playing;
    let is_liked = app.library.liked_uris.contains(&track.uri);
    let codec = app.active_codec_label.clone();
    let shuffle = app.shuffle;
    let repeat_mode = app.repeat_mode;
    let is_wave = app.queue.mode == QueueMode::MyWave;
    let next_track = app
        .queue
        .current_index
        .and_then(|idx| app.queue.items.get(idx + 1).cloned());
    drop(app);

    rsx! {
        div { class: "fullscreen-overlay",
            div { style: "display: flex; align-items: center; justify-content: space-between;",
                div { style: "display: flex; align-items: center; gap: 10px;",
                    if is_wave {
                        span { class: "badge badge-yandex", "Моя волна" }
                    }
                    match track.provider() {
                        ProviderKind::Yandex => rsx! { span { class: "badge badge-yandex", "Яндекс Музыка" } },
                        ProviderKind::SoundCloud => rsx! { span { class: "badge badge-soundcloud", "SoundCloud" } },
                        ProviderKind::Local => rsx! { span { class: "badge badge-local", "Локальный файл" } },
                    }
                    if let Some(c) = codec {
                        span { class: "badge badge-lossless", "{c}" }
                    }
                }
                button {
                    class: "btn btn-secondary btn-sm",
                    onclick: move |_| ctx.fullscreen_open.set(false),
                    IconClose { size: 14 }
                    "Свернуть"
                }
            }

            div { class: "fullscreen-body",
                div { class: "fullscreen-art",
                    if let Some(art) = &track.artwork_url {
                        img { src: "{art}", alt: "{track.title}" }
                    } else {
                        IconMusic { size: 72 }
                    }
                }

                div { style: "display: flex; flex-direction: column; gap: 18px; min-width: 0;",
                    div { style: "display: flex; flex-direction: column; gap: 6px;",
                        h1 { style: "margin: 0; font-size: 34px; font-weight: 800; letter-spacing: -0.02em; line-height: 1.12;",
                            "{track.title}"
                        }
                        p { style: "margin: 0; font-size: 17px; color: var(--ink-secondary);",
                            "{track.artists_display()}"
                        }
                        if let Some(album) = &track.album {
                            span { style: "font-size: 13px; color: var(--ink-muted);",
                                "Альбом: {album.title}"
                            }
                        }
                    }

                    SpectrumCanvas { size: SpectrumSize::Full }

                    IsolatedSeekBar {}

                    div { style: "display: flex; align-items: center; justify-content: space-between; gap: 14px;",
                        div { style: "display: flex; align-items: center; gap: 10px;",
                            button {
                                class: if is_liked { "icon-btn liked" } else { "icon-btn" },
                                title: if is_liked { "Убрать лайк" } else { "Мне нравится" },
                                onclick: {
                                    let t = track.clone();
                                    move |_| ctx.dispatch(UiCommand::ToggleLike(t.clone()))
                                },
                                IconHeart { size: 20, filled: is_liked }
                            }
                            if is_wave {
                                button {
                                    class: "icon-btn",
                                    title: "Не моё (дизлайк волны)",
                                    onclick: move |_| ctx.dispatch(UiCommand::WaveDislikeCurrent),
                                    IconThumbsDown { size: 18 }
                                }
                            }
                        }

                        div { class: "transport-row", style: "gap: 14px;",
                            button {
                                class: if shuffle { "icon-btn active" } else { "icon-btn" },
                                onclick: move |_| ctx.dispatch(UiCommand::ToggleShuffle),
                                IconShuffle { size: 18 }
                            }
                            button {
                                class: "icon-btn",
                                onclick: move |_| ctx.dispatch(UiCommand::PreviousTrack),
                                IconPrev { size: 22 }
                            }
                            button {
                                class: "play-btn-main",
                                style: "width: 52px; height: 52px;",
                                onclick: move |_| ctx.dispatch(UiCommand::TogglePlayPause),
                                if is_playing {
                                    IconPause { size: 24 }
                                } else {
                                    IconPlay { size: 24 }
                                }
                            }
                            button {
                                class: "icon-btn",
                                onclick: move |_| ctx.dispatch(UiCommand::NextTrack),
                                IconNext { size: 22 }
                            }
                            button {
                                class: if repeat_mode != RepeatMode::Off { "icon-btn active" } else { "icon-btn" },
                                onclick: move |_| ctx.dispatch(UiCommand::SetRepeatMode(repeat_mode.next())),
                                IconRepeat { size: 18 }
                            }
                        }

                        div { style: "min-width: 140px; text-align: right; font-size: 12px; color: var(--ink-muted);",
                            if let Some(next) = next_track {
                                span { "Далее: " }
                                strong { style: "color: var(--ink-secondary);", "{next.title}" }
                            }
                        }
                    }
                }
            }
        }
    }
}
