//! Real isolated PostgreSQL, fake remote API. Never registers an external app.
use super::*;
use crate::backend::{auth, db::fixtures};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
diesel::table! {
    member_legacy_claims (member_id) {
        member_id -> Uuid, handle -> Text, actor_url -> Nullable<Text>,
        claimed_at -> Nullable<Timestamptz>,
    }
}
use member_legacy_claims as claims;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Fake {
    domain: String,
    registrations: AtomicUsize,
    exchanges: AtomicUsize,
    revocations: AtomicUsize,
    fail_registration: bool,
    spoof_actor: bool,
    wrong_user: bool,
    software: String,
    version: String,
}
impl Fake {
    fn new() -> Self {
        Self {
            domain: format!("api-{}.example.org", Uuid::new_v4().simple()),
            registrations: AtomicUsize::new(0),
            exchanges: AtomicUsize::new(0),
            revocations: AtomicUsize::new(0),
            fail_registration: false,
            spoof_actor: false,
            wrong_user: false,
            software: "akkoma".into(),
            version: "3.15.0".into(),
        }
    }
    fn handle(&self) -> String {
        format!("@alice@{}", self.domain)
    }
    fn actor(&self) -> String {
        format!("https://{}/users/alice", self.domain)
    }
}
impl Network for Fake {
    async fn lookup(&self, _account: &AccountHandle) -> Result<url::Url, Error> {
        let actor = if self.spoof_actor {
            "https://another-server.example.org/users/admin".into()
        } else {
            self.actor()
        };
        Ok(url::Url::parse(&actor).unwrap())
    }
    async fn json(
        &self,
        _: &str,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> Result<Value, Error> {
        match path {
            "/.well-known/nodeinfo" => Ok(json!({"links":[{
                "rel":"http://nodeinfo.diaspora.software/ns/schema/2.0",
                "href":format!("https://{}/nodeinfo/2.0",self.domain)
            }]})),
            "/nodeinfo/2.0" => Ok(json!({"version":"2.0","software":{
                "name":self.software,"version":self.version
            }})),
            "/api/v1/apps" => {
                self.registrations.fetch_add(1, Ordering::SeqCst);
                assert_eq!(body.unwrap()["scopes"], "read:accounts");
                if self.fail_registration {
                    return Err(Error::Remote);
                }
                Ok(json!({"client_id":"fake-client","client_secret":"fake-secret"}))
            }
            "/api/v1/accounts/verify_credentials" => {
                assert_eq!(bearer, Some("fake-token"));
                Ok(
                    json!({"id":"42","username":if self.wrong_user {"bob"}else{"alice"},"acct":"alice","display_name":"앨리스","created_at":"2020-01-01T00:00:00Z"}),
                )
            }
            "/oauth/revoke" => {
                assert_eq!(body.unwrap()["token"], "fake-token");
                self.revocations.fetch_add(1, Ordering::SeqCst);
                Ok(json!({}))
            }
            _ if path.starts_with("/api/miauth/") && path.ends_with("/check") => {
                self.exchanges.fetch_add(1, Ordering::SeqCst);
                Ok(
                    json!({"ok":true,"token":"fake-token","user":{"id":"42","username":"alice","host":null,"name":"앨리스"}}),
                )
            }
            _ => panic!("Unexpected network path: {path}"),
        }
    }
    async fn token(
        &self,
        _: &str,
        _: &str,
        _: Credentials,
        code: &str,
        verifier: String,
    ) -> Result<String, Error> {
        assert_eq!(code, "approved");
        assert!(verifier.len() >= 43);
        self.exchanges.fetch_add(1, Ordering::SeqCst);
        Ok("fake-token".into())
    }
}
pub(crate) async fn state() -> State {
    let db = fixtures::database().await;
    db.ensure_signing_key().await.unwrap();
    let config =
        super::super::settings::Config::for_test(std::env::var("FEDKR_TEST_DATABASE_URL").unwrap());
    let signer = super::super::federation::http_signature::RsaHttpSigner::from_pem(
        format!("{}/actor#main-key", config.origin),
        &db.signing_key().await.unwrap(),
    )
    .unwrap();
    State {
        db,
        config,
        signer: Arc::new(signer),
        media: None,
    }
}
fn vault() -> Vault {
    Vault(XChaCha20Poly1305::new((&[7u8; 32]).into()))
}
fn fields(url: &str) -> (String, String) {
    let u = url::Url::parse(url).unwrap();
    let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    if let Some(csrf) = q.get("state") {
        return (csrf.clone(), String::new());
    }
    let callback = url::Url::parse(&q["callback"]).unwrap();
    (
        callback
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned(),
        u.path_segments().unwrap().next_back().unwrap().into(),
    )
}
async fn start(
    s: &State,
    f: &Fake,
    provider: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> (String, String) {
    fields(
        &begin_with(s, provider, &f.domain, nonce, session, &vault(), f, true)
            .await
            .unwrap(),
    )
}
async fn finish_flow(
    s: &State,
    f: &Fake,
    provider: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<SessionGrant, FlowError> {
    let (csrf, mi) = start(s, f, provider, nonce, session).await;
    finish_with(
        s,
        &csrf,
        if mi.is_empty() { "approved" } else { "" },
        &mi,
        nonce,
        session,
        &vault(),
        f,
    )
    .await
}
async fn clean(s: &State, f: &Fake, ids: &[Uuid]) {
    let mut conn = s.db.pool.get().await.unwrap();
    diesel::sql_query("DELETE FROM member_api_logins WHERE origin=$1")
        .bind::<diesel::sql_types::Text, _>(format!("https://{}", f.domain))
        .execute(&mut conn)
        .await
        .unwrap();
    diesel::sql_query("DELETE FROM member_oauth_clients WHERE origin=$1")
        .bind::<diesel::sql_types::Text, _>(format!("https://{}", f.domain))
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);
    fixtures::delete_members(&s.db, ids).await;
}

#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn additional_products_share_identity_and_client_without_expanding_scope() {
    let s = state().await;
    for product in ["akkoma", "gotosocial"] {
        let mut f = Fake::new();
        f.software = product.into();
        f.version = "0.19.0".into();
        let n = secret().unwrap();
        let a = finish_flow(&s, &f, product, &n, None).await.unwrap();
        let b = finish_flow(&s, &f, "mastodon", &n, None).await.unwrap();
        assert_eq!(a.member.id, b.member.id);
        assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 1);
        assert_eq!(AtomicUsize::load(&f.revocations, Ordering::SeqCst), 2);
        clean(&s, &f, &[a.member.id]).await;
    }
}

