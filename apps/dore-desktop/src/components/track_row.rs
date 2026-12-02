//! `TrackRow` and high-performance `VirtualizedTrackList` (fixed 56px row windowing for 1000+ tracks).

use std::sync::Arc;

use dioxus::prelude::*;
use dore_core::{PlaybackStatus, UiCommand};
use dore_domain::{ProviderKind, TrackAvailability, UnifiedTrack};

use crate::components::icons::{
    IconArrowDown, IconArrowUp, IconCheck, IconDownload, IconHeart, IconMusic, IconPause,
    IconPlay, IconPlus, IconQueue, IconTrash,
};
use crate::state::{UiContext, format_duration_ms};

/// O(1)-cloneable shared track list passed as `TrackRow` context queue so scrolling 1,000–5,000
/// rows never clones the full `Vec<UnifiedTrack>` per row.
#[derive(Clone)]
pub struct SharedTrackQueue(pub Arc<Vec<UnifiedTrack>>);

impl SharedTrackQueue {
    /// Wraps a `Vec<UnifiedTrack>` in a shared `Arc`.
    #[must_use]
    pub fn from_vec(tracks: Vec<UnifiedTrack>) -> Self {
        Self(Arc::new(tracks))
    }
}

impl PartialEq for SharedTrackQueue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Fixed row height in pixels used by [`VirtualizedTrackList`] math.
pub const TRACK_ROW_HEIGHT_PX: f64 = 56.0;
const VIRTUAL_OVERSCAN_ROWS: usize = 6;
const DEFAULT_VIEWPORT_HEIGHT_PX: f64 = 520.0;

/// Optional playlist-editing callbacks for [`TrackRow`] and [`VirtualizedTrackList`].
#[derive(Clone, PartialEq)]
pub struct TrackRowEditActions {
    /// Playlist ID being edited.
    pub playlist_id: String,
    /// Allow moving tracks up/down (true for local hybrid playlists).
    pub allow_reorder: bool,
    /// Allow removing tracks from this playlist.
    pub allow_remove: bool,
}

