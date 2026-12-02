//! Real in-app Yandex OAuth WebView window (`tao` + `wry`) with `#access_token=...` capture.
//!
//! Opens a dedicated native WebView window directly on the `tao` event loop without leaving
//! Dore or ever touching the user's Yandex password.

use std::sync::{Arc, Mutex, mpsc};

use dioxus::desktop::tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::EventLoopWindowTarget,
    window::{Window, WindowBuilder, WindowId},
};
use dioxus::desktop::wry::{self, WebView, WebViewBuilder};
use url::Url;

/// Official Yandex Music OAuth implicit grant endpoint (architecture §7.1).
pub const YANDEX_OAUTH_URL: &str =
    "https://oauth.yandex.ru/authorize?response_type=token&client_id=23cabbbdc6cd418abb4b39c32c41195d";

/// Requests sent from Dioxus UI components to the native `tao` event loop handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthWindowRequest {
    /// Opens (or focuses) the Yandex OAuth WebView window.
    Open,
    /// Closes the Yandex OAuth WebView window if open.
    Close,
}

/// Outcomes emitted by the Yandex OAuth WebView window back to the Dioxus UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthWindowEvent {
    /// Window opened and is waiting for the user to finish signing in.
    Opened,
    /// Access token was successfully intercepted from the OAuth redirect fragment.
    TokenCaptured(String),
    /// User closed the OAuth window before completing authentication.
    Cancelled,
    /// Native WebView creation failed.
    Failed(String),
}

/// Cloneable bridge shared between `LoginView` and the desktop event loop.
#[derive(Clone)]
pub struct OAuthWindowBridge {
    req_tx: mpsc::Sender<OAuthWindowRequest>,
    event_tx: tokio::sync::broadcast::Sender<OAuthWindowEvent>,
}

impl OAuthWindowBridge {
    /// Creates a new bridge and its paired event-loop controller.
    #[must_use]
    pub fn create() -> (Self, OAuthWindowController) {
        let (req_tx, req_rx) = mpsc::channel();
        let (event_tx, _) = tokio::sync::broadcast::channel(16);
        let bridge = Self {
            req_tx,
            event_tx: event_tx.clone(),
        };
        let controller = OAuthWindowController {
            req_rx,
            event_tx,
            active: None,
            pending_close: Arc::new(Mutex::new(false)),
        };
        (bridge, controller)
    }

    /// Requests opening the native Yandex OAuth WebView window.
    pub fn open(&self) {
        let _ = self.req_tx.send(OAuthWindowRequest::Open);
    }

    /// Requests closing the native Yandex OAuth WebView window.
    pub fn close(&self) {
        let _ = self.req_tx.send(OAuthWindowRequest::Close);
    }

    /// Subscribes to [`OAuthWindowEvent`] outcomes from Dioxus async tasks.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<OAuthWindowEvent> {
        self.event_tx.subscribe()
    }
}

struct ActiveOAuthWindow {
    window_id: WindowId,
    window: Window,
    webview: WebView,
}

/// Event-loop-owned controller that manages the secondary `tao::Window` + `wry::WebView`.
pub struct OAuthWindowController {
    req_rx: mpsc::Receiver<OAuthWindowRequest>,
    event_tx: tokio::sync::broadcast::Sender<OAuthWindowEvent>,
    active: Option<ActiveOAuthWindow>,
    pending_close: Arc<Mutex<bool>>,
}

impl OAuthWindowController {
    /// Drives native OAuth window creation, resizing, token capture cleanup, and close events.
    pub fn handle_event<T>(&mut self, event: &Event<'_, T>, target: &EventLoopWindowTarget<T>) {
        // Close window cleanly if a token was captured from navigation or IPC callback.
        let should_close = self
            .pending_close
            .lock()
            .map(|mut flag| {
                let val = *flag;
                *flag = false;
                val
            })
            .unwrap_or(false);
        if should_close {
            self.active = None;
        }

        // Process queued open/close requests from UI.
        while let Ok(req) = self.req_rx.try_recv() {
            match req {
                OAuthWindowRequest::Open => self.open_or_focus(target),
                OAuthWindowRequest::Close => {
                    self.active = None;
                }
            }
        }

        // Forward window resize & close events for our secondary OAuth window.
        if let Event::WindowEvent {
            window_id,
            event: win_event,
            ..
        } = event
            && let Some(active) = &self.active
            && active.window_id == *window_id
        {
            match win_event {
                WindowEvent::Resized(size) => {
                    let _ = active.webview.set_bounds(wry::Rect {
                        position: wry::dpi::Position::Logical(wry::dpi::LogicalPosition::new(
                            0.0, 0.0,
                        )),
                        size: wry::dpi::Size::Physical(wry::dpi::PhysicalSize::new(
                            size.width,
                            size.height,
                        )),
                    });
                }
                WindowEvent::CloseRequested => {
                    self.active = None;
                    let _ = self.event_tx.send(OAuthWindowEvent::Cancelled);
                }
                _ => {}
            }
        }
    }

