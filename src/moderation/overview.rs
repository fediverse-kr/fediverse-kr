use super::{
    api,
    pages::timestamp,
    workers::{api as workers_api, WorkerOverview},
    ReportPage, ReportSummary,
};
use crate::Route;
use dioxus::prelude::*;

#[derive(Clone, Debug, PartialEq)]
enum OverviewData<T> {
    Loading,
    Ready(T),
    Failed,
}

fn report_reason(value: &str) -> &'static str {
    match value {
        "spam" => "스팸",
        "abuse" => "괴롭힘·욕설",
        "offtopic" => "주제와 무관",
        _ => "기타",
    }
}

#[component]
pub fn Moderation() -> Element {
    let access = use_server_future(api::access)?;
    if !matches!(access(), Some(Ok(true))) {
        return rsx! { main { id: "content", class: "membership-page wrap", h1 { "접근할 수 없어요" } p { "관리자 계정으로 로그인해 주세요." } Link { to: Route::Account {}, "내 계정" } } };
    }
    rsx! { AdminDashboard {} }
}

#[component]
fn AdminDashboard() -> Element {
    let reports = use_server_future(|| api::reports("pending".into(), 0))?;
    let operations = use_server_future(workers_api::overview)?;
    let closures = use_server_future(workers_api::closures)?;
    let peers = use_server_future(workers_api::peers)?;
    let report_data = match reports() {
        Some(Ok(data)) => OverviewData::Ready(data),
        Some(Err(_)) => OverviewData::Failed,
        None => OverviewData::Loading,
    };
    let operation_data = match operations() {
        Some(Ok(data)) => OverviewData::Ready(data),
        Some(Err(_)) => OverviewData::Failed,
        None => OverviewData::Loading,
    };

    rsx! {
        document::Title { "운영 개요 — fediverse.kr" }
        super::layout::BackofficePage {
            section: super::layout::BackofficeSection::Overview,
            title: "운영 개요".to_string(),
            description: "신고를 검토하고, 오래 응답이 없거나 새로 발견한 서버를 확인하세요.".to_string(),
            nav { class:"backoffice-jump", aria_label:"검토할 항목",
                a { href:"#pending-reports", "신고" }
                a { href:"#closure-review", "종료 추정" }
                a { href:"#peer-review", "등록 후보" }
                a { href:"#worker-status", "수집 현황" }
            }
            OverviewContent { reports: report_data, operations: operation_data,
                ClosurePanel { rows: closures().and_then(Result::ok) }
                PeerPanel { initial: peers().and_then(Result::ok) }
            }
        }
    }
}

#[component]
fn OverviewContent(
    reports: OverviewData<ReportPage>,
    operations: OverviewData<WorkerOverview>,
    children: Element,
) -> Element {
    rsx! {
        div { class: "backoffice-overview",
            RecentReports { data: reports }
            {children}
            OperationSummary { data: operations }
        }
    }
}

#[component]
fn ClosurePanel(rows: Option<Vec<super::workers::ClosureReview>>) -> Element {
    rsx! {
        section { id:"closure-review", class:"backoffice-panel backoffice-review", aria_label:"서비스 종료 추정",
            div { class:"backoffice-panel-heading",
                div { p {class:"backoffice-kicker", "직접 확인 필요"} h2 { "서비스 종료 추정" } }
                Link {class:"text-link",to:Route::ModerationSites {},"서버 목록"}
            }
            p {class:"backoffice-panel-note", "마지막 정상 응답 뒤 14일 이상 연결에 실패한 서버예요. 차단되거나 점검이 끊긴 서버는 제외해요. 자동으로 종료 처리하지 않아요."}
            match rows {
                None=>rsx!{p {class:"backoffice-state is-error",role:"alert","점검 기록을 불러오지 못했어요."}},
                Some(list) if list.is_empty()=>rsx!{p {class:"backoffice-state is-empty","종료가 의심되는 서버가 없어요."}},
                Some(list)=>rsx!{
                    ul {class:"backoffice-review-list",
                        for row in list {
                            li {key:"{row.site_id}",
                                div {
                                    h3 { "{row.domain}" }
                                    p { "NodeInfo 연결 실패 {row.failures}회 · HTTP 응답 없음" }
                                    small { "마지막 정상 {timestamp(&row.last_good)}" br {} "실패 관측 {timestamp(&row.started)} ~ {timestamp(&row.latest)}" }
                                }
                                Link {class:"text-link",to:Route::ModerationSite {id:row.site_id},"서버 상세"}
                            }
                        }
                    }
                    p {class:"backoffice-panel-note", "연결이 끊긴 지 오래된 순으로 최대 50곳까지 표시해요."}
                },
            }
        }
    }
}