#[component]
pub fn TrackRow(
    index: usize,
    track: UnifiedTrack,
    context_queue: SharedTrackQueue,
    #[props(default)] alternate_providers: Vec<ProviderKind>,
    #[props(default)] edit: Option<TrackRowEditActions>,
    #[props(default = 0)] total_count: usize,
    #[props(default = false)] allow_remove_local: bool,
) -> Element {
    let mut ctx = use_context::<UiContext>();
    let app = ctx.app.read();
    let is_current = app
        .current_track
        .as_ref()
        .is_some_and(|cur| cur.uri == track.uri);
    let is_playing = is_current && app.playback == PlaybackStatus::Playing;
    let is_liked = app.library.liked_uris.contains(&track.uri);
    let is_offline = app.library.offline_uris.contains(&track.uri);
    let dl_pct = app.library.downloading_uris.get(&track.uri).copied();
    drop(app);

    let unavailable_reason = match track.availability {
        TrackAvailability::Available => None,
        TrackAvailability::Unavailable(reason) => Some(reason),
    };

    let row_class = match (is_current, unavailable_reason.is_some()) {
        (true, _) => "track-row playing",
        (false, true) => "track-row unavailable",
        (false, false) => "track-row",
    };

    let play_track = {
        let t = track.clone();
        let queue = context_queue.clone();
        move |_| {
            if is_current {
                ctx.dispatch(UiCommand::TogglePlayPause);
            } else {
                ctx.dispatch(UiCommand::PlayTrack {
                    track: t.clone(),
                    context_queue: (*queue.0).clone(),
                    start_index: Some(index),
                });
            }
        }
    };

    rsx! {
        div { class: "{row_class}",
            button {
                class: "track-index",
                title: if is_playing { "Пауза" } else { "Воспроизвести" },
                onclick: play_track.clone(),
                if is_playing {
                    span { style: "color: var(--accent); display: inline-flex;", IconPause { size: 14 } }
                } else if is_current {
                    span { style: "color: var(--accent); display: inline-flex;", IconPlay { size: 14 } }
                } else {
                    "{index + 1}"
                }
            }

            div {
                class: "track-main",
                onclick: play_track,
                div { class: "track-thumb",
                    if let Some(art) = &track.artwork_url {
                        img { src: "{art}", alt: "" }
                    } else {
                        IconMusic { size: 17 }
                    }
                }
                div { class: "track-text",
                    div { class: "track-title-line",
                        span { class: "track-title", "{track.title}" }
                        if track.explicit {
                            span { class: "badge badge-explicit", "E" }
                        }
                    }
                    span { class: "track-artist", "{track.artists_display()}" }
                }
            }

            div { class: "track-badges",
                match track.provider() {
                    ProviderKind::Yandex => rsx! { span { class: "badge badge-yandex", "ЯМ" } },
                    ProviderKind::SoundCloud => rsx! { span { class: "badge badge-soundcloud", "SC" } },
                    ProviderKind::Local => rsx! { span { class: "badge badge-local", "ЛОК" } },
                }
                for alt in &alternate_providers {
                    match alt {
                        ProviderKind::Yandex => rsx! {
                            span {
                                key: "alt-{alt}",
                                class: "badge badge-yandex",
                                style: "opacity: 0.65;",
                                title: "Также найден в Яндекс Музыке",
                                "+ЯМ"
                            }
                        },
                        ProviderKind::SoundCloud => rsx! {
                            span {
                                key: "alt-{alt}",
                                class: "badge badge-soundcloud",
                                style: "opacity: 0.65;",
                                title: "Также найден в SoundCloud",
                                "+SC"
                            }
                        },
                        ProviderKind::Local => rsx! {
                            span {
                                key: "alt-{alt}",
                                class: "badge badge-local",
                                style: "opacity: 0.65;",
                                "+ЛОК"
                            }
                        },
                    }
                }
                if let Some(reason) = unavailable_reason {
                    span {
                        class: "badge badge-danger",
                        title: "{reason}",
                        "{reason}"
                    }
                }
            }

            span { class: "track-duration", "{format_duration_ms(track.duration_ms)}" }

            div { class: "track-actions",
                button {
                    class: if is_liked { "icon-btn liked" } else { "icon-btn" },
                    style: "width: 30px; height: 30px;",
                    title: if is_liked { "Убрать лайк" } else { "Мне нравится" },
                    onclick: {
                        let t = track.clone();
                        move |e| {
                            e.stop_propagation();
                            ctx.dispatch(UiCommand::ToggleLike(t.clone()));
                        }
                    },
                    IconHeart { size: 15, filled: is_liked }
                }

                if let Some(pct) = dl_pct {
                    span { class: "offline-progress-pill", "{pct}%" }
                } else if is_offline {
                    button {
                        class: "icon-btn offline-btn downloaded",
                        style: "width: 30px; height: 30px;",
                        title: "Скачан офлайн — нажмите, чтобы удалить",
                        onclick: {
                            let uri = track.uri.clone();
                            move |e| {
                                e.stop_propagation();
                                ctx.dispatch(UiCommand::RemoveOfflineTrack(uri.clone()));
                            }
                        },
                        IconCheck { size: 14 }
                    }
                } else if track.provider() != ProviderKind::Local
                    && track.availability.is_full_track()
                {
                    button {
                        class: "icon-btn offline-btn",
                        style: "width: 30px; height: 30px;",
                        title: "Скачать для офлайн-прослушивания",
                        onclick: {
                            let t = track.clone();
                            move |e| {
                                e.stop_propagation();
                                ctx.dispatch(UiCommand::DownloadTrackOffline(t.clone()));
                            }
                        },
                        IconDownload { size: 14 }
                    }
                }

                button {
                    class: "icon-btn",
                    style: "width: 30px; height: 30px;",
                    title: "Добавить в плейлист",
                    onclick: {
                        let t = track.clone();
                        move |e| {
                            e.stop_propagation();
                            ctx.add_to_playlist_track.set(Some(t.clone()));
                        }
                    },
                    IconPlus { size: 14 }
                }

                button {
                    class: "icon-btn",
                    style: "width: 30px; height: 30px;",
                    title: "В конец очереди",
                    onclick: {
                        let t = track.clone();
                        move |e| {
                            e.stop_propagation();
                            ctx.dispatch(UiCommand::AddToQueueEnd(t.clone()));
                        }
                    },
                    IconQueue { size: 14 }
                }

                if let Some(ref edit_cfg) = edit {
                    if edit_cfg.allow_reorder {
                        button {
                            class: "icon-btn",
                            style: "width: 26px; height: 26px;",
                            title: "Переместить выше",
                            disabled: index == 0,
                            onclick: {
                                let pid = edit_cfg.playlist_id.clone();
                                move |e| {
                                    e.stop_propagation();
                                    if index > 0 {
                                        ctx.dispatch(UiCommand::ReorderPlaylistTrack {
                                            playlist_id: pid.clone(),
                                            from: index,
                                            to: index - 1,
                                        });
                                    }
                                }
                            },
                            IconArrowUp { size: 13 }
                        }
                        button {
                            class: "icon-btn",
                            style: "width: 26px; height: 26px;",
                            title: "Переместить ниже",
                            disabled: index + 1 >= total_count,
                            onclick: {
                                let pid = edit_cfg.playlist_id.clone();
                                move |e| {
                                    e.stop_propagation();
                                    if index + 1 < total_count {
                                        ctx.dispatch(UiCommand::ReorderPlaylistTrack {
                                            playlist_id: pid.clone(),
                                            from: index,
                                            to: index + 1,
                                        });
                                    }
                                }
                            },
                            IconArrowDown { size: 13 }
                        }
                    }
                    if edit_cfg.allow_remove {
                        button {
                            class: "icon-btn",
                            style: "width: 28px; height: 28px; color: #fca5a5;",
                            title: "Удалить из плейлиста",
                            onclick: {
                                let pid = edit_cfg.playlist_id.clone();
                                move |e| {
                                    e.stop_propagation();
                                    ctx.dispatch(UiCommand::RemoveTrackFromPlaylist {
                                        playlist_id: pid.clone(),
                                        index,
                                    });
                                }
                            },
                            IconTrash { size: 13 }
                        }
                    }
                }
                if allow_remove_local && track.provider() == ProviderKind::Local {
                    button {
                        class: "icon-btn",
                        style: "width: 28px; height: 28px; color: #fca5a5;",
                        title: "Убрать локальный трек из библиотеки",
                        onclick: {
                            let uri = track.uri.clone();
                            move |e| {
                                e.stop_propagation();
                                ctx.dispatch(UiCommand::RemoveLocalTrack(uri.clone()));
                            }
                        },
                        IconTrash { size: 13 }
                    }
                }
            }
        }
    }
}

