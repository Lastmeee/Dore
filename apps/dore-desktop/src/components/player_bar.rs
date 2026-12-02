//! Persistent glassmorphic `PlayerBar` with isolated `SeekBar` subscribed exclusively to `PlaybackProgress`.

use std::time::Duration;

use dioxus::prelude::*;
use dore_core::{PlaybackStatus, RepeatMode, UiCommand};
use dore_domain::ProviderKind;

use crate::components::icons::{
    IconExpand, IconHeart, IconMusic, IconNext, IconPause, IconPlay, IconPrev, IconQueue,
    IconRepeat, IconShuffle, IconSliders, IconVolume,
};
use crate::components::spectrum_canvas::{SpectrumCanvas, SpectrumSize};
use crate::state::{UiContext, format_duration_ms};

/// Isolated seek bar subscribed ONLY to `ctx.progress` (~12 Hz) so `PlayerBar` & views stay idle.
#[component]
pub fn IsolatedSeekBar() -> Element {
    let ctx = use_context::<UiContext>();
    let progress = *ctx.progress.read();
    let max_ms = progress.duration_ms.max(1);
    let pos_ms = progress.position_ms.min(max_ms);
    let pct = (pos_ms as f64 / max_ms as f64 * 100.0).clamp(0.0, 100.0);
    let buf_pct = (f64::from(progress.buffered_ratio) * 100.0).clamp(0.0, 100.0);

    rsx! {
        div { class: "seek-row",
            span { class: "time-label", style: "text-align: right;", "{format_duration_ms(pos_ms)}" }
            div { class: "seek-track-wrap",
                div { class: "seek-track",
                    div { class: "seek-buffered", style: "width: {buf_pct:.2}%;" }
                    div { class: "seek-fill", style: "width: {pct:.2}%;" }
                }
                div { class: "seek-thumb", style: "left: {pct:.2}%;" }
                input {
                    r#type: "range",
                    class: "seek-native-input",
                    min: "0",
                    max: "{max_ms}",
                    value: "{pos_ms}",
                    disabled: progress.duration_ms == 0,
                    oninput: move |evt| {
                        if let Ok(ms) = evt.value().parse::<u64>() {
                            ctx.dispatch(UiCommand::Seek(Duration::from_millis(ms)));
                        }
                    },
                }
            }
            span { class: "time-label", "{format_duration_ms(progress.duration_ms)}" }
        }
    }
}

