#[cfg(feature = "server")]
use super::api::server::*;
use super::{pages::FormMessage, Member};
#[cfg(feature = "server")]
use dioxus::fullstack::HeaderMap;
use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DmChallenge {
    pub id: String,
    pub handle: String,
    pub expires_at: String,
}

#[get("/api/member/dm-login/available")]
pub async fn available() -> Result<bool, ServerFnError> {
    private_response();
    Ok(crate::backend::social::enabled(
        crate::backend::social::Bot::Auth,
    ))
}

#[post("/api/member/dm-login/begin", headers: HeaderMap)]
pub async fn begin(handle: String) -> Result<DmChallenge, ServerFnError> {
    let state = write_state(&headers).await?;
    if handle.len() > 512 {
        return Err(error(400, "연합 계정 주소를 확인해 주세요."));
    }
    if !crate::backend::social::enabled(crate::backend::social::Bot::Auth) {
        return Err(dm_error(crate::backend::dm_login::Error::Disabled));
    }
    let _permit = network_slot()?;
    let nonce = cookie(&headers, browser_name(state.config.secure))
        .map(Ok)
        .unwrap_or_else(random_secret)?;
    set_cookie(
        browser_name(state.config.secure),
        &nonce,
        3600,
        state.config.secure,
    )?;
    crate::backend::auth::consume_attempt(&state.db, "challenge_begin", nonce.as_bytes(), 12)
        .await
        .map_err(auth_error)?;
    crate::backend::auth::consume_attempt(&state.db, "challenge_begin", b"dm-login:global", 120)
        .await
        .map_err(auth_error)?;
    let session = session_details(state, &headers).await?;
    let actor = crate::backend::identity::client_with_signer(state.signer.clone())
        .resolve_account_without_creation_date(&handle)
        .await
        .map_err(federation_error)?;
    crate::backend::auth::consume_attempt(
        &state.db,
        "challenge_begin",
        format!("dm-login:actor:{}", actor.id).as_bytes(),
        3,
    )
    .await
    .map_err(auth_error)?;
    let issued = crate::backend::dm_login::begin(state, &actor, &nonce, session.as_ref())
        .await
        .map_err(dm_error)?;
    Ok(DmChallenge {
        id: issued.id.to_string(),
        handle: issued.handle,
        expires_at: issued.expires_at.to_rfc3339(),
    })
}

#[post("/api/member/dm-login/finish", headers: HeaderMap)]
pub async fn finish(challenge_id: String, code: String) -> Result<Member, ServerFnError> {
    let state = write_state(&headers).await?;
    let id = uuid::Uuid::parse_str(&challenge_id)
        .map_err(|_| dm_error(crate::backend::dm_login::Error::InvalidChallenge))?;
    let nonce = cookie(&headers, browser_name(state.config.secure))
        .ok_or_else(|| error(400, "인증을 시작한 브라우저에서 다시 시도해 주세요."))?;
    crate::backend::auth::consume_attempt(&state.db, "challenge_verify", nonce.as_bytes(), 30)
        .await
        .map_err(auth_error)?;
    crate::backend::auth::consume_attempt(&state.db, "challenge_verify", b"dm-login:global", 180)
        .await
        .map_err(auth_error)?;
    let session = session_details(state, &headers).await?;
    let grant = crate::backend::dm_login::finish(state, id, &code, &nonce, session.as_ref())
        .await
        .map_err(dm_error)?;
    accept_grant(state, grant)
}

