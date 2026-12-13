//! Durable News/Ping delivery for directory registration and health events.
//! The database owns visibility, leases, ordering, and idempotency.
use super::{db::Database, social};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

const IDLE_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub(crate) struct DeliveryLease {
    pub(crate) id: Uuid,
    pub(crate) lease_token: Uuid,
}

#[derive(Clone, Debug)]
pub(crate) struct Delivery {
    pub(crate) channel: String,
    pub(crate) event_type: String,
    pub(crate) domain: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryResult {
    Sent,
    Retryable,
    Permanent,
}

pub(crate) async fn run(db: Database, mut stop: watch::Receiver<bool>) {
    while !*stop.borrow() {
        let news = social::enabled(social::Bot::News);
        let ping = social::enabled(social::Bot::Ping);
        if !news && !ping {
            if wait(&mut stop, IDLE_WAIT).await {
                return;
            }
            continue;
        }

        let lease = match db.claim_alert_delivery(news, ping).await {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                if wait(&mut stop, Duration::from_secs(5)).await {
                    return;
                }
                continue;
            }
            Err(_) => return,
        };
        let delivery = match db.prepare_alert_delivery(&lease).await {
            Ok(Some(delivery)) => delivery,
            Ok(None) => continue,
            Err(_) => {
                let _ = db
                    .finish_alert_delivery(&lease, DeliveryResult::Retryable)
                    .await;
                continue;
            }
        };
        let key = format!("directory-alert-{}", lease.id.simple());
        let Some(text) = message(&delivery.event_type, &delivery.domain) else {
            let _ = db
                .finish_alert_delivery(&lease, DeliveryResult::Permanent)
                .await;
            continue;
        };
        let bot = match delivery.channel.as_str() {
            "news" => social::Bot::News,
            "ping" => social::Bot::Ping,
            _ => {
                let _ = db
                    .finish_alert_delivery(&lease, DeliveryResult::Permanent)
                    .await;
                continue;
            }
        };
        let outcome = match social::send(bot, None, &text, &key).await {
            Ok(_) => DeliveryResult::Sent,
            Err(error) if error.retryable() => DeliveryResult::Retryable,
            Err(_) => DeliveryResult::Permanent,
        };
        let _ = db.finish_alert_delivery(&lease, outcome).await;
    }
}

pub(super) fn message(event_type: &str, domain: &str) -> Option<String> {
    // Domains are canonicalized before entering directory_sites. Keep all other
    // mutable public fields out of bot text, so an owner cannot inject an @.
    if domain.chars().any(|ch| ch == '@' || ch.is_control()) {
        return None;
    }
    Some(match event_type {
        "registered" => format!("새 서버가 공개 목록에 등록됐어요: {domain}"),
        "changed" => format!("공개 서버 정보가 변경됐어요: {domain}"),
        "outage" => format!("🔴 {domain} · fediverse.kr에서 접속할 수 없어요."),
        "recovery" => format!("🟢 {domain} · fediverse.kr에서 다시 접속할 수 있어요."),
        _ => return None,
    })
}

async fn wait(stop: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = stop.changed() => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_concise_and_never_add_mentions() {
        for kind in ["registered", "changed", "outage", "recovery"] {
            let text = message(kind, "example.org").unwrap();
            assert!(!text.contains('@'), "{text}");
            assert!(text.contains("example.org"), "{text}");
        }
        assert!(message("changed", "bad@example.org").is_none());
    }

    #[test]
    fn delivery_key_is_stable_for_the_same_outbox_id() {
        let id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
        assert_eq!(
            format!("directory-alert-{}", id.simple()),
            "directory-alert-00000000000000000000000000000123"
        );
    }
}