#[component]
fn PeerPanel(initial: Option<super::workers::PeerReview>) -> Element {
    let mut result = use_signal(|| initial);
    let mut busy = use_signal(|| false);
    let ready = use_context::<Signal<bool>>()();
    rsx! {
        section {id:"peer-review",class:"backoffice-panel backoffice-review",aria_label:"등록 후보",
            div {class:"backoffice-panel-heading",
                div {p {class:"backoffice-kicker", "ap.fediverse.kr · 공개 연합 목록"} h2 { "한글이 있는 미등록 서버" }}
                button { r#type:"button",disabled:busy() || !ready,
                    onclick:move |_| {
                        if busy() {return;}
                        busy.set(true);
                        spawn(async move {result.set(workers_api::check_peer().await.ok());busy.set(false);});
                    },
                    if busy() {"확인 중…"} else {"다음 서버 확인"}
                }
            }
            p {class:"backoffice-panel-note", "공개된 서버 이름과 설명만 확인해요. 15분에 한 곳씩 확인하며 자동으로 등록하지 않아요."}
            div {aria_live:"polite",aria_busy:busy(),
                if let Some(view)=result() {
                    if view.failed {p {class:"backoffice-state is-error", "연합 목록이나 서버에 연결하지 못했어요. 잠시 후 다시 확인해 주세요."}}
                    if let Some(at)=view.source_at {
                        p { class:"backoffice-source", "목록 조회 {timestamp(&at)} · 확인 {view.checked}곳 · 확인 불가 {view.unavailable}곳 · 남은 서버 {view.remaining}곳" }
                        if view.matches.is_empty() && !view.failed {p {class:"backoffice-state is-empty", "확인한 서버 중 한글이 있는 미등록 서버가 없어요."}}
                        ul {class:"backoffice-review-list",
                            for row in view.matches {
                                li {key:"{row.domain}",
                                    div {
                                        h3 {"{row.domain}"}
                                        p {"{row.field} · {row.excerpt}"}
                                        small {"NodeInfo · {timestamp(&row.checked_at)}"}
                                    }
                                    a {class:"text-link",href:"https://{row.domain}/.well-known/nodeinfo",target:"_blank",rel:"noreferrer noopener", "출처 보기 ↗"}
                                }
                            }
                        }
                    } else if !view.failed {p {class:"backoffice-state is-empty", "아직 조회하지 않았어요. ‘다음 서버 확인’을 누르면 공개 연합 목록을 불러와요."}}
                    if view.cooling {p {class:"backoffice-panel-note", "마지막 요청 후 15분 동안은 저장된 결과를 보여 드려요."}}
                } else {p {class:"backoffice-state is-error",role:"alert","등록 후보를 불러오지 못했어요. 잠시 후 다시 시도해 주세요."}}
            }
        }
    }
}

#[component]
fn RecentReports(data: OverviewData<ReportPage>) -> Element {
    rsx! {
        section { id:"pending-reports", class: "backoffice-panel backoffice-overview-reports", aria_label: "최근 미처리 신고",
            div { class: "backoffice-panel-heading",
                div {
                    p { class: "backoffice-kicker", "검토 대기" }
                    h2 { "최근 미처리 신고" }
                }
                a { class: "text-link", href: Route::ModerationReports {}.to_string(), "신고 목록 전체 보기" }
            }
            p { class: "backoffice-panel-note", "최근 5건까지 표시해요. 이전 신고는 전체 목록에서 볼 수 있어요." }
            match data {
                OverviewData::Loading => rsx! { p { class: "backoffice-state", role: "status", "미처리 신고를 불러오고 있습니다." } },
                OverviewData::Failed => rsx! {
                    p { class: "backoffice-state is-error", role: "alert", "미처리 신고를 불러오지 못했습니다. 신고 목록에서 다시 확인해 주세요." }
                },
                OverviewData::Ready(data) if data.reports.is_empty() => rsx! {
                    p { class: "backoffice-state is-empty", "검토할 신고가 없어요." }
                },
                OverviewData::Ready(data) => rsx! {
                    ul { class: "backoffice-report-sample",
                        for report in data.reports.into_iter().take(5) {
                            ReportRow { report }
                        }
                    }
                },
            }
        }
    }
}

#[component]
fn ReportRow(report: ReportSummary) -> Element {
    let href = Route::ModerationReport {
        id: report.id.clone(),
    }
    .to_string();
    let domain = report.domain.as_deref().unwrap_or("연결된 서버 없음");
    rsx! {
        li { key: "{report.id}", "data-overview-report": "true",
            div { class: "backoffice-report-copy",
                p { class: "backoffice-report-meta",
                    span { "{report_reason(&report.reason)}" }
                    time { datetime: report.created_at.clone(), "{timestamp(&report.created_at)}" }
                }
                h3 { a { href, "{domain}" } }
                p { class: "backoffice-report-excerpt", "{report.excerpt}" }
            }
            a { class: "text-link", href: Route::ModerationReport { id: report.id }.to_string(), "검토" }
        }
    }
}

