//! Dynamic `AmbientBackground` that extracts dominant colors from the active track's cover artwork
//! (color-thief style offscreen canvas quantization) and smoothly updates `--ambient-r/g/b` over `1.2s`.

use dioxus::prelude::*;

use crate::state::{UiContext, fallback_ambient_rgb};

#[component]
pub fn AmbientBackground() -> Element {
    let ctx = use_context::<UiContext>();
    let current = ctx.app.read().current_track.clone();
    let simplified = ctx.app.read().settings.simplified_visuals;

    let seed = current
        .as_ref()
        .map(|t| format!("{}|{}", t.uri, t.title))
        .unwrap_or_else(|| "dore-default-velvet".to_owned());
    let artwork_url = current.as_ref().and_then(|t| t.artwork_url.clone());

    use_effect(use_reactive((&seed, &artwork_url, &simplified), move |(seed_val, art_val, is_simple)| {
        let ((r1, g1, b1), (r2, g2, b2)) = fallback_ambient_rgb(&seed_val);
        let apply_fallback = format!(
            r#"
            (function() {{
                const root = document.documentElement.style;
                root.setProperty('--ambient-r', '{r1}');
                root.setProperty('--ambient-g', '{g1}');
                root.setProperty('--ambient-b', '{b1}');
                root.setProperty('--ambient-2-r', '{r2}');
                root.setProperty('--ambient-2-g', '{g2}');
                root.setProperty('--ambient-2-b', '{b2}');
            }})();
            "#
        );

        if is_simple {
            let _ = document::eval(&apply_fallback);
            return;
        }

        if let Some(url) = art_val
            && let Ok(url_json) = serde_json::to_string(&url)
        {
            let script = format!(
                r#"
                (function() {{
                    const root = document.documentElement.style;
                    function setCols(a, b) {{
                        root.setProperty('--ambient-r', String(a[0]));
                        root.setProperty('--ambient-g', String(a[1]));
                        root.setProperty('--ambient-b', String(a[2]));
                        root.setProperty('--ambient-2-r', String(b[0]));
                        root.setProperty('--ambient-2-g', String(b[1]));
                        root.setProperty('--ambient-2-b', String(b[2]));
                    }}
                    const img = new Image();
                    img.crossOrigin = 'anonymous';
                    img.onload = function() {{
                        try {{
                            const c = document.createElement('canvas');
                            c.width = 24; c.height = 24;
                            const g = c.getContext('2d');
                            if (!g) return;
                            g.drawImage(img, 0, 0, 24, 24);
                            const data = g.getImageData(0, 0, 24, 24).data;
                            let r = 0, gr = 0, b = 0, n = 0;
                            let r2 = 0, g2 = 0, b2 = 0, n2 = 0;
                            for (let i = 0; i < data.length; i += 4) {{
                                const pr = data[i], pg = data[i+1], pb = data[i+2];
                                const max = Math.max(pr, pg, pb), min = Math.min(pr, pg, pb);
                                const sat = max === 0 ? 0 : (max - min) / max;
                                if (max > 40 && sat > 0.22) {{
                                    r += pr; gr += pg; b += pb; n++;
                                }} else if (max > 30) {{
                                    r2 += pr; g2 += pg; b2 += pb; n2++;
                                }}
                            }}
                            const primary = n > 6
                                ? [Math.round(r/n), Math.round(gr/n), Math.round(b/n)]
                                : [{r1}, {g1}, {b1}];
                            const secondary = n2 > 6
                                ? [Math.round(r2/n2), Math.round(g2/n2), Math.round(b2/n2)]
                                : [{r2}, {g2}, {b2}];
                            setCols(primary, secondary);
                        }} catch (_) {{
                            setCols([{r1}, {g1}, {b1}], [{r2}, {g2}, {b2}]);
                        }}
                    }};
                    img.onerror = function() {{
                        setCols([{r1}, {g1}, {b1}], [{r2}, {g2}, {b2}]);
                    }};
                    img.src = {url_json};
                }})();
                "#
            );
            let _ = document::eval(&script);
        } else {
            let _ = document::eval(&apply_fallback);
        }
    }));

    rsx! {
        div { class: "ambient-backdrop", aria_hidden: "true",
            div { class: "ambient-blob ambient-blob-primary" }
            div { class: "ambient-blob ambient-blob-secondary" }
        }
    }
}
