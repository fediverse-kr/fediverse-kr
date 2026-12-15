//! One-time direct-message login. The bot proves delivery to a resolved actor;
//! successful completion reuses the existing atomic member/session transaction.
use super::{
    api_login,
    auth::{self, AuthenticatedSession, SessionGrant},
    config::State,
    db::StoreError,
    federation::{transport::safe_url, ResolvedActor},
    flow::FlowError,
    social::{self, Bot},
};
use chrono::{DateTime, Duration, Utc};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

pub(super) const CODE_LIFETIME: Duration = Duration::minutes(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Disabled,
    InvalidHandle,
    InvalidChallenge,
    Expired,
    RateLimited,
    AlreadyLinked,
    Unauthenticated,
    Delivery,
    Unavailable,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "지금은 DM 로그인을 사용할 수 없어요.",
            Self::InvalidHandle => "연합 계정 주소를 확인해 주세요.",
            Self::InvalidChallenge => "인증 요청이나 코드를 확인할 수 없어요. 다시 시작해 주세요.",
            Self::Expired => "인증 코드의 유효 시간이 지났어요. 새 코드를 받아 주세요.",
            Self::RateLimited => "시도가 많습니다. 잠시 후 다시 시도해 주세요.",
            Self::AlreadyLinked => "이미 다른 회원에게 연결된 계정입니다.",
            Self::Unauthenticated => "다시 로그인해 주세요.",
            Self::Delivery => "인증 메시지를 보내지 못했어요. 잠시 후 다시 시도해 주세요.",
            Self::Unavailable => "로그인을 처리하지 못했어요. 잠시 후 다시 시도해 주세요.",
        })
    }
}
impl std::error::Error for Error {}
impl From<StoreError> for Error {
    fn from(_: StoreError) -> Self {
        Self::Unavailable
    }
}
impl From<FlowError> for Error {
    fn from(error: FlowError) -> Self {
        match error {
            FlowError::InvalidChallenge => Self::InvalidChallenge,
            FlowError::Expired => Self::Expired,
            FlowError::RateLimited => Self::RateLimited,
            FlowError::AlreadyLinked => Self::AlreadyLinked,
            FlowError::Unauthenticated => Self::Unauthenticated,
            _ => Self::Unavailable,
        }
    }
}

pub struct IssuedChallenge {
    pub id: Uuid,
    pub handle: String,
    pub expires_at: DateTime<Utc>,
}
impl fmt::Debug for IssuedChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedChallenge")
            .field("id", &self.id)
            .field("handle", &self.handle)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

fn digits(code: &str) -> Option<[u8; 9]> {
    if code.len() > 64 {
        return None;
    }
    let mut digits = [0; 9];
    let mut i = 0;
    for c in code.bytes() {
        if c.is_ascii_whitespace() || c == b'-' {
            continue;
        }
        if !c.is_ascii_digit() || i == digits.len() {
            return None;
        }
        digits[i] = c;
        i += 1;
    }
    (i == digits.len()).then_some(digits)
}

// Only a hash of the random browser secret is persisted. Bind it to this
// request so a database snapshot alone cannot be used to test short PINs.
fn hash_code(id: Uuid, nonce: &str, code: &str) -> Result<Vec<u8>, Error> {
    Ok(Sha256::new()
        .chain_update(b"fedkr-dm:v2\0")
        .chain_update(id.as_bytes())
        .chain_update(nonce.as_bytes())
        .chain_update(digits(code).ok_or(Error::InvalidChallenge)?)
        .finalize()
        .to_vec())
}

fn new_code() -> Result<String, Error> {
    let mut code = String::with_capacity(11);
    let mut count = 0;
    while count < 9 {
        let mut bytes = [0; 12];
        OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| Error::Unavailable)?;
        // Exactly 25 equally likely values per decimal digit.
        for byte in bytes.into_iter().filter(|b| *b < 250) {
            if matches!(count, 3 | 6) {
                code.push('-');
            }
            code.push(char::from(b'0' + byte % 10));
            count += 1;
            if count == 9 {
                break;
            }
        }
    }
    Ok(code)
}

fn message(code: &str) -> String {
    format!(
        "fediverse.kr 로그인 코드입니다.\n코드: {code}\n5분 안에 입력하세요. 다른 사람에게 알려 주지 마세요.\n본인이 요청하지 않았다면 이 메시지를 무시해 주세요."
    )
}

fn delivery_key(id: Uuid) -> String {
    format!("fedkr-dm-login-{id}")
}

