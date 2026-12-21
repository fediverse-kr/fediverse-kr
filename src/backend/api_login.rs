//! API approval is an alternative proof, never a fabricated ActivityPub post.
//! All remote writes are opt-in. User access tokens live only during verification.
use super::federation::{
    nodeinfo,
    transport::{pinned_request, safe_url, HttpTransport, MAX_BODY_BYTES},
    webfinger::{self, AccountHandle},
};
use super::{
    auth::{AuthenticatedSession, SessionGrant},
    config::State,
    flow::FlowError,
    identity::ResolvedActor,
};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use chrono::{DateTime, Utc};
use oauth2::{
    basic::BasicClient, AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse, TokenUrl,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Disabled,
    Invalid,
    InvalidHandle,
    Remote,
    RegistrationDisabled,
    RegistrationPending,
    UnsupportedServer,
    Database,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "지금은 서버 승인으로 로그인할 수 없어요.",
            Self::Invalid => "인증 정보를 확인할 수 없어요. 같은 브라우저에서 다시 시작해 주세요.",
            Self::InvalidHandle => "서버 주소를 확인해 주세요. 계정 이름은 입력하지 않아도 됩니다.",
            Self::Remote => {
                "서버의 승인을 확인하지 못했어요. 서버 주소와 승인한 계정을 확인해 주세요."
            }
            Self::RegistrationDisabled => "이 서버의 로그인 앱이 아직 준비되지 않았어요.",
            Self::RegistrationPending => {
                "이 서버의 앱 등록 상태를 운영자가 확인해야 해요. 반복 등록하지 않습니다."
            }
            Self::UnsupportedServer => "선택한 소프트웨어와 서버 버전을 확인할 수 없어요. GoToSocial은 0.19.0 이상이 필요합니다.",
            Self::Database => "인증을 처리하지 못했어요. 잠시 후 다시 시도해 주세요.",
        })
    }
}
impl std::error::Error for Error {}
impl From<super::db::StoreError> for Error {
    fn from(_: super::db::StoreError) -> Self {
        Self::Database
    }
}
impl From<diesel::result::Error> for Error {
    fn from(_: diesel::result::Error) -> Self {
        Self::Database
    }
}