/// Computes the inclusive-exclusive visible row slice `[start, end)` for a virtualized track list.
#[must_use]
pub fn compute_virtual_window(
    total_rows: usize,
    scroll_top_px: f64,
    viewport_height_px: f64,
) -> (usize, usize) {
    if total_rows == 0 {
        return (0, 0);
    }
    let first_visible = (scroll_top_px.max(0.0) / TRACK_ROW_HEIGHT_PX).floor() as usize;
    let visible_count =
        (viewport_height_px.max(TRACK_ROW_HEIGHT_PX) / TRACK_ROW_HEIGHT_PX).ceil() as usize + 1;
    let start = first_visible.saturating_sub(VIRTUAL_OVERSCAN_ROWS).min(total_rows);
    let end = (first_visible + visible_count + VIRTUAL_OVERSCAN_ROWS).min(total_rows);
    (start, end)
}

/// Virtualized track list that renders only visible rows + overscan spacers,
/// keeping DOM node count tiny (~20–30 rows) even for 1,000–5,000+ tracks.
#[component]
pub fn VirtualizedTrackList(
    tracks: Vec<UnifiedTrack>,
    #[props(default = 520.0)] viewport_height_px: f64,
    #[props(default)] edit: Option<TrackRowEditActions>,
    #[props(default = false)] allow_remove_local: bool,
) -> Element {
    let mut scroll_top = use_signal(|| 0.0_f64);
    let mut measured_height = use_signal(|| viewport_height_px);
    let total = tracks.len();
    let shared_queue = SharedTrackQueue::from_vec(tracks);

    // Small lists (< 60 rows) render directly without an inner scroll box for natural page scrolling.
    if total < 60 {
        return rsx! {
            div { style: "display: flex; flex-direction: column; gap: 2px;",
                for (idx, track) in shared_queue.0.iter().enumerate() {
                    TrackRow {
                        key: "{track.uri}-{idx}",
                        index: idx,
                        track: track.clone(),
                        context_queue: shared_queue.clone(),
                        edit: edit.clone(),
                        total_count: total,
                        allow_remove_local,
                    }
                }
            }
        };
    }

    let current_height = *measured_height.read();
    let eff_height = if current_height > 120.0 {
        current_height
    } else {
        DEFAULT_VIEWPORT_HEIGHT_PX
    };
    let (start, end) = compute_virtual_window(total, *scroll_top.read(), eff_height);
    let top_spacer = start as f64 * TRACK_ROW_HEIGHT_PX;
    let bottom_spacer = total.saturating_sub(end) as f64 * TRACK_ROW_HEIGHT_PX;
    let rendered_count = end.saturating_sub(start);

    let visible_slice: Vec<(usize, UnifiedTrack)> = shared_queue
        .0
        .iter()
        .enumerate()
        .skip(start)
        .take(rendered_count)
        .map(|(i, t)| (i, t.clone()))
        .collect();

    rsx! {
        div { class: "virtual-list-shell",
            div {
                style: "display: flex; align-items: center; justify-content: space-between; font-size: 11.5px; color: var(--ink-muted); padding: 0 4px;",
                span { class: "tabular-nums", "Всего треков: {total}" }
                span { class: "tabular-nums", "Виртуализация активна · в DOM {rendered_count} из {total} строк" }
            }

            div {
                class: "virtual-scroll-viewport",
                onmounted: move |evt| {
                    spawn(async move {
                        if let Ok(rect) = evt.data().get_client_rect().await {
                            let h = rect.size.height;
                            if h > 120.0 && (h - *measured_height.peek()).abs() >= 4.0 {
                                measured_height.set(h);
                            }
                        }
                    });
                },
                onresize: move |evt| {
                    if let Ok(size) = evt.data().get_border_box_size() {
                        let h = size.height;
                        if h > 120.0 && (h - *measured_height.peek()).abs() >= 4.0 {
                            measured_height.set(h);
                        }
                    }
                },
                onscroll: move |evt| {
                    let y = evt.data().scroll_top();
                    if (y - *scroll_top.peek()).abs() >= 14.0 {
                        scroll_top.set(y);
                    }
                },
                div { style: "height: {top_spacer}px;" }
                for (idx, track) in visible_slice {
                    TrackRow {
                        key: "{track.uri}-{idx}",
                        index: idx,
                        track,
                        context_queue: shared_queue.clone(),
                        edit: edit.clone(),
                        total_count: total,
                        allow_remove_local,
                    }
                }
                div { style: "height: {bottom_spacer}px;" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_window_caps_dom_rows_for_large_playlists() {
        let (start, end) = compute_virtual_window(1_200, 0.0, 520.0);
        assert_eq!(start, 0);
        assert!(end <= 24, "should only render visible rows + overscan, got {end}");

        let (mid_start, mid_end) = compute_virtual_window(1_200, 28_000.0, 520.0);
        assert!(mid_start >= 490);
        assert!(mid_end - mid_start <= 30);
    }

    #[test]
    fn virtual_window_expands_for_fullscreen_viewports() {
        let (start, end) = compute_virtual_window(1_200, 0.0, 1_080.0);
        assert_eq!(start, 0);
        assert!(
            end >= 20,
            "fullscreen viewport must render enough rows to fill 1080px, got {end}"
        );
        assert!(
            end <= 40,
            "fullscreen viewport must remain virtualized, got {end}"
        );
    }
}