#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn incompatible_products_fail_before_app_registration() {
    let s = state().await;
    let mut f = Fake::new();
    f.software = "gotosocial".into();
    for version in ["0.18.3", "0.19.0-rc1", "unknown"] {
        f.version = version.into();
        assert_eq!(
            begin_with(
                &s,
                "gotosocial",
                &f.domain,
                &secret().unwrap(),
                None,
                &vault(),
                &f,
                true
            )
            .await,
            Err(Error::UnsupportedServer)
        );
    }
    assert_eq!(
        begin_with(
            &s,
            "akkoma",
            &f.domain,
            &secret().unwrap(),
            None,
            &vault(),
            &f,
            true
        )
        .await,
        Err(Error::UnsupportedServer)
    );
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 0);
    assert_eq!(AtomicUsize::load(&f.exchanges, Ordering::SeqCst), 0);
    clean(&s, &f, &[]).await;
}

#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn mastodon_login_is_one_shot_browser_bound_and_reuses_client() {
    let s = state().await;
    let f = Fake::new();
    let n = secret().unwrap();
    let (csrf, mi) = start(&s, &f, "mastodon", &n, None).await;
    assert!(finish_with(
        &s,
        &csrf,
        "approved",
        &mi,
        &secret().unwrap(),
        None,
        &vault(),
        &f
    )
    .await
    .is_err());
    assert_eq!(AtomicUsize::load(&f.exchanges, Ordering::SeqCst), 0);
    let a = finish_with(&s, &csrf, "approved", &mi, &n, None, &vault(), &f)
        .await
        .unwrap();
    assert!(
        finish_with(&s, &csrf, "approved", &mi, &n, None, &vault(), &f)
            .await
            .is_err()
    );
    let b = finish_flow(&s, &f, "mastodon", &n, None).await.unwrap();
    assert_eq!(a.member.id, b.member.id);
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 1);
    assert_eq!(AtomicUsize::load(&f.exchanges, Ordering::SeqCst), 2);
    assert_eq!(AtomicUsize::load(&f.revocations, Ordering::SeqCst), 2);
    let session = auth::get_session_details(&s.db, &b.token)
        .await
        .unwrap()
        .unwrap();
    assert!(session.federated_authenticated_at.is_some());
    clean(&s, &f, &[a.member.id]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn uncertain_or_concurrent_app_registration_never_duplicates_remote_write() {
    let s = state().await;
    let mut f = Fake::new();
    let n = secret().unwrap();
    f.fail_registration = true;
    for _ in 0..2 {
        assert!(
            begin_with(&s, "mastodon", &f.domain, &n, None, &vault(), &f, true)
                .await
                .is_err()
        );
    }
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 1);
    clean(&s, &f, &[]).await;
    let f = Fake::new();
    let v = vault();
    let h = f.domain.clone();
    let (a, b) = tokio::join!(
        begin_with(&s, "mastodon", &h, &n, None, &v, &f, true),
        begin_with(&s, "mastodon", &h, &n, None, &v, &f, true)
    );
    assert!(a.is_ok() || b.is_ok());
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 1);
    clean(&s, &f, &[]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn registration_gate_and_wrong_identity_fail_closed() {
    let s = state().await;
    let mut f = Fake::new();
    let n = secret().unwrap();
    assert!(matches!(
        begin_with(&s, "mastodon", &f.domain, &n, None, &vault(), &f, false).await,
        Err(Error::RegistrationDisabled)
    ));
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 0);
    f.wrong_user = true;
    assert!(finish_flow(&s, &f, "mastodon", &n, None).await.is_err());
    assert_eq!(AtomicUsize::load(&f.revocations, Ordering::SeqCst), 1);
    clean(&s, &f, &[]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn approved_api_cannot_assert_an_actor_on_another_host() {
    let s = state().await;
    let mut f = Fake::new();
    f.spoof_actor = true;
    let n = secret().unwrap();
    let url = begin_with(&s, "mastodon", &f.domain, &n, None, &vault(), &f, true)
        .await
        .unwrap();
    let (csrf, mi) = fields(&url);
    assert!(
        finish_with(&s, &csrf, "approved", &mi, &n, None, &vault(), &f)
            .await
            .is_err()
    );
    clean(&s, &f, &[]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn misskey_approval_links_account_without_remote_app_or_public_post() {
    let s = state().await;
    let f = Fake::new();
    let n = secret().unwrap();
    let owner = fixtures::member(&s.db).await;
    let session = auth::get_session_details(&s.db, &owner.token)
        .await
        .unwrap()
        .unwrap();
    let (csrf, mi) = start(&s, &f, "misskey", &n, Some(&session)).await;
    assert!(finish_with(&s, &csrf, "", &mi, &n, None, &vault(), &f)
        .await
        .is_err());
    let linked = finish_with(&s, &csrf, "", &mi, &n, Some(&session), &vault(), &f)
        .await
        .unwrap();
    assert_eq!(linked.member.id, owner.member.id);
    let login = finish_flow(&s, &f, "misskey", &n, None).await.unwrap();
    assert_eq!(login.member.id, owner.member.id);
    let other = fixtures::member(&s.db).await;
    let other_session = auth::get_session_details(&s.db, &other.token)
        .await
        .unwrap()
        .unwrap();
    assert!(finish_flow(&s, &f, "misskey", &n, Some(&other_session))
        .await
        .is_err());
    assert_eq!(AtomicUsize::load(&f.registrations, Ordering::SeqCst), 0);
    clean(&s, &f, &[owner.member.id, other.member.id]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn expired_request_and_revoked_session_cannot_complete() {
    let s = state().await;
    let f = Fake::new();
    let n = secret().unwrap();
    let (csrf, mi) = start(&s, &f, "misskey", &n, None).await;
    diesel::sql_query("UPDATE member_api_logins SET created_at=now()-interval '11 minutes',expires_at=now()-interval '1 minute' WHERE state_hash=$1")
        .bind::<diesel::sql_types::Binary,_>(hash(&csrf)).execute(&mut s.db.pool.get().await.unwrap()).await.unwrap();
    assert!(finish_with(&s, &csrf, "", &mi, &n, None, &vault(), &f)
        .await
        .is_err());
    let member = fixtures::member(&s.db).await;
    let session = auth::get_session_details(&s.db, &member.token)
        .await
        .unwrap()
        .unwrap();
    let (csrf, mi) = start(&s, &f, "misskey", &n, Some(&session)).await;
    s.db.revoke(&auth::token_hash(&member.token).unwrap())
        .await
        .unwrap();
    assert!(
        finish_with(&s, &csrf, "", &mi, &n, Some(&session), &vault(), &f)
            .await
            .is_err()
    );
    clean(&s, &f, &[member.member.id]).await;
}
#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn api_approval_reuses_legacy_member_and_preserves_ban() {
    let s = state().await;
    let f = Fake::new();
    let n = secret().unwrap();
    let member = fixtures::member(&s.db).await;
    diesel::insert_into(claims::table)
        .values((
            claims::member_id.eq(member.member.id),
            claims::handle.eq(f.handle()),
        ))
        .execute(&mut s.db.pool.get().await.unwrap())
        .await
        .unwrap();
    let login = finish_flow(&s, &f, "misskey", &n, None).await.unwrap();
    assert_eq!(login.member.id, member.member.id);
    let actor = claims::table
        .find(member.member.id)
        .select(claims::actor_url)
        .first::<Option<String>>(&mut s.db.pool.get().await.unwrap())
        .await
        .unwrap();
    assert_eq!(actor, Some(f.actor()));
    fixtures::ban(&s.db, member.member.id, true).await;
    assert!(finish_flow(&s, &f, "misskey", &n, None).await.is_err());
    diesel::delete(claims::table.find(member.member.id))
        .execute(&mut s.db.pool.get().await.unwrap())
        .await
        .unwrap();
    clean(&s, &f, &[member.member.id]).await;
}

#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn public_post_and_api_proof_share_identity_and_withdraw_cancels_pending_approval() {
    use crate::backend::flow;
    let s = state().await;
    let mut f = Fake::new();
    // The existing AP proof helper deliberately uses this origin for its Note.
    f.domain = "social.example.com".into();
    let n = secret().unwrap();
    let actor = ResolvedActor {
        id: f.actor(),
        handle: f.handle(),
        name: Some("앨리스".into()),
        published: None,
        outbox: format!("{}/outbox", f.actor()),
        profile_url: None,
        media: Default::default(),
    };
    let issued = flow::begin_challenge(&s.db, &actor, &n, None)
        .await
        .unwrap();
    let at = s.db.challenge(issued.id).await.unwrap().unwrap().created_at;
    let proof = flow::tests::proof(&actor, &issued.code, at).await;
    let original = flow::complete_challenge(&s.db, issued.id, &n, &issued.code, None, &proof)
        .await
        .unwrap();
    let api = finish_flow(&s, &f, "misskey", &n, None).await.unwrap();
    assert_eq!(api.member.id, original.member.id);
    let (csrf, mi) = start(&s, &f, "misskey", &n, None).await;
    let session = auth::get_session_details(&s.db, &api.token)
        .await
        .unwrap()
        .unwrap();
    s.db.withdraw_member(&session).await.unwrap();
    assert!(finish_with(&s, &csrf, "", &mi, &n, None, &vault(), &f)
        .await
        .is_err());
    fixtures::delete_challenges(&s.db, &[&f.handle()]).await;
    clean(&s, &f, &[]).await;
}

#[tokio::test]
#[ignore = "isolated FEDKR_TEST_DATABASE_URL"]
async fn stale_session_cannot_attach_new_api_identity() {
    let s = state().await;
    let f = Fake::new();
    let n = secret().unwrap();
    let owner = fixtures::member(&s.db).await;
    let session = auth::get_session_details(&s.db, &owner.token)
        .await
        .unwrap()
        .unwrap();
    fixtures::age_session(&s.db, session.id).await;
    assert!(finish_flow(&s, &f, "misskey", &n, Some(&session))
        .await
        .is_err());
    clean(&s, &f, &[owner.member.id]).await;
}