    fn open_or_focus<T>(&mut self, target: &EventLoopWindowTarget<T>) {
        if let Some(active) = &self.active {
            active.window.set_visible(true);
            active.window.set_focus();
            return;
        }

        let window = match WindowBuilder::new()
            .with_title("Вход в Яндекс Музыку — Dore")
            .with_inner_size(LogicalSize::new(500.0, 700.0))
            .with_min_inner_size(LogicalSize::new(400.0, 560.0))
            .build(target)
        {
            Ok(w) => w,
            Err(err) => {
                let _ = self
                    .event_tx
                    .send(OAuthWindowEvent::Failed(format!("ошибка окна: {err}")));
                return;
            }
        };

        let window_id = window.id();
        let nav_tx = self.event_tx.clone();
        let nav_close = Arc::clone(&self.pending_close);
        let ipc_tx = self.event_tx.clone();
        let ipc_close = Arc::clone(&self.pending_close);

        // Initialization script monitors hash/URL changes because OAuth implicit redirects deliver
        // `#access_token=...` in the URL fragment, which WebView2 may resolve client-side.
        const OAUTH_WATCHER_JS: &str = r#"
        (function() {
            let sent = false;
            function checkUrl() {
                if (sent) return;
                const href = window.location.href || "";
                if (href.includes("access_token=")) {
                    sent = true;
                    if (window.ipc && typeof window.ipc.postMessage === "function") {
                        window.ipc.postMessage(href);
                    }
                }
            }
            window.addEventListener("hashchange", checkUrl);
            window.addEventListener("load", checkUrl);
            setInterval(checkUrl, 250);
            checkUrl();
        })();
        "#;

        let builder = WebViewBuilder::new()
            .with_url(YANDEX_OAUTH_URL)
            .with_initialization_script(OAUTH_WATCHER_JS)
            .with_navigation_handler(move |url_str| {
                if let Some(token) = extract_access_token_from_url(&url_str) {
                    let _ = nav_tx.send(OAuthWindowEvent::TokenCaptured(token));
                    if let Ok(mut flag) = nav_close.lock() {
                        *flag = true;
                    }
                    return false;
                }
                true
            })
            .with_ipc_handler(move |req| {
                let body = req.into_body();
                if let Some(token) = extract_access_token_from_url(&body) {
                    let _ = ipc_tx.send(OAuthWindowEvent::TokenCaptured(token));
                    if let Ok(mut flag) = ipc_close.lock() {
                        *flag = true;
                    }
                }
            });

        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        let built: Result<_, String> = builder.build(&window).map_err(|err| err.to_string());

        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        let built: Result<_, String> = {
            use dioxus::desktop::tao::platform::unix::WindowExtUnix;
            use dioxus::desktop::wry::WebViewBuilderExtUnix;
            match window.default_vbox() {
                Some(vbox) => builder.build_gtk(vbox).map_err(|err| err.to_string()),
                None => Err("missing GTK default vbox".to_owned()),
            }
        };

        match built {
            Ok(webview) => {
                self.active = Some(ActiveOAuthWindow {
                    window_id,
                    window,
                    webview,
                });
                let _ = self.event_tx.send(OAuthWindowEvent::Opened);
            }
            Err(err) => {
                let _ = self
                    .event_tx
                    .send(OAuthWindowEvent::Failed(format!("ошибка WebView: {err}")));
            }
        }
    }
}

/// Extracts `access_token` from a Yandex OAuth redirect URL fragment (`#access_token=...`)
/// or query string (`?access_token=...`).
#[must_use]
pub fn extract_access_token_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;

    if let Some(fragment) = parsed.fragment()
        && let Some(token) = extract_param_from_pairs(fragment, "access_token")
    {
        return Some(token);
    }

    if let Some(query) = parsed.query()
        && let Some(token) = extract_param_from_pairs(query, "access_token")
    {
        return Some(token);
    }

    None
}

fn extract_param_from_pairs(input: &str, key: &str) -> Option<String> {
    for (k, v) in url::form_urlencoded::parse(input.as_bytes()) {
        if k == key {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_access_token_from_yandex_fragment_and_query() {
        let fragment_url = "https://music.yandex.ru/#access_token=y0_AgAAAABtest123&token_type=bearer&expires_in=31536000";
        assert_eq!(
            extract_access_token_from_url(fragment_url).as_deref(),
            Some("y0_AgAAAABtest123")
        );

        let query_url = "https://oauth.yandex.ru/verification_code?access_token=tok_xyz_99&state=1";
        assert_eq!(
            extract_access_token_from_url(query_url).as_deref(),
            Some("tok_xyz_99")
        );

        assert_eq!(
            extract_access_token_from_url("https://oauth.yandex.ru/authorize?response_type=token"),
            None
        );
    }
}
