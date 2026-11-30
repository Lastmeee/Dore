//! `LoginView`: real in-app Yandex OAuth WebView window (`tao` + `wry`) + manual OAuth token fallback.

use dioxus::desktop::window;
use dioxus::prelude::*;
use dore_core::{AuthStatus, UiCommand};
use dore_domain::SecretToken;

use crate::oauth::OAuthWindowEvent;
use crate::state::{AppRoute, UiContext};

#[component]
pub fn LoginView() -> Element {
    let mut ctx = use_context::<UiContext>();
    let mut manual_token = use_signal(String::new);
    let mut show_token = use_signal(|| false);
    let mut show_manual = use_signal(|| false);
    let mut oauth_status = use_signal(|| Option::<String>::None);
    let mut local_error = use_signal(|| Option::<String>::None);

    let auth = ctx.app.read().auth.clone();

    // Subscribe to native Yandex OAuth WebView events and forward captured tokens directly to CoreHandle.
    use_future(move || async move {
        let mut rx = ctx.oauth.peek().subscribe();
        while let Ok(ev) = rx.recv().await {
            match ev {
                OAuthWindowEvent::Opened => {
                    local_error.set(None);
                    oauth_status.set(Some(
                        "Окно входа Яндекса открыто. Завершите авторизацию — токен подхватится автоматически."
                            .to_owned(),
                    ));
                }
                OAuthWindowEvent::TokenCaptured(raw_token) => {
                    oauth_status.set(Some("Токен получен, проверяем аккаунт и подписку Плюс…".to_owned()));
                    match SecretToken::new(raw_token) {
                        Ok(secret) => {
                            ctx.dispatch(UiCommand::LoginWithToken(secret));
                        }
                        Err(err) => {
                            local_error.set(Some(format!("Некорректный формат токена: {err}")));
                        }
                    }
                }
                OAuthWindowEvent::Cancelled => {
                    oauth_status.set(Some("Окно входа закрыто до завершения авторизации.".to_owned()));
                }
                OAuthWindowEvent::Failed(err) => {
                    oauth_status.set(None);
                    local_error.set(Some(format!(
                        "Не удалось открыть окно WebView ({err}). Вы можете ввести токен вручную ниже."
                    )));
                    show_manual.set(true);
                }
            }
        }
    });

    // Redirect back to Home automatically once Yandex auth succeeds.
    use_effect(use_reactive((&auth,), move |(status,)| {
        if status.is_authenticated() {
            ctx.navigate(AppRoute::Home);
        }
    }));

    let is_checking = auth == AuthStatus::Checking;

    rsx! {
        div { class: "view-enter",
            div { class: "login-shell",
                div { style: "display: flex; align-items: center; gap: 12px;",
                    span { class: "brand-dot", style: "width: 14px; height: 14px;" }
                    div {
                        h1 { style: "margin: 0; font-size: 22px; font-weight: 800;", "Вход в Яндекс Музыку" }
                        p { style: "margin: 2px 0 0; font-size: 13px; color: var(--ink-secondary);",
                            "Откроет «Мою волну», облачные лайки, плейлисты и FLAC Lossless."
                        }
                    }
                }

                if matches!(auth, AuthStatus::Expired { .. }) {
                    div { class: "toast-item error", style: "box-shadow: none;",
                        "Срок действия предыдущего токена истёк (401). Войдите повторно."
                    }
                }

                if let Some(status) = oauth_status.read().as_ref() {
                    div { class: "toast-item", style: "box-shadow: none; border-color: rgba(255, 207, 77, 0.35);",
                        "{status}"
                    }
                }

                if let Some(err) = local_error.read().as_ref() {
                    div { class: "toast-item error", style: "box-shadow: none;",
                        "{err}"
                    }
                }

                div { style: "display: flex; flex-direction: column; gap: 10px;",
                    button {
                        class: "btn btn-primary",
                        style: "padding: 12px 18px; font-size: 14px;",
                        disabled: is_checking,
                        onclick: move |_| {
                            local_error.set(None);
                            ctx.oauth.peek().open();
                            // Wake the native tao event loop immediately so the OAuth window opens without delay.
                            window().window.request_redraw();
                        },
                        if is_checking {
                            "Проверка токена…"
                        } else {
                            "Войти через окно Яндекса (WebView)"
                        }
                    }

                    p { style: "margin: 0; font-size: 12px; color: var(--ink-muted);",
                        "Dore никогда не видит ваш пароль: после входа перехватывается только OAuth-токен из redirect-фрагмента и сохраняется в системном хранилище ключей (keyring)."
                    }
                }

                div { style: "border-top: 1px solid var(--border-subtle); padding-top: 14px; display: flex; flex-direction: column; gap: 10px;",
                    button {
                        class: "btn btn-ghost btn-sm",
                        style: "align-self: flex-start;",
                        onclick: move |_| {
                            let cur = *show_manual.peek();
                            show_manual.set(!cur);
                        },
                        if *show_manual.read() {
                            "Скрыть ручной ввод токена"
                        } else {
                            "Запасной способ: вставить OAuth-токен вручную"
                        }
                    }

                    if *show_manual.read() {
                        div { style: "display: flex; flex-direction: column; gap: 10px;",
                            div { style: "display: flex; gap: 8px;",
                                input {
                                    r#type: if *show_token.read() { "text" } else { "password" },
                                    class: "input-field",
                                    placeholder: "y0_AgAAAA…",
                                    value: "{manual_token}",
                                    oninput: move |e| manual_token.set(e.value()),
                                }
                                button {
                                    class: "btn btn-secondary btn-sm",
                                    onclick: move |_| {
                                        let cur = *show_token.peek();
                                        show_token.set(!cur);
                                    },
                                    if *show_token.read() { "Скрыть" } else { "Показать" }
                                }
                            }
                            button {
                                class: "btn btn-secondary",
                                disabled: is_checking || manual_token.read().trim().is_empty(),
                                onclick: move |_| {
                                    let raw = manual_token.read().trim().to_owned();
                                    match SecretToken::new(raw) {
                                        Ok(secret) => {
                                            local_error.set(None);
                                            ctx.dispatch(UiCommand::LoginWithToken(secret));
                                        }
                                        Err(err) => {
                                            local_error.set(Some(format!("Некорректный токен: {err}")));
                                        }
                                    }
                                },
                                "Войти по токену"
                            }
                        }
                    }
                }

                div { style: "display: flex; justify-content: space-between; align-items: center; padding-top: 4px;",
                    span { style: "font-size: 12px; color: var(--ink-muted);",
                        "SoundCloud и гибридные плейлисты работают без входа"
                    }
                    button {
                        class: "btn btn-ghost btn-sm",
                        onclick: move |_| ctx.navigate(AppRoute::Home),
                        "Продолжить без входа"
                    }
                }
            }
        }
    }
}
