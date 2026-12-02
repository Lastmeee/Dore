//! Floating mini-player, fullscreen player with blurred backdrop & beat-pulsing artwork,
//! queue sub-sheet, and 10-band equalizer panel.

use std::time::Duration;

use dioxus::prelude::*;
use dore_core::{
    EQ_BAND_LABELS, EQUALIZER_PRESETS, EqualizerSettings, PlaybackStatus, QueueMode, RepeatMode,
    UiCommand,
};

use crate::components::icons::{
    IconChevronDown, IconClose, IconDownload, IconEqualizer, IconHeart, IconMoreVertical,
    IconNext, IconPause, IconPlay, IconPlus, IconPrev, IconQueue, IconRepeat, IconShuffle,
    IconThumbsDown, IconTrash,
};
use crate::state::{MobileCtx, PlayerSubSheet, format_duration_ms};

fn format_db(db: f32) -> String {
    if db.abs() < 0.05 {
        "0.0".to_owned()
    } else if db > 0.0 {
        format!("+{db:.1}")
    } else {
        format!("{db:.1}")
    }
}

/// Isolated 10 Hz progress line on the top edge of `MobileMiniPlayer`.
#[component]
fn MiniProgressBar() -> Element {
    let ctx = use_context::<MobileCtx>();
    let prog = *ctx.progress.read();
    let dur = prog.duration_ms.max(1);
    let pct = ((prog.position_ms.min(dur) as f64 / dur as f64) * 100.0).clamp(0.0, 100.0);

    rsx! {
        div { class: "m-mini-progress-track",
            div { class: "m-mini-progress-fill", style: "width: {pct:.2}%;" }
        }
    }
}

/// Floating Liquid Glass mini-player positioned directly above the 3-tab bottom bar.
#[component]
pub fn MobileMiniPlayer() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    let app = ctx.app.read();
    let Some(track) = app.current_track.clone() else {
        return rsx! {};
    };
    let playing = app.playback == PlaybackStatus::Playing;
    let is_liked = app.library.liked_uris.contains(&track.uri);
    drop(app);

    let track_like = track.clone();

    rsx! {
        div {
            class: "m-mini-player",
            onclick: move |_| ctx.open_player(None),
            MiniProgressBar {}
            div { class: "m-mini-row",
                if let Some(art) = &track.artwork_url {
                    img { class: "m-track-art", src: "{art}", alt: "{track.title}" }
                } else {
                    div { class: "m-track-art m-art-fallback" }
                }
                div { class: "m-track-meta",
                    div { class: "m-track-title", "{track.title}" }
                    div { class: "m-track-sub", "{track.artists_display()}" }
                }
                button {
                    class: if is_liked { "m-icon-btn m-accent-ink" } else { "m-icon-btn" },
                    aria_label: "Нравится",
                    onclick: move |e| {
                        e.stop_propagation();
                        ctx.dispatch(UiCommand::ToggleLike(track_like.clone()));
                    },
                    IconHeart { size: 18, filled: is_liked }
                }
                button {
                    class: "m-mini-play-btn",
                    aria_label: if playing { "Пауза" } else { "Играть" },
                    onclick: move |e| {
                        e.stop_propagation();
                        ctx.dispatch(UiCommand::TogglePlayPause);
                    },
                    if playing {
                        IconPause { size: 18 }
                    } else {
                        IconPlay { size: 18 }
                    }
                }
            }
        }
    }
}

/// Isolated 10 Hz seek bar inside `MobileFullscreenSheet`.
#[component]
fn MobileIsolatedSeekBar() -> Element {
    let ctx = use_context::<MobileCtx>();
    let prog = *ctx.progress.read();
    let dur = prog.duration_ms.max(1);
    let pos = prog.position_ms.min(dur);

    rsx! {
        div { class: "m-seek-wrap",
            input {
                r#type: "range",
                class: "m-seek",
                min: "0",
                max: "{dur}",
                value: "{pos}",
                onchange: move |e| {
                    if let Ok(ms) = e.value().parse::<u64>() {
                        ctx.dispatch(UiCommand::Seek(Duration::from_millis(ms)));
                    }
                },
            }
            div { class: "m-seek-times tabular-nums",
                span { "{format_duration_ms(pos)}" }
                span { "{format_duration_ms(prog.duration_ms)}" }
            }
        }
    }
}