fn validate_actor(actor: &ResolvedActor) -> Result<(), Error> {
    let id = safe_url(&actor.id).map_err(|_| Error::InvalidHandle)?;
    let outbox = safe_url(&actor.outbox).map_err(|_| Error::InvalidHandle)?;
    let handle = super::federation::webfinger::AccountHandle::parse(&actor.handle)
        .map_err(|_| Error::InvalidHandle)?;
    if id.as_str() != actor.id
        || outbox.as_str() != actor.outbox
        || id.origin() != outbox.origin()
        || handle.display() != actor.handle
        || actor.handle.len() > 512
        || actor.id.len() > 2048
        || actor.outbox.len() > 2048
    {
        return Err(Error::InvalidHandle);
    }
    if let Some(profile) = &actor.profile_url {
        if profile.len() > 2048 || safe_url(profile).is_err() {
            return Err(Error::InvalidHandle);
        }
    }
    Ok(())
}

pub async fn begin(
    state: &State,
    actor: &ResolvedActor,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<IssuedChallenge, Error> {
    if !social::enabled(Bot::Auth) {
        return Err(Error::Disabled);
    }
    let browser_hash = auth::token_hash(nonce).ok_or(Error::InvalidChallenge)?;
    validate_actor(actor)?;
    if session.is_some_and(|session| session.expires_at <= Utc::now()) {
        return Err(Error::Unauthenticated);
    }
    let id = Uuid::new_v4();
    let code = new_code()?;
    let created_at = Utc::now();
    let expires_at = created_at + CODE_LIFETIME;
    state
        .db
        .create_dm_login(
            id,
            actor,
            &browser_hash,
            &hash_code(id, nonce, &code)?,
            created_at,
            expires_at,
            session,
        )
        .await?;
    if social::send(
        Bot::Auth,
        Some((&actor.handle, &actor.id)),
        &message(&code),
        &delivery_key(id),
    )
    .await
    .is_err()
    {
        // A failed/uncertain delivery must not leave a usable code behind.
        let _ = state.db.cancel_dm_login(id).await;
        return Err(Error::Delivery);
    }
    Ok(IssuedChallenge {
        id,
        handle: actor.handle.clone(),
        expires_at,
    })
}

pub async fn finish(
    state: &State,
    id: Uuid,
    code: &str,
    nonce: &str,
    session: Option<&AuthenticatedSession>,
) -> Result<SessionGrant, Error> {
    if auth::token_hash(nonce).is_none() {
        return Err(Error::InvalidChallenge);
    }
    let claimed = state
        .db
        .claim_dm_login(id, nonce, &hash_code(id, nonce, code)?, session)
        .await
        .map_err(Error::from)?;
    let grant = api_login::complete_dm(state, claimed.pending, claimed.actor, nonce, session)
        .await
        .map_err(Error::from)?;
    // The API-login row is the authoritative one-shot transaction. This
    // marker is only for bounded cleanup and operator visibility.
    let _ = state.db.mark_dm_login_consumed(id).await;
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn dm_code_binds_browser_counts_attempts_and_grants_one_session() {
        use crate::backend::db::fixtures;
        let state = api_login::integration_tests::state().await;
        let db = &state.db;
        let nonce = api_login::secret().unwrap();
        let mut a = actor();
        let marker = Uuid::new_v4().simple().to_string();
        a.id = format!("https://social.example.org/users/{marker}");
        a.handle = format!("@{marker}@social.example.org");
        let code = "001-002-003".to_string();
        for destroy in [true, false] {
            let id = Uuid::new_v4();
            let now = Utc::now();
            db.create_dm_login(
                id,
                &a,
                &api_login::hash(&nonce),
                &hash_code(id, &nonce, &code).unwrap(),
                now,
                now + CODE_LIFETIME,
                None,
            )
            .await
            .unwrap();
            assert!(
                finish(&state, id, &code, &api_login::secret().unwrap(), None)
                    .await
                    .is_err()
            );
            assert_eq!(db.dm_login_attempts(id).await.unwrap(), Some(0));
            for n in 1..=if destroy { 5 } else { 1 } {
                assert!(finish(&state, id, "001002004", &nonce, None).await.is_err());
                assert_eq!(db.dm_login_attempts(id).await.unwrap(), Some(n));
            }
            if destroy {
                assert!(matches!(
                    finish(&state, id, &code, &nonce, None).await,
                    Err(Error::RateLimited)
                ));
            } else {
                let (one, two) = tokio::join!(
                    finish(&state, id, "001002003", &nonce, None),
                    finish(&state, id, &code, &nonce, None)
                );
                assert_ne!(one.is_ok(), two.is_ok());
                let grant = one.or(two).unwrap();
                let session = auth::get_session_details(db, &grant.token)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(session.member.id, grant.member.id);
                assert!(finish(&state, id, &code, &nonce, None).await.is_err());
                fixtures::delete_members(db, &[grant.member.id]).await;
            }
            db.cancel_dm_login(id).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated FEDKR_TEST_DATABASE_URL"]
    async fn dm_code_reissue_does_not_reset_actor_budget_or_expiry() {
        let state = api_login::integration_tests::state().await;
        let mut a = actor();
        a.id = format!("https://social.example.org/users/{}", Uuid::new_v4());
        for attempt in 0..=11 {
            let nonce = api_login::secret().unwrap();
            let id = Uuid::new_v4();
            let now = Utc::now() - Duration::minutes(if attempt == 0 { 6 } else { 0 });
            state
                .db
                .create_dm_login(
                    id,
                    &a,
                    &api_login::hash(&nonce),
                    &hash_code(id, &nonce, "001-002-003").unwrap(),
                    now,
                    now + CODE_LIFETIME,
                    None,
                )
                .await
                .unwrap();
            let input = if attempt == 0 || attempt == 11 {
                "001002003"
            } else {
                "001002004"
            };
            let result = finish(&state, id, input, &nonce, None).await.err();
            assert_eq!(
                result,
                Some(match attempt {
                    0 => Error::Expired,
                    11 => Error::RateLimited,
                    _ => Error::InvalidChallenge,
                })
            );
            state.db.cancel_dm_login(id).await.unwrap();
        }
    }

    fn actor() -> ResolvedActor {
        ResolvedActor {
            id: "https://social.example.org/users/alice".into(),
            handle: "@alice@social.example.org".into(),
            name: Some("앨리스".into()),
            published: None,
            outbox: "https://social.example.org/users/alice/outbox".into(),
            profile_url: Some("https://social.example.org/@alice".into()),
            media: Default::default(),
        }
    }

    #[test]
    fn dm_codes_are_random_opaque_and_strictly_formatted() {
        let first = new_code().unwrap();
        let second = new_code().unwrap();
        assert!(digits(&first).is_some() && digits(&second).is_some());
        assert_eq!(
            first.split('-').map(str::len).collect::<Vec<_>>(),
            vec![3, 3, 3]
        );
        let id = Uuid::new_v4();
        let nonce = api_login::secret().unwrap();
        let digest = hash_code(id, &nonce, "001002003").unwrap();
        assert_eq!(digest.len(), 32);
        assert_eq!(hash_code(id, &nonce, " 001-002 003\n").unwrap(), digest);
        assert_ne!(
            hash_code(Uuid::new_v4(), &nonce, "001002003").unwrap(),
            digest
        );
        assert_ne!(
            hash_code(id, &api_login::secret().unwrap(), "001002003").unwrap(),
            digest
        );
        for bad in ["00100200", "0010020034", "00l002003", "００１００２００３"] {
            assert!(digits(bad).is_none());
        }
        for invalid in [
            "fedkr-dm-",
            "fedkr-dm-0123456789abcdef",
            "fedkr-dm-0123456789abcdef0123456789ABCDEf",
            "fedkr-proof-0123456789abcdef0123456789abcdef",
        ] {
            assert!(digits(invalid).is_none(), "accepted {invalid}");
        }
    }

    #[test]
    fn dm_message_has_no_recipient_mention_and_delivery_key_is_stable_ascii() {
        let id = Uuid::nil();
        let code = "001-002-003";
        let text = message(code);
        assert!(!text.contains('@'));
        assert!(text.contains(code) && text.contains("5분"));
        assert_eq!(
            delivery_key(id),
            "fedkr-dm-login-00000000-0000-0000-0000-000000000000"
        );
        assert!(delivery_key(id).is_ascii());
    }

    #[test]
    fn resolved_actor_must_keep_canonical_handle_and_same_origin_outbox() {
        assert!(validate_actor(&actor()).is_ok());
        let mut wrong_handle = actor();
        wrong_handle.handle = "@alice@@other.example".into();
        assert_eq!(validate_actor(&wrong_handle), Err(Error::InvalidHandle));
        let mut wrong_outbox = actor();
        wrong_outbox.outbox = "https://other.example.org/users/alice/outbox".into();
        assert_eq!(validate_actor(&wrong_outbox), Err(Error::InvalidHandle));
    }
}
