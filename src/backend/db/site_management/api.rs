use super::super::schema::{
    directory_observations as observations, member_linked_accounts as accounts,
};
use super::*;
use crate::backend::site_management::api_verification::{Candidate, Family, VerifiedApi};
use chrono::{DateTime, Utc};
#[cfg(test)]
mod tests;

#[derive(Queryable)]
struct Linked {
    actor_url: String,
    handle: String,
    verified_at: DateTime<Utc>,
}
async fn candidate(
    conn: &mut AsyncPgConnection,
    session: &AuthenticatedSession,
    account_id: Uuid,
    domain: &str,
) -> Result<(Candidate, OwnerRow), Error> {
    // Member lock serializes unlink/reverification; do not disclose a private
    // site or take its lock until this account belongs to the caller.
    let linked = accounts::table
        .find(account_id)
        .filter(accounts::member_id.eq(session.member.id))
        .filter(accounts::provider.eq_any(["activitypub_post", "mastodon_oauth", "misskey_miauth"]))
        .select((accounts::actor_url, accounts::handle, accounts::verified_at))
        .first::<Linked>(conn)
        .await
        .optional()?
        .ok_or(Error::ApiNotOwner)?;
    let handle = crate::backend::federation::webfinger::AccountHandle::parse(&linked.handle)
        .map_err(|_| Error::ApiNotOwner)?;
    let actor = crate::backend::federation::transport::safe_url(&linked.actor_url)
        .map_err(|_| Error::ApiNotOwner)?;
    if domain != handle.domain && Some(domain) != actor.domain() {
        return Err(Error::ApiNotOwner);
    }
    let row = locked_site(conn, domain).await?;
    if row.owner_method.as_deref() == Some("dns") {
        return Err(Error::DnsPriority);
    }
    let software = observations::table
        .find(row.site_id)
        .select(observations::software)
        .first::<Option<String>>(conn)
        .await
        .optional()?
        .ok_or(Error::ApiUnsupported)?
        .unwrap_or_default();
    Ok((
        Candidate {
            member_id: session.member.id,
            session_id: session.id,
            account_id,
            actor_url: linked.actor_url,
            handle: linked.handle,
            verified_at: linked.verified_at,
            site_id: row.site_id,
            domain: domain.to_owned(),
            revision: row.revision,
            family: Family::parse(&software)?,
        },
        row,
    ))
}
impl Database {
    pub(crate) async fn api_owner_candidate(
        &self,
        session: &AuthenticatedSession,
        account_id: Uuid,
        domain: &str,
    ) -> Result<Candidate, Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                Ok(candidate(conn, session, account_id, domain).await?.0)
            })
            .await
    }
    pub(crate) async fn claim_site_api(
        &self,
        session: &AuthenticatedSession,
        proof: &VerifiedApi,
    ) -> Result<(), Error> {
        let mut conn = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        (&mut *conn)
            .transaction(async move |conn| {
                authorize_action(conn, session, true).await?;
                let prior = proof.candidate();
                if prior.member_id != session.member.id || prior.session_id != session.id {
                    return Err(Error::ApiNotOwner);
                }
                let (current, row) =
                    candidate(conn, session, prior.account_id, &prior.domain).await?;
                if current != *prior {
                    return Err(Error::Conflict);
                }
                audit(conn, &row, session.member.id, "api_claim").await?;
                set_owner(conn, row.site_id, Some((session.member.id, "api"))).await?;
                // Pending DNS proofs retain priority and may supersede this claim.
                Ok(())
            })
            .await
    }
}
