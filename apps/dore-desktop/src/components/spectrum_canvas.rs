//! High-frequency (60 Hz) audio spectrum renderer using a single `<canvas>` and one CSS variable.
//!
//! Subscribes **only** inside `use_effect` to the isolated `ctx.spectrum` signal so no VDOM nodes
//! ever re-render on 60 Hz telemetry frames. Registers a lightweight JS renderer once on mount
//! (caching canvas gradients and coalescing paints via `requestAnimationFrame`), sends compact
//! quantized arrays only while audio is active, and issues zero IPC calls when paused/idle.

use std::fmt::Write as _;

use dioxus::prelude::*;

use crate::state::UiContext;

const SPECTRUM_RUNTIME_JS: &str = r#"
(function() {
    if (window.__doreSp) return;
    let pending = null;
    let rafId = 0;
    const gradCache = new WeakMap();

    function getGradient(ctx, canvas) {
        let entry = gradCache.get(canvas);
        if (!entry || entry.h !== canvas.height) {
            const h = canvas.height;
            const g = ctx.createLinearGradient(0, h, 0, 0);
            g.addColorStop(0, 'rgba(255, 107, 74, 0.85)');
            g.addColorStop(0.55, 'rgba(255, 207, 77, 0.92)');
            g.addColorStop(1, 'rgba(125, 211, 252, 0.96)');
            entry = { h, g };
            gradCache.set(canvas, entry);
        }
        return entry.g;
    }

    function paint() {
        rafId = 0;
        if (!pending) return;
        const { bass, bins } = pending;
        pending = null;
        document.documentElement.style.setProperty('--bass-energy', (bass / 1000).toFixed(3));
        const canvases = document.querySelectorAll('canvas[data-dore-spectrum]');
        for (const canvas of canvases) {
            const ctx = canvas.getContext('2d');
            if (!ctx) continue;
            const w = canvas.width;
            const h = canvas.height;
            ctx.clearRect(0, 0, w, h);
            const count = bins.length;
            if (!count) continue;
            const isMini = canvas.dataset.doreSpectrum === 'mini';
            const gap = isMini ? 1.5 : 4;
            const padX = isMini ? 2 : 12;
            const usableW = Math.max(10, w - padX * 2);
            const barW = Math.max(1.5, (usableW - gap * (count - 1)) / count);
            ctx.fillStyle = getGradient(ctx, canvas);
            for (let i = 0; i < count; i++) {
                const v = Math.max(0.05, Math.min(1, (bins[i] || 0) / 100));
                const barH = Math.max(3, v * (h - 6));
                const x = padX + i * (barW + gap);
                const y = h - barH - 2;
                const r = Math.min(barW * 0.5, 4);
                ctx.beginPath();
                ctx.roundRect(x, y, barW, barH, [r, r, 1, 1]);
                ctx.fill();
            }
        }
    }

    window.__doreSp = function(bass, bins) {
        pending = { bass, bins };
        if (!rafId) {
            rafId = requestAnimationFrame(paint);
        }
    };
})();
"#;

/// Visual preset for [`SpectrumCanvas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpectrumSize {
    /// Compact visualizer inside `PlayerBar`.
    Mini,
    /// Wide studio-grade 32-band visualizer inside `FullscreenPlayer`.
    Full,
}

/// Invisible driver mounted once at the root that pushes `--bass-energy` to `:root`
/// and feeds all mounted `<canvas data-dore-spectrum>` elements in a single compact JS call per frame.
#[component]
pub fn SpectrumTelemetryDriver() -> Element {
    let ctx = use_context::<UiContext>();
    let mut initialized = use_signal(|| false);
    let mut last_was_idle = use_signal(|| false);

    use_effect(move || {
        if !*initialized.peek() {
            initialized.set(true);
            let _ = document::eval(SPECTRUM_RUNTIME_JS);
        }

        // Reading `ctx.spectrum` inside `use_effect` subscribes only this effect to 60 Hz updates
        // without re-rendering any Dioxus components.
        let spectrum = *ctx.spectrum.read();
        if !spectrum.is_active {
            if *last_was_idle.peek() {
                // Zero WebView2 IPC when paused, idle, or minimized!
                return;
            }
            last_was_idle.set(true);
            let _ = document::eval("window.__doreSp&&window.__doreSp(0,[])");
            return;
        }

        last_was_idle.set(false);
        let bass_q = (spectrum.bass_energy.clamp(0.0, 1.0) * 1000.0).round() as u32;
        let mut call = String::with_capacity(148);
        let _ = write!(&mut call, "window.__doreSp&&window.__doreSp({bass_q},[");
        for (i, &bin) in spectrum.bins.iter().enumerate() {
            if i > 0 {
                call.push(',');
            }
            let q = (bin.clamp(0.0, 1.0) * 100.0).round() as u8;
            let _ = write!(&mut call, "{q}");
        }
        call.push_str("])");
        let _ = document::eval(&call);
    });

    rsx! {}
}

/// Single `<canvas>` element updated out-of-band by [`SpectrumTelemetryDriver`] without DOM thrashing.
#[component]
pub fn SpectrumCanvas(size: SpectrumSize) -> Element {
    match size {
        SpectrumSize::Mini => rsx! {
            canvas {
                class: "spectrum-mini-canvas",
                width: "144",
                height: "56",
                "data-dore-spectrum": "mini",
                aria_label: "Спектр аудио",
            }
        },
        SpectrumSize::Full => rsx! {
            canvas {
                class: "spectrum-full-canvas",
                width: "640",
                height: "200",
                "data-dore-spectrum": "full",
                aria_label: "32-полосный спектр аудио",
            }
        },
    }
}