#[component]
pub fn DmLoginForm(mut pending: Signal<bool>, on_logged_in: EventHandler<Member>) -> Element {
    let available = use_server_future(available)?;
    let ready = use_context::<Signal<bool>>()();
    let mut handle = use_signal(String::new);
    let mut code = use_signal(String::new);
    let mut challenge = use_signal(|| None::<DmChallenge>);
    let mut error = use_signal(String::new);
    let can_use = matches!(available(), Some(Ok(true)));
    let blocked = pending() || !ready || !can_use;

    rsx! {
        div { class: "dm-login-choice",
            h2 { "개인 메시지로 로그인하기" }
            p { class: "login-panel-help",
                "연합 계정 주소를 입력하면 인증 봇이 개인 메시지로 일회용 코드를 보내요."
            }
            aside { class: "public-auth-limitation",
                p { "개인 메시지는 종단간 암호화가 아닐 수 있어요. 로그인 코드만 보내며, 다른 민감한 정보는 보내지 마세요." }
            }
            if !can_use {
                p { class: "membership-notice", role: "status", "지금은 DM 로그인을 사용할 수 없어요." }
            }
            if let Some(issued) = challenge() {
                form {
                    class: "membership-form", aria_busy: pending(),
                    onsubmit: move |event| {
                        event.prevent_default();
                        if pending() || !ready || !can_use { return; }
                        let value = code().trim().to_owned();
                        if value.is_empty() {
                            error.set("개인 메시지로 받은 코드를 입력해 주세요.".into());
                            return;
                        }
                        pending.set(true);
                        error.set(String::new());
                        code.set(String::new());
                        let id = issued.id.clone();
                        spawn(async move {
                            match finish(id, value).await {
                                Ok(member) => {
                                    challenge.set(None);
                                    pending.set(false);
                                    on_logged_in.call(member);
                                }
                                Err(failure) => {
                                    error.set(super::pages::error_message(failure));
                                    pending.set(false);
                                }
                            }
                        });
                    },
                    h3 { "개인 메시지로 받은 코드를 입력해 주세요." }
                    p { class: "membership-hint",
                        strong { "{issued.handle}" }
                        " 계정으로 보낸 요청입니다. 유효 기한: "
                        time { datetime: "{issued.expires_at}", "{issued.expires_at}" }
                    }
                    div { class: "membership-field",
                        label { r#for: "dm-login-code", "로그인 코드" }
                        input {
                            id: "dm-login-code", name: "code", r#type: "text",
                            inputmode: "text", autocomplete: "one-time-code",
                            autocapitalize: "none", spellcheck: false,
                            required: true, maxlength: 64,
                            disabled: pending() || !ready || !can_use,
                            value: "{code}",
                            onmounted: move |event| async move { let _ = event.data().set_focus(true).await; },
                            oninput: move |event| code.set(event.value()),
                        }
                    }
                    FormMessage { error: true, text: error() }
                    div { class: "membership-actions",
                        button {
                            class: "primary-button", r#type: "submit", disabled: blocked,
                            if pending() { "코드 확인 중…" } else { "로그인" }
                        }
                        button {
                            class: "secondary-button", r#type: "button", disabled: pending(),
                            onclick: move |_| {
                                challenge.set(None);
                                code.set(String::new());
                                error.set(String::new());
                            },
                            "다시 시작"
                        }
                    }
                }
            } else {
                form {
                    class: "membership-form", aria_busy: pending(),
                    onsubmit: move |event| {
                        event.prevent_default();
                        if pending() || !ready || !can_use { return; }
                        let value = handle().trim().to_owned();
                        if value.is_empty() {
                            error.set("연합 계정 주소를 입력해 주세요.".into());
                            return;
                        }
                        pending.set(true);
                        error.set(String::new());
                        spawn(async move {
                            match begin(value).await {
                                Ok(issued) => challenge.set(Some(issued)),
                                Err(failure) => error.set(super::pages::error_message(failure)),
                            }
                            pending.set(false);
                        });
                    },
                    div { class: "membership-field",
                        label { r#for: "dm-login-handle", "연합 계정 주소" }
                        input {
                            id: "dm-login-handle", name: "federated-handle", r#type: "text",
                            autocomplete: "username", autocapitalize: "none", spellcheck: false,
                            required: true, maxlength: 512,
                            disabled: blocked, value: "{handle}",
                            placeholder: "@이름@서버주소",
                            oninput: move |event| handle.set(event.value()),
                        }
                        p { class: "membership-hint", "예: @naru@social.example · 프로필에서 계정 주소를 확인할 수 있어요." }
                    }
                    FormMessage { error: true, text: error() }
                    button { class: "primary-button", r#type: "submit", disabled: blocked,
                        if pending() { "코드 보내는 중…" } else { "로그인 코드 받기" }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "server")]
fn dm_error(failure: crate::backend::dm_login::Error) -> ServerFnError {
    let code = match failure {
        crate::backend::dm_login::Error::Unauthenticated => 401,
        crate::backend::dm_login::Error::AlreadyLinked => 409,
        crate::backend::dm_login::Error::RateLimited => 429,
        crate::backend::dm_login::Error::Disabled
        | crate::backend::dm_login::Error::Delivery
        | crate::backend::dm_login::Error::Unavailable => 503,
        crate::backend::dm_login::Error::InvalidHandle
        | crate::backend::dm_login::Error::InvalidChallenge
        | crate::backend::dm_login::Error::Expired => 400,
    };
    error(code, &failure.to_string())
}