#[component]
pub fn PlayerBar() -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let current = app.current_track.clone();
    let playback = app.playback.clone();
    let codec_label = app.active_codec_label.clone();
    let volume = app.volume;
    let muted = app.muted;
    let shuffle = app.shuffle;
    let repeat_mode = app.repeat_mode;
    let eq_enabled = app.settings.equalizer.enabled;
    let queue_len = app.queue.items.len();
    let is_liked = current
        .as_ref()
        .is_some_and(|t| app.library.liked_uris.contains(&t.uri));
    drop(app);

    let is_playing = playback == PlaybackStatus::Playing;
    let has_current = current.is_some();
    let queue_open = *ctx.queue_open.read();
    let eq_modal_open = *ctx.eq_modal_open.read();
    let volume_pct = if muted { 0 } else { (volume * 100.0).round() as u32 };

    rsx! {
        footer { class: "player-bar",
            // Left: Cover art, title/artist, provider + codec badge, like toggle
            div { class: "player-now",
                div {
                    class: "player-cover",
                    title: "Открыть полноэкранный плеер",
                    onclick: move |_| {
                        if has_current {
                            let cur = *ctx.fullscreen_open.peek();
                            ctx.fullscreen_open.set(!cur);
                        }
                    },
                    if let Some(art) = current.as_ref().and_then(|t| t.artwork_url.as_ref()) {
                        img { src: "{art}", alt: "Обложка" }
                    } else {
                        IconMusic { size: 22 }
                    }
                }

                if let Some(track) = current.clone() {
                    div { class: "track-text", style: "flex: 1;",
                        div { class: "track-title-line",
                            span { class: "track-title", "{track.title}" }
                            match track.provider() {
                                ProviderKind::Yandex => rsx! { span { class: "badge badge-yandex", "ЯМ" } },
                                ProviderKind::SoundCloud => rsx! { span { class: "badge badge-soundcloud", "SC" } },
                                ProviderKind::Local => rsx! { span { class: "badge badge-local", "ЛОК" } },
                            }
                        }
                        div { style: "display: flex; align-items: center; gap: 6px; min-width: 0;",
                            span { class: "track-artist", "{track.artists_display()}" }
                            if let Some(codec) = codec_label {
                                span { class: "badge badge-lossless", style: "font-size: 9.5px; padding: 1px 5px;", "{codec}" }
                            }
                        }
                    }

                    button {
                        class: if is_liked { "icon-btn liked" } else { "icon-btn" },
                        title: if is_liked { "Убрать из «Мне нравится»" } else { "В «Мне нравится»" },
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleLike(track.clone())),
                        IconHeart { filled: is_liked }
                    }
                } else {
                    div { class: "track-text",
                        span { class: "track-title", style: "color: var(--ink-secondary);", "Ничего не играет" }
                        span { class: "track-artist", "Запустите «Мою волну» или выберите трек" }
                    }
                }
            }

            // Center: Transport buttons + isolated 12 Hz SeekBar
            div { class: "player-center",
                div { class: "transport-row",
                    button {
                        class: if shuffle { "icon-btn active" } else { "icon-btn" },
                        title: "Перемешать",
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleShuffle),
                        IconShuffle {}
                    }
                    button {
                        class: "icon-btn",
                        title: "Предыдущий трек",
                        disabled: !has_current,
                        onclick: move |_| ctx.dispatch(UiCommand::PreviousTrack),
                        IconPrev {}
                    }
                    button {
                        class: "play-btn-main",
                        title: if is_playing { "Пауза" } else { "Воспроизвести" },
                        onclick: move |_| ctx.dispatch(UiCommand::TogglePlayPause),
                        if is_playing {
                            IconPause { size: 18 }
                        } else {
                            IconPlay { size: 18 }
                        }
                    }
                    button {
                        class: "icon-btn",
                        title: "Следующий трек",
                        disabled: !has_current,
                        onclick: move |_| ctx.dispatch(UiCommand::NextTrack),
                        IconNext {}
                    }
                    button {
                        class: if repeat_mode != RepeatMode::Off { "icon-btn active" } else { "icon-btn" },
                        title: match repeat_mode {
                            RepeatMode::Off => "Повтор выкл.",
                            RepeatMode::All => "Повтор очереди",
                            RepeatMode::One => "Повтор трека",
                        },
                        onclick: move |_| ctx.dispatch(UiCommand::SetRepeatMode(repeat_mode.next())),
                        div { style: "position: relative; display: flex; align-items: center;",
                            IconRepeat {}
                            if repeat_mode == RepeatMode::One {
                                span {
                                    style: "position: absolute; font-size: 8px; font-weight: 800; bottom: -4px; right: -5px;",
                                    "1"
                                }
                            }
                        }
                    }
                }

                IsolatedSeekBar {}
            }

            // Right: Mini live 32-band canvas spectrum, EQ, Queue drawer toggle, Fullscreen toggle, Volume
            div { class: "player-right",
                SpectrumCanvas { size: SpectrumSize::Mini }

                button {
                    class: if eq_enabled || eq_modal_open { "icon-btn active" } else { "icon-btn" },
                    title: "Эквалайзер",
                    onclick: move |_| {
                        let cur = *ctx.eq_modal_open.peek();
                        ctx.eq_modal_open.set(!cur);
                    },
                    IconSliders {}
                }

                button {
                    class: if queue_open { "icon-btn active" } else { "icon-btn" },
                    title: "Очередь воспроизведения ({queue_len})",
                    onclick: move |_| {
                        let cur = *ctx.queue_open.peek();
                        ctx.queue_open.set(!cur);
                    },
                    IconQueue {}
                }

                button {
                    class: "icon-btn",
                    title: "Полноэкранный плеер",
                    disabled: !has_current,
                    onclick: move |_| {
                        let cur = *ctx.fullscreen_open.peek();
                        ctx.fullscreen_open.set(!cur);
                    },
                    IconExpand {}
                }

                div { class: "volume-wrap",
                    button {
                        class: "icon-btn",
                        title: if muted { "Включить звук" } else { "Выключить звук" },
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleMute),
                        IconVolume { muted }
                    }
                    input {
                        r#type: "range",
                        class: "range-slider",
                        min: "0",
                        max: "100",
                        value: "{volume_pct}",
                        oninput: move |evt| {
                            if let Ok(v) = evt.value().parse::<f32>() {
                                ctx.dispatch(UiCommand::SetVolume(v / 100.0));
                            }
                        },
                    }
                }
            }
        }
    }
}