pub struct Vault(XChaCha20Poly1305);
impl Vault {
    pub fn configured() -> Result<Self, Error> {
        if std::env::var("FEDKR_API_LOGIN_ENABLED").as_deref() != Ok("true") {
            return Err(Error::Disabled);
        }
        let value = std::env::var("FEDKR_API_LOGIN_KEY").map_err(|_| Error::Disabled)?;
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Disabled);
        }
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| Error::Disabled)?;
        }
        Ok(Self(XChaCha20Poly1305::new((&key).into())))
    }
    pub fn seal(&self, aad: &str, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        let mut nonce = [0u8; 24];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| Error::Database)?;
        let body = self
            .0
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| Error::Database)?;
        Ok([nonce.to_vec(), body].concat())
    }
    pub fn open(&self, aad: &str, ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        if ciphertext.len() < 40 {
            return Err(Error::Invalid);
        }
        self.0
            .decrypt(
                XNonce::from_slice(&ciphertext[..24]),
                Payload {
                    msg: &ciphertext[24..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| Error::Invalid)
    }
}
pub fn hash(value: &str) -> Vec<u8> {
    Sha256::digest(value.as_bytes()).to_vec()
}
pub fn secret() -> Result<String, Error> {
    let mut bytes = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Error::Database)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
pub fn valid_secret(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub struct Pending {
    pub id: Uuid,
    pub provider: String,
    pub origin: String,
    pub actor_url: String,
    pub handle: String,
    pub member_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub browser_hash: Vec<u8>,
    pub state_hash: Vec<u8>,
    pub secret: Vec<u8>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub consumed_at: Option<DateTime<Utc>>,
}
impl Pending {
    pub fn binding(&self, nonce: &str, session: Option<&AuthenticatedSession>) -> bool {
        use subtle::ConstantTimeEq;
        valid_secret(nonce)
            && self.browser_hash.len() == 32
            && bool::from(self.browser_hash.ct_eq(&hash(nonce)))
            && self.member_id == session.map(|s| s.member.id)
            && self.session_id == session.map(|s| s.id)
            && session.is_none_or(|s| s.expires_at > Utc::now())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
}
// No Debug/Serialize: neither tokens nor PKCE verifiers belong in logs or responses.
pub struct Verified {
    pending: Pending,
    actor: ResolvedActor,
    verified_at: DateTime<Utc>,
}
impl Verified {
    pub fn pending(&self) -> &Pending {
        &self.pending
    }
    pub fn actor(&self) -> &ResolvedActor {
        &self.actor
    }
    pub fn verified_at(&self) -> DateTime<Utc> {
        self.verified_at
    }
    pub fn provider(&self) -> &'static str {
        match self.pending.provider.as_str() {
            "mastodon" => "mastodon_oauth",
            "misskey" => "misskey_miauth",
            "dm" => "dm_login",
            _ => "invalid",
        }
    }
}
fn oauth_client(
    origin: &str,
    redirect: &str,
    credentials: Credentials,
) -> Result<
    oauth2::basic::BasicClient<
        oauth2::EndpointSet,
        oauth2::EndpointNotSet,
        oauth2::EndpointNotSet,
        oauth2::EndpointNotSet,
        oauth2::EndpointSet,
    >,
    Error,
> {
    Ok(BasicClient::new(ClientId::new(credentials.client_id))
        .set_client_secret(ClientSecret::new(credentials.client_secret))
        .set_auth_type(AuthType::RequestBody)
        .set_auth_uri(
            AuthUrl::new(format!("{origin}/oauth/authorize")).map_err(|_| Error::Invalid)?,
        )
        .set_token_uri(TokenUrl::new(format!("{origin}/oauth/token")).map_err(|_| Error::Invalid)?)
        .set_redirect_uri(RedirectUrl::new(redirect.to_owned()).map_err(|_| Error::Invalid)?))
}
async fn bounded_response(mut response: reqwest::Response) -> Result<Vec<u8>, Error> {
    if response.status().is_redirection()
        || response
            .content_length()
            .is_some_and(|n| n > MAX_BODY_BYTES as u64)
    {
        return Err(Error::Remote);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Remote)? {
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(Error::Remote);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
async fn json_request(
    origin: &str,
    path: &str,
    body: Option<Value>,
    bearer: Option<&str>,
) -> Result<Value, Error> {
    tokio::time::timeout(Duration::from_secs(15), async {
        let url = safe_url(&format!("{origin}{path}")).map_err(|_| Error::Invalid)?;
        let method = if body.is_some() {
            reqwest::Method::POST
        } else {
            reqwest::Method::GET
        };
        let mut req = pinned_request(method, &url)
            .await
            .map_err(|_| Error::Remote)?
            .header("accept", "application/json")
            .header("user-agent", "fediverse.kr/2 api-login");
        if let Some(token) = bearer {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.map_err(|_| Error::Remote)?;
        if !res.status().is_success() {
            return Err(Error::Remote);
        }
        serde_json::from_slice(&bounded_response(res).await?).map_err(|_| Error::Remote)
    })
    .await
    .map_err(|_| Error::Remote)?
}
async fn oauth_http(request: oauth2::HttpRequest) -> Result<oauth2::HttpResponse, Error> {
    tokio::time::timeout(Duration::from_secs(15), async {
        let url = safe_url(&request.uri().to_string()).map_err(|_| Error::Invalid)?;
        let mut req = pinned_request(request.method().clone(), &url)
            .await
            .map_err(|_| Error::Remote)?;
        for (name, value) in request.headers() {
            req = req.header(name.as_str(), value.to_str().map_err(|_| Error::Invalid)?);
        }
        let res = req
            .body(request.body().clone())
            .send()
            .await
            .map_err(|_| Error::Remote)?;
        let status = res.status();
        let bytes = bounded_response(res).await?;
        oauth2::http::Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(bytes)
            .map_err(|_| Error::Remote)
    })
    .await
    .map_err(|_| Error::Remote)?
}
trait Network {
    async fn lookup(&self, account: &AccountHandle) -> Result<url::Url, Error>;
    async fn json(
        &self,
        origin: &str,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> Result<Value, Error>;
    async fn token(
        &self,
        origin: &str,
        redirect: &str,
        creds: Credentials,
        code: &str,
        verifier: String,
    ) -> Result<String, Error>;
}
struct HttpNetwork(std::sync::Arc<super::federation::http_signature::RsaHttpSigner>);
impl Network for HttpNetwork {
    async fn lookup(&self, account: &AccountHandle) -> Result<url::Url, Error> {
        webfinger::lookup(&HttpTransport::new(self.0.clone()), account)
            .await
            .map_err(|_| Error::Remote)
    }
    async fn json(
        &self,
        origin: &str,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> Result<Value, Error> {
        json_request(origin, path, body, bearer).await
    }
    async fn token(
        &self,
        origin: &str,
        redirect: &str,
        creds: Credentials,
        code: &str,
        verifier: String,
    ) -> Result<String, Error> {
        let token = oauth_client(origin, redirect, creds)?
            .exchange_code(AuthorizationCode::new(code.into()))
            .set_pkce_verifier(PkceCodeVerifier::new(verifier))
            .request_async(&oauth_http)
            .await
            .map_err(|_| Error::Remote)?;
        Ok(token.access_token().secret().clone())
    }
}
async fn credentials(
    state: &State,
    vault: &Vault,
    origin: &str,
    redirect: &str,
    register: bool,
    network: &impl Network,
) -> Result<Credentials, Error> {
    let aad = format!("fedkr-oauth-client:{origin}:{redirect}");
    if let Some((status, bytes)) = state.db.oauth_client(origin, redirect).await? {
        if status != "ready" {
            return Err(Error::RegistrationPending);
        }
        return serde_json::from_slice(&vault.open(&aad, &bytes.ok_or(Error::Database)?)?)
            .map_err(|_| Error::Database);
    }
    if !register {
        return Err(Error::RegistrationDisabled);
    }
    if !state.db.reserve_oauth_client(origin, redirect).await? {
        return Err(Error::RegistrationPending);
    }
    let result=async {
        let data=network.json(origin,"/api/v1/apps",Some(json!({"client_name":"fediverse.kr","redirect_uris":redirect,"scopes":"read:accounts","website":state.config.origin})),None).await?;
        let field=|name|data[name].as_str().filter(|v|!v.is_empty()&&v.len()<=4096).map(str::to_owned).ok_or(Error::Remote);
        let value=Credentials{client_id:field("client_id")?,client_secret:field("client_secret")?};
        let encoded=serde_json::to_vec(&value).map_err(|_|Error::Database)?;
        state.db.save_oauth_client(origin,redirect,&vault.seal(&aad,&encoded)?).await?;
        Ok(value)
    }.await;
    // On any uncertain outcome leave the permanent reservation intact. Never retry POST /apps.
    if result.is_err() {
        let _ = state.db.fail_oauth_client(origin, redirect).await;
    }
    result
}
pub async fn begin(
    state: &State,
    provider: &str,
    handle: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<String, Error> {
    let vault = Vault::configured()?;
    let register = std::env::var("FEDKR_API_LOGIN_ALLOW_REGISTRATION").as_deref() == Ok("true");
    begin_with(
        state,
        provider,
        handle,
        nonce,
        session,
        &vault,
        &HttpNetwork(state.signer.clone()),
        register,
    )
    .await
}
async fn begin_with(
    state: &State,
    provider: &str,
    handle: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
    vault: &Vault,
    network: &impl Network,
    register: bool,
) -> Result<String, Error> {
    if !matches!(provider, "mastodon" | "misskey" | "akkoma" | "gotosocial")
        || !valid_secret(nonce)
        || handle.len() > 512
    {
        return Err(Error::Invalid);
    }
    // The account is selected at the provider, not guessed before approval.
    let origin = server_origin(handle)?;
    // Product selection is not an identity assertion. Verify additional products
    // before any remote write; store the shared wire protocol, not a new proof type.
    let provider = if matches!(provider, "akkoma" | "gotosocial") {
        check_compatible_server(network, &origin, provider).await?;
        "mastodon"
    } else {
        provider
    };
    let id = Uuid::new_v4();
    let csrf = secret()?;
    let redirect = format!("{}/login/api/callback", state.config.origin);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let authorization = if provider == "mastodon" {
        let client = oauth_client(
            &origin,
            &redirect,
            credentials(state, vault, &origin, &redirect, register, network).await?,
        )?;
        client
            .authorize_url(|| CsrfToken::new(csrf.clone()))
            .add_scope(Scope::new("read:accounts".into()))
            .set_pkce_challenge(challenge)
            .add_extra_param("force_login", "true")
            .url()
            .0
            .to_string()
    } else {
        let mut callback = url::Url::parse(&redirect).map_err(|_| Error::Invalid)?;
        callback.query_pairs_mut().append_pair("state", &csrf);
        let mut url = safe_url(&format!("{origin}/miauth/{id}")).map_err(|_| Error::Invalid)?;
        url.query_pairs_mut()
            .append_pair("name", "fediverse.kr")
            .append_pair("callback", callback.as_str())
            .append_pair("permission", "read:account");
        url.to_string()
    };
    let pending = Pending {
        id,
        provider: provider.into(),
        origin,
        actor_url: String::new(),
        handle: String::new(),
        member_id: session.map(|s| s.member.id),
        session_id: session.map(|s| s.id),
        browser_hash: hash(nonce),
        state_hash: hash(&csrf),
        secret: vault.seal(
            &format!("fedkr-api-flow:{id}"),
            verifier.secret().as_bytes(),
        )?,
        created_at: Utc::now(),
        expires_at: Utc::now() + chrono::Duration::minutes(10),
        claimed_at: None,
        consumed_at: None,
    };
    state.db.create_api_login(&pending).await?;
    Ok(authorization)
}
async fn check_compatible_server(
    network: &impl Network,
    origin: &str,
    product: &str,
) -> Result<(), Error> {
    let base = safe_url(origin).map_err(|_| Error::UnsupportedServer)?;
    let discovery = network
        .json(origin, nodeinfo::DISCOVERY_PATH, None, None)
        .await?;
    // No cross-origin discovery or redirects during login.
    let link = nodeinfo::select_link(&discovery, nodeinfo::LinkPolicy::SameOrigin(&base))
        .map_err(|_| Error::UnsupportedServer)?;
    let data = network.json(origin, link.url.path(), None, None).await?;
    let info = nodeinfo::Document::parse(&data).map_err(|_| Error::UnsupportedServer)?;
    if info.software.name.as_deref() != Some(product) {
        return Err(Error::UnsupportedServer);
    }
    if product == "gotosocial" {
        // Before 0.19, apparently read-only tokens actually had full permissions.
        let version = info
            .software
            .version
            .as_deref()
            .ok_or(Error::UnsupportedServer)?;
        let version = semver::Version::parse(version.strip_prefix('v').unwrap_or(version))
            .map_err(|_| Error::UnsupportedServer)?;
        if version < semver::Version::new(0, 19, 0) || !version.pre.is_empty() {
            return Err(Error::UnsupportedServer);
        }
    }
    Ok(())
}

fn server_origin(input: &str) -> Result<String, Error> {
    let input = input.trim();
    let value = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let url = safe_url(&value).map_err(|_| Error::InvalidHandle)?;
    if url.path() != "/" || url.query().is_some() {
        return Err(Error::InvalidHandle);
    }
    Ok(url.origin().ascii_serialization())
}
fn identity(
    pending: &Pending,
    data: &Value,
    account: &AccountHandle,
    actor: url::Url,
) -> Result<ResolvedActor, Error> {
    let username = data["username"].as_str().ok_or(Error::Remote)?;
    if !username.eq_ignore_ascii_case(&account.username) {
        return Err(Error::Remote);
    }
    if pending.provider == "mastodon" {
        if data["acct"].as_str() != Some(username) {
            return Err(Error::Remote);
        }
    } else if !data["host"].is_null() {
        return Err(Error::Remote);
    }
    if data["id"]
        .as_str()
        .is_none_or(|id| id.is_empty() || id.len() > 256)
    {
        return Err(Error::Remote);
    }
    if actor.origin().ascii_serialization() != pending.origin {
        return Err(Error::Invalid);
    }
    let name = data[if pending.provider == "mastodon" {
        "display_name"
    } else {
        "name"
    }]
    .as_str()
    .map(|s| s.chars().take(256).collect());
    // Canonical actor URL was bound to the handle by WebFinger. Profile URL is presentation only.
    let profile = data["url"]
        .as_str()
        .filter(|s| s.len() <= 2048 && safe_url(s).is_ok())
        .unwrap_or(actor.as_str());
    let published = data[if pending.provider == "mastodon" {
        "created_at"
    } else {
        "createdAt"
    }]
    .as_str()
    .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
    .map(|v| v.with_timezone(&Utc))
    .filter(|v| *v <= Utc::now());
    Ok(ResolvedActor {
        id: actor.to_string(),
        handle: account.display(),
        name,
        published,
        outbox: String::new(),
        profile_url: Some(profile.into()),
        media: Default::default(),
    })
}
pub async fn finish(
    state: &State,
    csrf: &str,
    code: &str,
    miauth_session: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<SessionGrant, FlowError> {
    let vault = Vault::configured().map_err(|_| FlowError::Unavailable)?;
    finish_with(
        state,
        csrf,
        code,
        miauth_session,
        nonce,
        session,
        &vault,
        &HttpNetwork(state.signer.clone()),
    )
    .await
}
async fn finish_with(
    state: &State,
    csrf: &str,
    code: &str,
    miauth_session: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
    vault: &Vault,
    network: &impl Network,
) -> Result<SessionGrant, FlowError> {
    if !valid_secret(csrf) || code.len() > 4096 || miauth_session.len() > 64 {
        return Err(FlowError::InvalidChallenge);
    }
    let pending = state
        .db
        .claim_api_login(&hash(csrf), nonce, session)
        .await?;
    let redirect = format!("{}/login/api/callback", state.config.origin);
    let data = if pending.provider == "mastodon" {
        if code.is_empty() || !miauth_session.is_empty() {
            return Err(FlowError::InvalidChallenge);
        }
        let creds = credentials(state, vault, &pending.origin, &redirect, false, network)
            .await
            .map_err(|_| FlowError::Unavailable)?;
        let verifier = String::from_utf8(
            vault
                .open(&format!("fedkr-api-flow:{}", pending.id), &pending.secret)
                .map_err(|_| FlowError::InvalidChallenge)?,
        )
        .map_err(|_| FlowError::InvalidChallenge)?;
        let token = network
            .token(&pending.origin, &redirect, creds.clone(), code, verifier)
            .await
            .map_err(|_| FlowError::InvalidChallenge)?;
        let result = network
            .json(
                &pending.origin,
                "/api/v1/accounts/verify_credentials",
                None,
                Some(&token),
            )
            .await;
        // Best effort remote revocation even when verification fails. Never retain the token locally.
        let _ = network
            .json(
                &pending.origin,
                "/oauth/revoke",
                Some(json!({"client_id":creds.client_id,"client_secret":creds.client_secret,"token":token})),
                None,
            )
            .await;
        result.map_err(|_| FlowError::InvalidChallenge)?
    } else if pending.provider == "misskey" {
        if !code.is_empty() || miauth_session != pending.id.to_string() {
            return Err(FlowError::InvalidChallenge);
        }
        let result = network
            .json(
                &pending.origin,
                &format!("/api/miauth/{}/check", pending.id),
                Some(json!({})),
                None,
            )
            .await
            .map_err(|_| FlowError::InvalidChallenge)?;
        if result["ok"] != true {
            return Err(FlowError::InvalidChallenge);
        }
        result["user"].clone()
    } else {
        return Err(FlowError::InvalidChallenge);
    };
    // Resolve only the username returned by the approved API, at that API host.
    // A different actor origin must not be trusted as an identity assertion.
    let origin = url::Url::parse(&pending.origin).map_err(|_| FlowError::InvalidChallenge)?;
    let username = data["username"]
        .as_str()
        .ok_or(FlowError::InvalidChallenge)?;
    let account = AccountHandle::parse(&format!(
        "{username}@{}",
        origin.host_str().ok_or(FlowError::InvalidChallenge)?
    ))
    .map_err(|_| FlowError::InvalidChallenge)?;
    let confirmed = network
        .lookup(&account)
        .await
        .map_err(|_| FlowError::InvalidChallenge)?;
    let actor =
        identity(&pending, &data, &account, confirmed).map_err(|_| FlowError::InvalidChallenge)?;
    let proof = Verified {
        pending,
        actor,
        verified_at: Utc::now(),
    };
    state.db.complete_api_login(nonce, session, &proof).await
}

pub(crate) async fn complete_dm(
    state: &State,
    pending: Pending,
    actor: ResolvedActor,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<SessionGrant, FlowError> {
    let proof = Verified {
        pending,
        actor,
        verified_at: Utc::now(),
    };
    state.db.complete_api_login(nonce, session, &proof).await
}

#[cfg(test)]
pub(crate) mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    struct NodeInfoNetwork {
        discovery: Value,
        document: Value,
        requests: std::sync::Mutex<Vec<String>>,
    }

    impl NodeInfoNetwork {
        fn new(preferred: &str, version: &str) -> Self {
            Self {
                discovery: json!({"links":[
                    {"rel":nodeinfo::Version::V2_0.relation(),
                     "href":"https://social.example.org/old"},
                    {"rel":nodeinfo::Version::V2_1.relation(),"href":preferred}
                ]}),
                document: json!({"version":"2.1","software":{
                    "name":"gotosocial","version":version
                }}),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Network for NodeInfoNetwork {
        async fn lookup(&self, _: &AccountHandle) -> Result<url::Url, Error> {
            panic!("NodeInfo does not resolve accounts")
        }
        async fn json(
            &self,
            origin: &str,
            path: &str,
            body: Option<Value>,
            bearer: Option<&str>,
        ) -> Result<Value, Error> {
            assert_eq!(origin, "https://social.example.org");
            assert!(body.is_none() && bearer.is_none());
            self.requests.lock().unwrap().push(path.to_owned());
            match path {
                nodeinfo::DISCOVERY_PATH => Ok(self.discovery.clone()),
                "/new" => Ok(self.document.clone()),
                _ => panic!("Unexpected NodeInfo path: {path}"),
            }
        }
        async fn token(
            &self,
            _: &str,
            _: &str,
            _: Credentials,
            _: &str,
            _: String,
        ) -> Result<String, Error> {
            panic!("NodeInfo does not exchange tokens")
        }
    }

    #[tokio::test]
    async fn login_nodeinfo_prefers_latest_and_keeps_minimum_software_version() {
        let origin = "https://social.example.org";
        for (version, permitted) in [
            ("0.19.0", true),
            ("v0.20.0", true),
            ("0.18.9", false),
            ("0.20.0-rc1", false),
        ] {
            let network = NodeInfoNetwork::new("https://social.example.org/new", version);
            let result = check_compatible_server(&network, origin, "gotosocial").await;
            assert_eq!(
                result,
                if permitted {
                    Ok(())
                } else {
                    Err(Error::UnsupportedServer)
                }
            );
            assert_eq!(
                *network.requests.lock().unwrap(),
                [nodeinfo::DISCOVERY_PATH, "/new"]
            );
        }
    }

    #[tokio::test]
    async fn login_nodeinfo_rejects_preferred_unsafe_or_cross_origin_link_before_request() {
        let origin = "https://social.example.org";
        for preferred in [
            "https://other.example.org/new",
            "https://social.example.org/new?query=1",
            "http://social.example.org/new",
            "https://127.0.0.1/new",
        ] {
            let network = NodeInfoNetwork::new(preferred, "0.19.0");
            assert_eq!(
                check_compatible_server(&network, origin, "gotosocial").await,
                Err(Error::UnsupportedServer)
            );
            assert_eq!(
                *network.requests.lock().unwrap(),
                [nodeinfo::DISCOVERY_PATH]
            );
        }
    }

    #[test]
    fn server_input_accepts_only_https_origin_not_a_user_or_arbitrary_path() {
        assert_eq!(
            server_origin(" social.example.org ").unwrap(),
            "https://social.example.org"
        );
        assert_eq!(
            server_origin("https://social.example.org/").unwrap(),
            "https://social.example.org"
        );
        for bad in [
            "@alice@social.example.org",
            "https://alice@social.example.org",
            "http://social.example.org",
            "https://social.example.org/@alice",
            "https://127.0.0.1",
            "https://social.example.org?x=y",
            "https://social.example.org:8443",
        ] {
            assert!(server_origin(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn sealed_secrets_are_random_and_bound_to_their_record() {
        let vault = Vault(XChaCha20Poly1305::new((&[7u8; 32]).into()));
        let a = vault.seal("one", b"secret").unwrap();
        let b = vault.seal("one", b"secret").unwrap();
        assert_ne!(a, b);
        assert_eq!(vault.open("one", &a).unwrap(), b"secret");
        assert!(vault.open("two", &a).is_err());
        assert!(vault.open("one", &[]).is_err());
    }
    #[test]
    fn authorization_url_uses_state_minimal_scope_and_pkce() {
        let (pkce, _) = PkceCodeChallenge::new_random_sha256();
        let client = oauth_client(
            "https://social.example",
            "https://fediverse.example/login/api/callback",
            Credentials {
                client_id: "client".into(),
                client_secret: "secret".into(),
            },
        )
        .unwrap();
        let (url, _) = client
            .authorize_url(|| CsrfToken::new("state".into()))
            .add_scope(Scope::new("read:accounts".into()))
            .set_pkce_challenge(pkce)
            .url();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["state"], "state");
        assert_eq!(query["scope"], "read:accounts");
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(!url.as_str().contains("client_secret"));
    }
}
