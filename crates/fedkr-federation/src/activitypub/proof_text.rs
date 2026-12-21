//! Authentication inspects text nodes, not HTML serialization, link
//! destinations, image descriptions or generated Markdown decorations.
use html2text::{config, render::TrivialDecorator, Element};

use super::{contains_code, parse_bounded, FederationError};

// A short sequence of tags can allocate far more than an equally long run
// of text. Charge potential elements against one document at an estimated
// 256 bytes each, independently of the text length. No HTML substring scan
// or prefix truncation: an incomplete proof is not a completed miss.
const MAX_TAG_STARTS: usize = ap_core::MAX_DOCUMENT_BYTES / 256;

pub(super) async fn matches(content: &str, code: &str) -> Result<bool, FederationError> {
    if !content.contains(['<', '&']) {
        return Ok(contains_code(content, code));
    }
    let content = content.to_owned();
    let code = code.to_owned();
    parse_bounded(move || Ok(contains_code(&visible_text(&content)?, &code))).await
}

pub(super) fn visible_text(content: &str) -> Result<String, FederationError> {
    if content.match_indices('<').nth(MAX_TAG_STARTS).is_some() {
        return Err(FederationError::ScanLimitReached);
    }
    let parser = config::with_decorator(TrivialDecorator::new())
        .unicode_strikeout(false)
        .raw_mode(true)
        .no_link_wrapping();
    let Ok(dom) = parser.parse_html(content.as_bytes()) else {
        return Err(FederationError::InvalidActivityDocument);
    };

    // Never visit a hidden subtree. In particular, HTML attributes (including
    // alt/title) are not proof. Treat inline CSS as opaque; don't implement a
    // browser's CSS cascade here. Unrelated siblings remain usable.
    let mut pending = vec![dom.document.clone()];
    while let Some(parent) = pending.pop() {
        let mut children = parent.children.borrow_mut();
        children.retain(|node| {
            if let Element { name, attrs, .. } = &node.data {
                if matches!(
                    name.local.as_ref(),
                    "head"
                        | "script"
                        | "style"
                        | "template"
                        | "noscript"
                        | "svg"
                        | "math"
                        | "object"
                        | "iframe"
                        | "embed"
                        | "audio"
                        | "video"
                        | "canvas"
                        | "img"
                        | "input"
                        | "textarea"
                        | "select"
                        | "button"
                        | "title"
                ) || attrs
                    .borrow()
                    .iter()
                    .any(|attr| match attr.name.local.as_ref() {
                        "hidden" | "inert" => true,
                        "aria-hidden" => attr.value.trim().eq_ignore_ascii_case("true"),
                        "style" => !attr.value.trim().is_empty(),
                        "class" => attr.value.split_ascii_whitespace().any(|name| {
                            matches!(name, "invisible" | "hidden" | "visually-hidden" | "sr-only")
                        }),
                        _ => false,
                    })
                {
                    return false;
                }
                // Strip presentation-only attributes (including spans in
                // tables) and link targets before converting text.
                attrs.borrow_mut().clear();
                pending.push(node.clone());
            }
            true
        });
    }
    // Do not introduce a line break in the middle of a challenge.
    parser
        .dom_to_render_tree(&dom)
        .and_then(|tree| parser.render_to_string(tree, content.len().max(80)))
        .map_err(|_| FederationError::InvalidActivityDocument)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "FED-AB234-CDE56-FGH78";

    #[tokio::test]
    async fn reads_surrounding_text_entities_and_inline_formatting_without_decoration() {
        let html = format!("<h3>인증합니다</h3><small>강아지</small><p>🙂 <s>{CODE}</s> 끝!</p>");
        assert!(matches(&html, CODE).await.unwrap());
        assert!(!visible_text(&html).unwrap().contains('\u{336}'));
        for body in [
            format!("앞문장: <del>{CODE}</del> 입니다!"),
            format!("<span style='color:#fff'>참고</span><strong>{CODE}</strong>"),
            format!("<span aria-hidden='true'>추가</span><custom-emoji></custom-emoji><p>{CODE}</p>"),
            "제 코드: <span>FED-AB</span><b>234-CDE56</b>&#45;FGH78 입니다.".into(),
            format!("\n<p hidden>다른 내용</p><p>다른 문장 <a href='https://example.com'>{CODE}</a>.</p>"),
            format!("{} {CODE}", "가".repeat(100_000)),
            format!("<p>{} &amp; 인증: <strong>{CODE}</strong></p>", "가".repeat(100_000)),
        ] {
            assert!(matches(&body, CODE).await.unwrap(), "missed {} bytes", body.len());
        }
    }

    #[tokio::test]
    async fn exhausted_html_budget_is_not_a_completed_miss() {
        let html = "<br>".repeat(MAX_TAG_STARTS + 1);
        assert_eq!(
            matches(&html, CODE).await,
            Err(FederationError::ScanLimitReached)
        );
    }

    #[tokio::test]
    async fn hidden_markup_attributes_and_longer_tokens_are_not_proof() {
        for body in [
            format!("<img alt='{CODE}' src='https://example.org/image.png'>"),
            format!("<a href='https://example.org/{CODE}'>link</a>"),
            format!("<script>{CODE}</script><p>visible</p>"),
            format!("<style>{CODE}</style><!-- {CODE} -->"),
            format!("<template><p>{CODE}</p></template>"),
            format!("<span aria-hidden='TRUE'>{CODE}</span>"),
            format!("<small style='display:none'>{CODE}</small>"),
            format!("<div hidden><strong>{CODE}</strong></div>"),
            format!("<span class='invisible'>{CODE}</span>"),
            format!("prefix<em>{CODE}</em>suffix"),
            format!("{}<br>{}", &CODE[..7], &CODE[7..]),
        ] {
            assert!(!matches(&body, CODE).await.unwrap(), "accepted {body}");
        }
    }
}
