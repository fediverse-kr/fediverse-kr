//! Durable News/Ping delivery for server, software and health events.
//! The database owns visibility, leases, ordering, and idempotency.
use super::{db::Database, social};
use chrono::{DateTime, FixedOffset, Utc};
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
    pub(crate) subject: String,
    pub(crate) outage_started_at: Option<DateTime<Utc>>,
    pub(crate) recovered_at: Option<DateTime<Utc>>,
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
        let Some(text) = delivery.message() else {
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

impl Delivery {
    pub(crate) fn message(&self) -> Option<String> {
        message(
            &self.event_type,
            &self.subject,
            self.outage_started_at,
            self.recovered_at,
        )
    }
}

fn message(
    event_type: &str,
    subject: &str,
    outage: Option<DateTime<Utc>>,
    recovery: Option<DateTime<Utc>>,
) -> Option<String> {
    // Only a canonical server domain or software identifier, never editable copy.
    if subject.is_empty() || subject.chars().any(|ch| ch == '@' || ch.is_control()) {
        return None;
    }
    let time = |at: DateTime<Utc>| {
        at.with_timezone(&FixedOffset::east_opt(9 * 3600).expect("KST offset"))
            .format("%H:%M")
            .to_string()
    };
    Some(match event_type {
        "registered" => format!("새 서버가 공개 목록에 등록됐어요: {subject}"),
        "policy" => format!("서버 가입 정책이 바뀌었어요: {subject}"),
        "signup_open" => format!("서버가 가입 신청을 받기 시작했어요: {subject}"),
        "signup_closed" => format!("서버가 가입 신청을 닫았어요: {subject}"),
        "closed" => format!("서버 운영 종료: {subject}"),
        "reopened" => format!("서버 운영 재개: {subject}"),
        "software_registered" => format!("새 소프트웨어가 등록됐어요: {subject}"),
        "software_discontinued" => format!("소프트웨어 개발 중단: {subject}"),
        "software_resumed" => format!("소프트웨어 개발 재개: {subject}"),
        "outage" => format!(
            "🔴 {subject}에 접속할 수 없어요.\n{} 접속 불가 확인",
            time(outage?)
        ),
        "recovery" => {
            let recovered = format!("{} 복구 확인", time(recovery?));
            let timeline = match outage {
                Some(at) => format!("{} 접속 불가 확인 → {recovered}", time(at)),
                None => recovered,
            };
            format!("🟢 {subject}에 다시 접속할 수 있어요.\n{timeline}")
        }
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
        for kind in [
            "registered",
            "policy",
            "signup_open",
            "signup_closed",
            "closed",
            "reopened",
            "outage",
            "recovery",
        ] {
            let at = Some(Utc::now());
            let text = message(kind, "example.org", at, at).unwrap();
            assert!(!text.contains('@'), "{text}");
            assert!(text.contains("example.org"), "{text}");
        }
        assert!(message("software_registered", "bad@example.org", None, None).is_none());
        assert!(message("changed", "example.org", None, None).is_none());
    }

    #[test]
    fn delivery_key_is_stable_for_the_same_outbox_id() {
        let id = Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap();
        assert_eq!(
            format!("directory-alert-{}", id.simple()),
            "directory-alert-00000000000000000000000000000123"
        );
    }

    #[test]
    fn ping_uses_the_approved_two_line_copy() {
        let stamp = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        let text = |kind, down, up| message(kind, "example.social", down, up);
        let down = stamp("2026-12-14T05:10:00Z");
        let up = stamp("2026-12-14T05:45:00Z");
        assert_eq!(
            text("outage", down, None).unwrap(),
            "🔴 example.social에 접속할 수 없어요.\n14:10 접속 불가 확인"
        );
        assert_eq!(
            text("recovery", down, up).unwrap(),
            "🟢 example.social에 다시 접속할 수 있어요.\n14:10 접속 불가 확인 → 14:45 복구 확인"
        );
        assert_eq!(
            text("recovery", None, up).unwrap(),
            "🟢 example.social에 다시 접속할 수 있어요.\n14:45 복구 확인"
        );
        assert_eq!(
            text(
                "recovery",
                stamp("2026-12-14T14:59:00Z"),
                stamp("2026-12-14T15:04:00Z")
            )
            .unwrap(),
            "🟢 example.social에 다시 접속할 수 있어요.\n23:59 접속 불가 확인 → 00:04 복구 확인"
        );
        assert!(text("outage", None, None).is_none());
        assert!(text("recovery", down, None).is_none());
    }
}