/// Fullscreen player sheet (Screen 5):
/// - Blurs the entire app background behind it (`.m-app-stage.blurred` + `.m-sheet-backdrop`)
/// - Pulses the album cover art to the beat via `--bass-energy` (`.m-sheet-art-frame`)
#[component]
pub fn MobileFullscreenSheet() -> Element {
    let mut ctx = use_context::<MobileCtx>();
    if !*ctx.player_open.read() {
        return rsx! {};
    }

    let app = ctx.app.read();
    let Some(track) = app.current_track.clone() else {
        return rsx! {};
    };
    let playing = app.playback == PlaybackStatus::Playing;
    let is_liked = app.library.liked_uris.contains(&track.uri);
    let is_offline = app.library.offline_uris.contains(&track.uri);
    let shuffle = app.shuffle;
    let repeat_mode = app.repeat_mode;
    let is_wave = app.queue.mode == QueueMode::MyWave;
    let codec_label = app.active_codec_label.clone();
    let queue_items = app.queue.items.clone();
    let queue_idx = app.queue.current_index;
    drop(app);

    let sub_sheet = *ctx.player_sub_sheet.read();
    let track_like = track.clone();
    let track_off = track.clone();
    let track_pl = track.clone();
    let track_next = track.clone();

    rsx! {
        div { class: "m-sheet",
            // Blurred full-bleed cover backdrop behind the sheet controls
            if let Some(art) = &track.artwork_url {
                div {
                    class: "m-sheet-backdrop-img",
                    style: "background-image: url('{art}');",
                    aria_hidden: "true",
                }
            }
            div { class: "m-sheet-backdrop-scrim", aria_hidden: "true" }

            // Top header bar
            div { class: "m-sheet-top",
                button {
                    class: "m-glass-circle-btn",
                    aria_label: "Свернуть плеер",
                    onclick: move |_| {
                        ctx.player_sub_sheet.set(None);
                        ctx.player_open.set(false);
                    },
                    IconChevronDown { size: 20 }
                }
                div { class: "m-sheet-context",
                    span { class: "m-sheet-context-eyebrow",
                        if is_wave { "Моя волна" } else { "Сейчас играет" }
                    }
                    if let Some(codec) = &codec_label {
                        span { class: "m-sheet-context-sub", "{codec}" }
                    }
                }
                button {
                    class: "m-glass-circle-btn",
                    aria_label: "Действия с треком",
                    onclick: move |_| ctx.player_sub_sheet.set(Some(PlayerSubSheet::TrackActions)),
                    IconMoreVertical { size: 18 }
                }
            }

            // Beat-pulsing cover art stage
            div { class: "m-sheet-art-stage",
                div { class: if playing { "m-sheet-art-halo playing" } else { "m-sheet-art-halo" } }
                div { class: if playing { "m-sheet-art-frame playing" } else { "m-sheet-art-frame" },
                    if let Some(art) = &track.artwork_url {
                        img {
                            class: "m-sheet-art-img",
                            src: "{art}",
                            alt: "{track.title}",
                        }
                    } else {
                        div { class: "m-sheet-art-img m-art-fallback" }
                    }
                }
            }

            // Metadata, seekbar, transport & bottom sub-sheet buttons
            div { class: "m-sheet-controls",
                div { class: "m-sheet-meta-row",
                    div { class: "m-track-meta",
                        h2 { class: "m-sheet-title", "{track.title}" }
                        p { class: "m-sheet-artist", "{track.artists_display()}" }
                    }
                    div { class: "m-sheet-react-btns",
                        if is_wave {
                            button {
                                class: "m-glass-circle-btn",
                                title: "Не нравится",
                                onclick: move |_| ctx.dispatch(UiCommand::WaveDislikeCurrent),
                                IconThumbsDown { size: 18 }
                            }
                        }
                        button {
                            class: if is_liked { "m-glass-circle-btn m-accent-ink" } else { "m-glass-circle-btn" },
                            title: if is_liked { "Убрать из избранного" } else { "Нравится" },
                            onclick: move |_| ctx.dispatch(UiCommand::ToggleLike(track_like.clone())),
                            IconHeart { size: 18, filled: is_liked }
                        }
                    }
                }

                MobileIsolatedSeekBar {}

                div { class: "m-transport-row",
                    button {
                        class: if shuffle { "m-transport-btn active" } else { "m-transport-btn" },
                        aria_label: "Перемешать",
                        onclick: move |_| ctx.dispatch(UiCommand::ToggleShuffle),
                        IconShuffle { size: 19 }
                    }
                    button {
                        class: "m-transport-btn",
                        aria_label: "Предыдущий трек",
                        onclick: move |_| ctx.dispatch(UiCommand::PreviousTrack),
                        IconPrev { size: 24 }
                    }
                    button {
                        class: "m-transport-play-btn",
                        aria_label: if playing { "Пауза" } else { "Играть" },
                        onclick: move |_| ctx.dispatch(UiCommand::TogglePlayPause),
                        if playing {
                            IconPause { size: 24 }
                        } else {
                            IconPlay { size: 24 }
                        }
                    }
                    button {
                        class: "m-transport-btn",
                        aria_label: "Следующий трек",
                        onclick: move |_| ctx.dispatch(UiCommand::NextTrack),
                        IconNext { size: 24 }
                    }
                    button {
                        class: if repeat_mode != RepeatMode::Off { "m-transport-btn active" } else { "m-transport-btn" },
                        aria_label: "Повтор",
                        onclick: move |_| ctx.dispatch(UiCommand::SetRepeatMode(repeat_mode.next())),
                        IconRepeat { size: 19, one: repeat_mode == RepeatMode::One }
                    }
                }

                div { class: "m-sheet-bottom-tabs",
                    button {
                        class: if sub_sheet == Some(PlayerSubSheet::Queue) { "m-sub-pill active" } else { "m-sub-pill" },
                        onclick: move |_| ctx.player_sub_sheet.set(Some(PlayerSubSheet::Queue)),
                        IconQueue { size: 16 }
                        span { "Очередь ({queue_items.len()})" }
                    }
                    button {
                        class: if sub_sheet == Some(PlayerSubSheet::Equalizer) { "m-sub-pill active" } else { "m-sub-pill" },
                        onclick: move |_| ctx.player_sub_sheet.set(Some(PlayerSubSheet::Equalizer)),
                        IconEqualizer { size: 16 }
                        span { "EQ" }
                    }
                    button {
                        class: if is_offline { "m-sub-pill active" } else { "m-sub-pill" },
                        onclick: move |_| ctx.player_sub_sheet.set(Some(PlayerSubSheet::TrackActions)),
                        IconDownload { size: 16 }
                        span { if is_offline { "Оффлайн" } else { "Действия" } }
                    }
                }
            }

            // Optional inner sub-sheet overlay (Queue / 10-band EQ / Track Actions)
            if let Some(kind) = sub_sheet {
                div {
                    class: "m-modal-backdrop",
                    onclick: move |_| ctx.player_sub_sheet.set(None),
                    div {
                        class: "m-bottom-sheet",
                        onclick: move |e| e.stop_propagation(),
                        div { class: "m-sheet-handle" }
                        div { class: "m-sheet-subhead",
                            span { class: "m-sheet-subhead-title",
                                match kind {
                                    PlayerSubSheet::Queue => "Очередь воспроизведения",
                                    PlayerSubSheet::Equalizer => "10-полосный эквалайзер",
                                    PlayerSubSheet::TrackActions => "Действия с треком",
                                }
                            }
                            div { style: "display: flex; align-items: center; gap: 8px;",
                                if kind == PlayerSubSheet::Queue && !queue_items.is_empty() {
                                    button {
                                        class: "m-btn-sm",
                                        onclick: move |_| ctx.dispatch(UiCommand::ClearQueue),
                                        "Очистить"
                                    }
                                }
                                button {
                                    class: "m-text-accent-btn",
                                    onclick: move |_| ctx.player_sub_sheet.set(None),
                                    "Готово"
                                }
                            }
                        }

                        match kind {
                            PlayerSubSheet::Queue => rsx! {
                                if queue_items.is_empty() {
                                    p { class: "m-muted-note", "Очередь пуста." }
                                } else {
                                    div { class: "m-scroll-sheet",
                                        for (idx, item) in queue_items.into_iter().enumerate() {
                                            {
                                                let active = queue_idx == Some(idx);
                                                rsx! {
                                                    div {
                                                        key: "{item.uri}-{idx}",
                                                        class: if active { "m-track-row active" } else { "m-track-row" },
                                                        onclick: move |_| ctx.dispatch(UiCommand::PlayQueueIndex(idx)),
                                                        if let Some(art) = &item.artwork_url {
                                                            img { class: "m-track-art", src: "{art}", alt: "{item.title}" }
                                                        } else {
                                                            div { class: "m-track-art m-art-fallback" }
                                                        }
                                                        div { class: "m-track-meta",
                                                            div { class: if active { "m-track-title active" } else { "m-track-title" }, "{item.title}" }
                                                            div { class: "m-track-sub", "{item.artists_display()}" }
                                                        }
                                                        button {
                                                            class: "m-icon-btn",
                                                            aria_label: "Убрать из очереди",
                                                            onclick: move |e| {
                                                                e.stop_propagation();
                                                                ctx.dispatch(UiCommand::RemoveFromQueue(idx));
                                                            },
                                                            IconClose { size: 15 }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            },
                            PlayerSubSheet::Equalizer => rsx! {
                                MobileEqualizerPanel {}
                            },
                            PlayerSubSheet::TrackActions => rsx! {
                                div { class: "m-sheet-actions-list",
                                    button {
                                        class: "m-sheet-action-item",
                                        onclick: move |_| {
                                            if is_offline {
                                                ctx.dispatch(UiCommand::RemoveOfflineTrack(track_off.uri.clone()));
                                            } else {
                                                ctx.dispatch(UiCommand::DownloadTrackOffline(track_off.clone()));
                                            }
                                            ctx.player_sub_sheet.set(None);
                                        },
                                        if is_offline {
                                            IconTrash { size: 18 }
                                            span { "Удалить из оффлайна" }
                                        } else {
                                            IconDownload { size: 18 }
                                            span { "Скачать оффлайн" }
                                        }
                                    }
                                    button {
                                        class: "m-sheet-action-item",
                                        onclick: move |_| {
                                            ctx.player_sub_sheet.set(None);
                                            ctx.add_to_playlist_track.set(Some(track_pl.clone()));
                                        },
                                        IconPlus { size: 18 }
                                        span { "Добавить в плейлист" }
                                    }
                                    button {
                                        class: "m-sheet-action-item",
                                        onclick: move |_| {
                                            ctx.dispatch(UiCommand::AddToQueueNext(track_next.clone()));
                                            ctx.player_sub_sheet.set(None);
                                        },
                                        IconQueue { size: 18 }
                                        span { "Играть следующим" }
                                    }
                                }
                            },
                        }
                    }
                }
            }
        }
    }
}

/// 10-band graphic equalizer panel with presets and preamp slider.
#[component]
pub fn MobileEqualizerPanel() -> Element {
    let ctx = use_context::<MobileCtx>();
    let settings = ctx.app.read().settings.clone();
    let eq = settings.equalizer.clone();

    let save_eq = {
        let base = settings.clone();
        move |next_eq: EqualizerSettings| {
            let mut next = base.clone();
            next.equalizer = next_eq;
            ctx.dispatch(UiCommand::UpdateSettings(next));
        }
    };

    rsx! {
        div { class: if eq.enabled { "m-eq-panel" } else { "m-eq-panel disabled" },
            div { class: "m-eq-top",
                button {
                    class: if eq.enabled { "m-toggle on" } else { "m-toggle" },
                    onclick: {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        move |_| {
                            next_eq.enabled = !next_eq.enabled;
                            save(next_eq.clone());
                        }
                    },
                    span { class: "m-toggle-knob" }
                }
                span { style: "font-size: 13px; font-weight: 600; flex: 1;",
                    if eq.enabled { "Эквалайзер включён" } else { "Эквалайзер выключен" }
                }
                button {
                    class: "m-btn-sm",
                    onclick: {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        move |_| {
                            next_eq.apply_preset("flat");
                            save(next_eq.clone());
                        }
                    },
                    "Сброс"
                }
            }

            div { class: "m-chips-row",
                for preset in EQUALIZER_PRESETS.iter() {
                    {
                        let active = eq.preset == preset.id;
                        let preset_id = preset.id;
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        rsx! {
                            button {
                                key: "{preset.id}",
                                class: if active { "m-chip active" } else { "m-chip" },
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

            div { class: "m-eq-preamp",
                span { class: "m-eq-preamp-lbl", "Preamp" }
                input {
                    r#type: "range",
                    class: "m-seek",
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
                span { class: "m-eq-preamp-val tabular-nums", "{format_db(eq.preamp_db)}" }
            }

            div { class: "m-eq-grid",
                for (idx, (&label, &gain_db)) in EQ_BAND_LABELS.iter().zip(eq.bands_db.iter()).enumerate() {
                    {
                        let mut next_eq = eq.clone();
                        let save = save_eq.clone();
                        rsx! {
                            div { key: "{label}", class: "m-eq-band",
                                span { class: "m-eq-db tabular-nums", "{format_db(gain_db)}" }
                                input {
                                    r#type: "range",
                                    class: "m-eq-slider",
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
                                span { class: "m-eq-hz", "{label}" }
                            }
                        }
                    }
                }
            }
        }
    }
}