#[component]
fn OperationSummary(data: OverviewData<WorkerOverview>) -> Element {
    rsx! {
        section { id:"worker-status", class: "backoffice-panel backoffice-overview-operations backoffice-review", aria_label: "수집 작업 상태",
            div { class: "backoffice-panel-heading",
                div {
                    p { class: "backoffice-kicker", "수집 작업" }
                    h2 { "작업 현황" }
                }
                a { class: "text-link", href: Route::ModerationWorkers {}.to_string(), "작업 현황 자세히 보기" }
            }
            match data {
                OverviewData::Loading => rsx! { p { class: "backoffice-state", role: "status", "작업 현황을 불러오고 있습니다." } },
                OverviewData::Failed => rsx! {
                    p { class: "backoffice-state is-error", role: "alert", "작업 현황을 불러오지 못했습니다. 작업 현황에서 다시 확인해 주세요." }
                },
                OverviewData::Ready(data) => {
                    let attention = data.job_issues_total.saturating_add(data.site_issues_total);
                    rsx! {
                        p { class: "backoffice-snapshot", "조회 시각 " time { datetime: data.captured_at.clone(), "{timestamp(&data.captured_at)}" } }
                        dl { class: "backoffice-operation-facts",
                            div { dt { "확인 필요" } dd { "{attention}건" } }
                            div { dt { "실행 대기" } dd { "{data.queue.ready}건" } }
                            div { dt { "실행 중" } dd { "{data.queue.running}건" } }
                            div { dt { "중단" } dd { "{data.queue.dead}건" } }
                        }
                        p { class: "backoffice-panel-note", "작업 기록 기준이에요. 작업이 끝났어도 상대 서버에서 정보를 받지 못할 수 있어요." }
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moderation::workers::QueueSummary;

    fn report(index: usize) -> ReportSummary {
        ReportSummary {
            id: format!("report-{index}"),
            status: "pending".into(),
            reason: "spam".into(),
            domain: Some(format!("server-{index}.example")),
            reporter_name: None,
            excerpt: format!("excerpt {index}"),
            created_at: "2026-09-21T00:00:00Z".into(),
        }
    }

    fn workers() -> WorkerOverview {
        WorkerOverview {
            captured_at: "2026-09-21T00:00:00Z".into(),
            queue: QueueSummary {
                ready: 2,
                running: 1,
                ..Default::default()
            },
            job_issues_total: 2,
            job_issues: vec![],
            site_issues_total: 3,
            site_issues: vec![],
        }
    }

    fn render(
        reports: OverviewData<ReportPage>,
        operations: OverviewData<WorkerOverview>,
    ) -> String {
        let mut dom = VirtualDom::new_with_props(
            OverviewContent,
            OverviewContentProps {
                reports,
                operations,
                children: rsx! {},
            },
        );
        dom.rebuild_in_place();
        dioxus::ssr::render(&dom)
    }

    #[test]
    fn overview_limits_report_sample_and_keeps_partial_empty_error_states_honest() {
        let reports = ReportPage {
            reports: (1..=6).map(report).collect(),
            page: 0,
            has_next: true,
        };
        let html = render(OverviewData::Ready(reports), OverviewData::Failed);
        assert_eq!(html.matches("data-overview-report").count(), 5, "{html}");
        assert!(!html.contains("server-6.example"), "{html}");
        assert!(html.contains("작업 현황을 불러오지 못했습니다"), "{html}");
        assert!(
            !html.contains("미처리 신고 5건"),
            "sample size must not be presented as a total: {html}"
        );

        let html = render(
            OverviewData::Ready(ReportPage {
                reports: vec![],
                page: 0,
                has_next: false,
            }),
            OverviewData::Ready(workers()),
        );
        assert!(html.contains("검토할 신고가 없어요"), "{html}");
        assert!(html.contains("확인 필요</dt><dd>5건"), "{html}");
        assert!(html.contains("실행 대기</dt><dd>2건"), "{html}");
        assert!(html.contains("실행 중</dt><dd>1건"), "{html}");

        let html = render(OverviewData::Loading, OverviewData::Ready(workers()));
        assert!(html.contains("미처리 신고를 불러오고 있습니다"), "{html}");
        assert!(html.contains("확인 필요</dt><dd>5건"), "{html}");
    }
}
