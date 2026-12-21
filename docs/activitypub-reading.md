# ActivityPub 공개 글로 계정 소유 확인하기

fediverse.kr에서 사용자가 `@alice@social.example`을 자신의 계정이라고 밝히면, 사이트는 일회용 문구를 발급한다. 사용자가 그 계정으로 문구를 공개 게시하면 서버가 작성자, 수신자, 작성 시각과 본문을 직접 확인한다. 프로필을 찾았다는 사실만으로는 로그인할 수 없다.

1. **WebFinger**는 계정 주소로 프로필 문서(Actor)의 URL을 찾는 절차다. 프로필 주소가 계정의 도메인과 다른 경우도 있다.
2. **Actor**는 계정의 고유 주소, 사용자명, 글 목록(`outbox`) 주소를 제공한다. 신원 확인에는 WebFinger로 찾은 원본을 쓴다.
3. **outbox**는 글이나 활동의 목록이다. 첫 응답이 목록의 입구뿐이면 [`first`](https://www.w3.org/TR/activitystreams-vocabulary/#dfn-first)로 첫 페이지를 찾고, 다음 페이지는 `next`로 찾는다. 글 작성 활동(`Create`)과 그 안의 글(`Note`)은 서로 다른 객체다.
4. 글의 **공개 수신자**는 `Note` 자신의 `to` 또는 `cc`에서 찾는다. 글을 확인해도 세션을 만들기 전에는 같은 브라우저에 발급한 인증 요청을 DB에서 한 번만 소비해야 한다.

## 문서 하나만 받아도 읽을 수 있어야 한다

다음은 가상의 **완전한 글 한 건**이다. `@context`는 문서 안에서 쓰는 이름과 주소의 대응표다. 첫 주소는 ActivityStreams 2.0(AS2)의 표준 용어를, 두 번째 정의는 이 문서에서만 쓰는 `stream` 접두사를 지정한다.

```json
{
  "@context": [
    "https://www.w3.org/ns/activitystreams",
    {"stream": "https://www.w3.org/ns/activitystreams#"}
  ],
  "id": "https://social.example/notes/42",
  "type": "Note",
  "attributedTo": "https://social.example/users/alice",
  "to": "stream:Public",
  "published": "2026-12-21T01:02:03Z",
  "content": "<p>예시 공개 글입니다.</p>"
}
```

이 글의 수신자는 `https://www.w3.org/ns/activitystreams#Public`이다. 표준 `as:Public`, `Public`과 같은 공개 대상이다. 예시에는 발급된 인증 문구가 없으므로 인증은 실패한다.

- **URL로 새로 받은 문서**는 매번 독립적으로 해석한다. 직전 목록에만 `stream`이 있었는데 별도 URL의 글에서 `stream:Public`을 썼다면 공개로 간주하지 않는다.
- **같은 문서의 내장 객체**는 기본적으로 바깥 문맥을 상속한다. `items` 또는 `orderedItems`의 표준 속성 정의에 `"@context": null`이 있으면 그 목록에서 상속을 끊는다. 각 내장 글은 자체 AS2 컨텍스트가 필요하다. 별도 URL을 가리키는 참조는 그 주소에서 새로 읽는다.
- **발행 시** 최상위 `Create`와 내장된 `Note` 모두에 표준 컨텍스트를 넣는다. 글을 단독으로 제공할 때 바깥 활동이 필요하지 않다. 이 라이브러리가 URL에 글을 게시하거나 호스팅하는 것은 아니다.

## 재현 방법

Rust와 Cargo가 있는 환경에서 저장소 루트에서 실행한다. 처음에는 의존성 다운로드가 필요할 수 있다. 아래 두 검사는 가짜 전송을 사용하며 DB, 운영 키나 연합 계정이 필요 없다.

```sh
cargo test --locked -p ap-core -p fedkr-federation --all-targets
cargo test --locked -p fedkr-federation --features publish --all-targets
```

**실제 서버 조회는 별도로 선택한다.** WSL이나 Linux에서 접근이 허용된 공개 계정 하나로 실행한다. 다음 예시는 공개 프로젝트 계정이다.

```sh
FEDKR_PUBLIC_ACCOUNT=fedify@hollo.social cargo test --locked -p fedkr-federation --lib public_read_smoke -- --ignored --nocapture
```

[공개 조회 검사](../crates/fedkr-federation/src/public_read.rs)는 서명 없는 HTTPS GET만 보낸다. 같은 출처의 NodeInfo 조회 최대 2회, WebFinger 1회, Actor 1회, outbox와 첫 페이지 최대 2회다. 전체 기한은 45초다. 기본 검사는 글 링크를 열지 않는다. 다음 페이지, 컨텍스트, 미디어는 받지 않는다. 운영 키·토큰·DB·인증 문구를 쓰지 않으며 가입, 게시, 계정 소유 확인, 실제 로그인을 수행하지 않는다.

- `nodeinfo=MissingLink`: 지원하는 메타데이터 링크를 찾지 못했다. 계정 조회는 계속한다.
- `webfinger=ok` → `actor=ok` → `outbox=ok` → `page=ok`: 마지막으로 성공한 단계 다음이 실패 지점이다. `HttpStatus(401)`은 비서명 요청이 거절됐다는 뜻이다. 원인이나 서명 요청 성공 여부까지 알 수는 없다.
- `page_link=http` → `UnsafeUrl`: 받은 링크가 HTTP다. 같은 도메인이어도 요청하거나 HTTPS로 고쳐 쓰지 않는다. 제공 서버는 외부 기준 주소와 프록시 설정을 확인하고 `first`·`next`를 처음부터 HTTPS로 내려야 한다.
- `PageCycle`: 페이지를 가져오려고 보니 이미 요청한 주소다. 같은 주소를 다시 요청하지 않는다. 응답의 `id`가 같다는 이유만으로 쿼리가 다른 페이지까지 막지는 않는다. 글 수나 공개범위는 알 수 없다.
- `items`는 받은 한 페이지의 전체 항목 수, `links`는 그중 주소로만 제공된 항목 수다. `inline_own_notes`는 목록 안에 본문 객체가 들어 있고 작성자가 일치한 Note 수, `inline_public_notes`는 그중 공개 수신자가 확인된 수다. 링크만 있는 목록에서 두 값이 0인 것은 글이 없다는 뜻이 아니다. 로그인 검색의 10개 제한과 다르다. `next=true`는 링크가 있다는 뜻이지 다음 페이지에 접속했다는 뜻이 아니다.

목록에서 한 건만 더 확인하려면 위 명령 앞에 `FEDKR_PUBLIC_ITEM=1`을 붙인다. 첫 항목을 1로 세며, 현재 페이지의 처음 30개 중 하나만 고를 수 있다. 같은 출처의 활동과 그 안의 글을 최대 한 번씩 더 받는다(총 최대 8 GET). 공유한 글의 원문까지 따라가지는 않는다. `references`는 선택한 항목을 읽기 위해 따라간 주소 수다. `public=true`는 공개 수신자 확인, `published=true`는 해석 가능한 과거 또는 현재 시각, `content=true`는 문자열 본문 필드가 있다는 뜻이다. 인증 문구나 유효 시간은 검사하지 않는다.

### 실제 응답 관찰 기록 · 2026-12-21

한 서버에서 공개 계정 하나를 조회한 결과다. 제품 전체에 대한 판정이나 배포 버전의 로그인 성공 기록이 아니다. 글 내용과 인증 문구는 보관하지 않았다.

| 서버 | NodeInfo | 서명 없는 HTTPS GET 결과 |
| --- | --- | --- |
| hollo.social | 2.1 (Hollo) | 첫 페이지 40개 중 본인 Note 15개, 공개 15개. 목록 속성의 문맥 초기화를 지원한 뒤 성공 |
| misskey.io | 2.1 (Misskey) | 첫 페이지 20개 중 본인 Note 16개, 공개 16개 |
| w3c.social | 2.0 (Mastodon) | 첫 페이지 20개 중 본인 Note 9개, 공개 9개. 부가 컨텍스트가 있는 프로필도 처리 |
| mastodon.social | 2.0 (Mastodon) | WebFinger 성공, Actor 요청 401 |
| pixelfed.social | 2.0 (Pixelfed) | Actor 성공, outbox 요청 401 |
| dev-fedi.chomu.dev | 지원 링크 없음 | Actor와 outbox 성공, HTTP `first`를 요청 전에 거부. 별도로 확인한 공개 이슈의 글 주소는 302였으며 따라가지 않음 |
| ap.fediverse.kr | 2.1 (Akkoma) | WebFinger·Actor·outbox 통과. `/outbox`의 `first`는 `/outbox?page=true`. 그 주소도 항목 없이 같은 `first`를 돌려줘 `PageCycle`에서 중단. 별도로 공개 상태 목록에서 얻은 원문 주소 1건은 HTTP 200으로 Note를 반환했다. ID·작성자 일치, `to`에 공개 수신자 확인. 이 조회는 원격 응답 필드만 대조했으며 자동 인증 경로가 아니다. |

별도로 소유자가 지정한 두 서버를 같은 방식으로 검사했다. 계정 주소와 글 ID는 기록하지 않는다.

- Misskey (NodeInfo 2.1): 글과 공유가 각각 10개로, 내장된 글 1건은 추가 요청 없이 작성자와 공개 수신자를 확인했다.
- NyatiLake (NodeInfo 2.1): 20개 모두 활동 주소였다. 작성 활동 1건을 같은 출처에서 조회하자 그 안에 공개 글이 있었다. 로그인 검색은 기본적으로 첫 10개 활동까지만 검사한다.

## 코드 경계

| 위치 | 책임 |
| --- | --- |
| [ap-core](../crates/ap-core/README.md) | 네트워크 없이 바이트와 미디어 타입을 받아 `Document`와 `Node` 뷰를 만든다. 앱·DB·런타임·서명·인증 코드에 의존하지 않는다. |
| [전송](../crates/fedkr-federation/src/transport.rs) · [조회 예산](../crates/fedkr-federation/src/fetch_budget.rs) | 원본 바이트, 요청 URL과 Content-Type을 유지한다. HTTPS, 공개 IP 확인과 DNS 고정, 리디렉션·프록시 차단, 요청별 제한, 서명 GET, 한 작업 안의 중복 방지. |
| [계정 조회와 검증](../crates/fedkr-federation/src/activitypub.rs) · [후보 탐색](../crates/fedkr-federation/src/proof_fallback.rs) | WebFinger로 확인한 계정에서 출발한다. Actor·페이지·Create·Note·별도 조회한 후보를 같은 판독기로 읽고, 그 결과만으로 검증한다. |
| [회원 서버 함수](../src/membership/api.rs) | Dioxus의 기존 요청 헤더 추출을 유지한다. 연합·API·DM 인증의 브라우저 쿠키 읽기와 갱신을 공유한다. 세션과 일회성 챌린지 소비는 앱이 담당한다. |

`ap-core`는 별도로 빌드할 수 있지만 아직 배포용 API는 아니다. `original()`은 알려지지 않은 타입·필드와 언어 표기를 포함한 원본 JSON이고, `root()`는 지원하는 범위만 정규화한 읽기 뷰다. 원본 바이트를 다시 만들어 서명을 확인하지 않는다. `property()`와 서비스 어댑터는 현재 `serde_json::Value`를 쓴다. 다른 SNS나 봇에서 실제로 쓸 때 전송과 페이지 순회 부분을 별도 클라이언트로 떼고, 일반 목적의 공개 타입과 설정을 확정한다.

## 지원하는 표현

- AP 요청은 `application/activity+json`과 AS2 프로필이 붙은 `application/ld+json`을 함께 제시한다. 두 형식은 표준 컨텍스트가 생략되어도 읽는다. 프로필 없는 JSON-LD나 일반 JSON은 명시적인 AS2 컨텍스트가 있어야 한다. 잘못된 프로필, 빠진 Content-Type, 중복된 Content-Type, 중복 JSON 키는 거부한다. WebFinger와 native API는 별도의 일반 JSON 경로다.
- [컨텍스트 해석](../crates/ap-core/src/context.rs)은 지원하는 AS2 어휘를 내장하고, 인라인 정의를 [Oxigraph JSON-LD](https://docs.rs/oxjsonld/0.2.8/oxjsonld/)로 해석한다. 위치별 임시 식별자가 있는 **어휘만** 처리기에 넘긴다. 원문 전체를 RDF 그래프로 합치면 같은 ID의 다른 글 조각이 하나가 되거나 빈 목록이 사라질 수 있다. 처리기에 원격 컨텍스트 주소, 글 본문, 계정 식별자를 요청 대상으로 주지 않는다.
- 선언은 배열 순서대로 처리하며 내장 객체에 상속한다. 자식 정의는 형제나 별도 GET으로 이어지지 않는다. `@id`, `@type`, 전체 IRI, 접두사, 속성 별칭, 단일 값·배열, 컬렉션의 `@list`·`@set`, 일부 `@value` 표현을 지원한다. 빈 목록과 `first`가 같이 있으면 페이지를 먼저 확인한다. 목록이 생략된 경우 `totalItems: 0`이 명시돼야 빈 목록으로 인정한다. `orderedItems`와 `items`가 한 객체에 공존하거나 같은 속성이 여러 키로 나타나면 임의로 고르지 않는다.
- `to`와 `cc`에서 `Public`, `as:Public`, 전체 Public IRI와 동등한 식별자를 인식한다. 단순 문자열 별칭에는 `@id` 강제 변환이 따라오지 않는다. `@value` 리터럴이나 단순히 `/Public`으로 끝나는 주소는 수신자가 아니다. Create가 공개라는 이유로 내부 Note도 공개라고 간주하지 않는다.
- **컨텍스트 다운로드는 0회**다. AS2의 HTTPS·과거 HTTP 식별자는 내장 어휘로 읽는다. 다른 원격 주소는 `unresolved_contexts()`로 보고할 뿐, 주소를 미리 등록할 필요가 없다. 계정·목록·글에 낯선 확장이 있어도 표준 필드를 읽는다. 원격 정의만으로 해석되는 별칭은 작성자나 공개 수신자의 증거가 아니다. 확장 서명 검증도 하지 않는다.
- 인라인에서 핵심 어휘의 뜻을 바꾸거나, 지원하지 않는 문맥 초기화·`@import`·기본 주소·역방향·범위별 컨텍스트를 지정하면 해석을 중단할 수 있다. 이 구현은 임의의 JSON-LD 처리기가 아니다. [한도·확장성 점검](federation-limits.md)에 남은 미지원 사례와 관측 근거를 구분했다.

## 인증과 자원 제한

1. WebFinger와 Actor를 다시 확인한다. ID·사용자명·타입을 대조하고 같은 출처의 정규 HTTPS 주소만 조회한다. outbox에서 Create 작성자를 먼저 확인하며, 다른 사람의 Create나 재공유는 인증하지 않는다.
2. Note의 단일 작성자, 원본 ID, 공개 수신자, 발급 시각 이후이며 현재보다 늦지 않은 작성 시각, 보이는 본문의 정확한 코드 경계를 확인한다. 다른 문장이나 서식이 있어도 코드를 찾는다. [HTML 판독](../crates/fedkr-federation/src/activitypub/proof_text.rs)은 속성·주석·스크립트·숨김 요소를 건너뛰며 취소선을 유니코드 문자로 바꾸지 않는다. AP의 비표준 `text`만으로 인증하지 않는다. native API의 `text`는 후보를 찾는 데에만 쓴다.
3. 정상적으로 탐색을 마치고 글을 찾지 못했을 때만 [대체 경로](public-proof-fallback.md)를 쓴다. 모호한 문서, 핵심 어휘 충돌, 페이지 순환, 권한 오류 또는 예산 초과를 미발견으로 바꾸지 않는다. 후보도 AP 원문을 다시 조회하고 같은 ID·작성자·본문 검사를 통과해야 한다.

| 단위 | 한도와 동작 |
| --- | --- |
| 응답 | AP 한 문서 8 MiB, 한 작업의 AP 응답 합계 32 MiB. WebFinger·native API 응답은 각각 256 KiB. 미디어 제한은 별도다. |
| 탐색 | Actor 1개, 입구 포함 3페이지, 최근 활동 10개, 활동마다 Create와 Note 참조 최대 1회씩, 대체 후보 최대 3개. AP GET은 기본 최대 27개 URL이며, 같은 URL은 작업 안에서 재사용한다. 페이지 순환은 중단한다. |
| 시간 | 요청 10초, 계정 확인 20초, 공개글 인증 30초. 대체 경로는 인증 기한 안에서 최대 12초다. |
| 처리 비용 | JSON 깊이 127, 구조 이벤트 524,288개, 인라인 어휘의 의존 사슬 32단계. 확장·문맥 복사 비용은 문서별 32 MiB 상당의 추정 예산을 적용한다. 실제 프로세스 메모리 상한은 아니다. AP 문서와 인증글 HTML은 합쳐서 최대 3개를 동시에 해석한다. HTML은 [본문 길이와 구조 비용을 구분한다](federation-limits.md). |

[클라이언트](../crates/fedkr-federation/src/lib.rs)의 `with_recent_item_limit(NonZeroU8)`로 최근 항목 수 N을 정한다. fediverse.kr은 10이다. 재공유도 한 항목이므로 본인 글 10건을 보장하지 않는다. 본문이 목록에 들어 있으면 추가 조회하지 않고 일치하는 즉시 끝낸다. 대체 API에도 같은 한도를 적용한다. 진단용 `FEDKR_PUBLIC_ITEM`은 별도다.

[URI 쿼리](https://www.rfc-editor.org/rfc/rfc3986.html#section-3.4)는 요청 대상을 식별하는 일부다. 같은 목록이라도 `/outbox`와 `/outbox?page=true`는 서로 다른 내용을 반환할 수 있으므로 한 번씩 열 수 있다. 같은 페이지 주소가 반복되면 다시 요청하지 않는다.

## NodeInfo와 앱 경계

[NodeInfo 규격](https://nodeinfo.diaspora.software/protocol.html)의 2.1·2.0 발견과 해석을 [공통 모듈](../crates/fedkr-federation/src/nodeinfo.rs)에서 제공한다. 높은 버전의 링크를 우선하고, 누락된 통계와 0을 구분한다. [크롤러](../src/backend/crawler.rs)는 검증한 외부 HTTPS 링크를 허용하고, [API 로그인](../src/backend/api_login.rs)은 선택한 서버와 같은 출처이고 쿼리가 없는 링크만 허용한다. NodeInfo는 서버가 직접 보고한 메타데이터이지 계정 소유 증거가 아니다.

이 서비스는 디렉터리이므로 자체 NodeInfo 엔드포인트를 새로 광고하거나 서비스 회원 수를 연합 서버 통계로 공개하지 않는다. 서버 간 프로토콜을 Dioxus RPC로 바꾸지 않는다. 단일 발행·서명 GET과 호환용 빈 inbox는 [AP 서버 간 수신·배달](https://www.w3.org/TR/activitypub/#server-to-server-interactions)을 구현한 것이 아니다.

### 서버 소개

[NodeInfo](https://nodeinfo.diaspora.software/)의 `metadata`는 자유 형식이다. [FEP-0151](https://fediverse.codeberg.page/fep/fep/0151/)은 널리 쓰이는 `nodeName`과 `nodeDescription`을 소개하지만, 모든 서버에 이 필드가 있다는 보장은 없다. 소개 한 줄을 얻기 위해 모든 API를 탐색하지 않는다.

1. 상태 확인에서 이미 받은 `metadata.nodeDescription`을 먼저 쓴다. 값이 있으면 추가 요청이 없다.
2. 없으면 보고된 소프트웨어와 호환되는 [공개 API](../src/backend/crawler/description_api.rs) 하나를 선택한다. [Mastodon](https://docs.joinmastodon.org/methods/instance/) 계열은 `GET /api/v2/instance`의 `description`을 쓴다. 404·405·501일 때만 [v1](https://docs.joinmastodon.org/entities/V1_Instance/)의 `short_description`, 없으면 같은 응답의 `description`을 쓴다. [Misskey](https://api-doc.misskey.io/api-7253844) 계열은 `POST /api/meta`에 `{"detail":false}`를 보내고 `description`을 읽는다. 토큰과 리디렉션은 쓰지 않는다.
3. 지원하는 API나 소개가 없으면 홈페이지 `head`에서 [og:description](https://ogp.me/) → [meta name="description"](https://html.spec.whatwg.org/multipage/semantics.html#meta-description) 순서로 확인한다. 다른 출처로 이동한 페이지와 본문·스크립트는 소개로 쓰지 않는다. 이미지 갱신도 예정돼 있으면 같은 응답을 공유한다.

등록 미리보기는 NodeInfo까지만 읽는다. 등록 때 소개를 얻지 못했다면 첫 정상 점검에서 보완한다. 이후 [워커](../src/backend/crawler/details.rs)는 운영자가 직접 적은 소개가 없고 마지막 시도로부터 24시간이 지난 경우만 다시 확인한다. 기존 서버의 첫 조회 시각은 마이그레이션 후 24시간에 걸쳐 분산한다. 정상 30분·장애 5분의 상태 점검과 이미지 갱신은 별도다. 추가 작업은 기존 수집 기한 안에서 끝내며 장애 판정에 영향을 주지 않는다.

요청 제한·시간 초과·잘못된 응답 등에서는 연쇄 요청을 멈춘다. 수집 실패와 필드 누락은 기존 소개를 보존하고, 명시적으로 빈 값이 오고 대체 소개도 없을 때만 지운다. [저장](../src/backend/db/directory.rs) 직전에 운영자 편집과 다음 시각을 다시 확인하며 새 값이 다를 때만 소개를 바꾼다.

## 의존성과 검증

- [ap-core](../crates/ap-core/Cargo.toml)와 [fedkr-federation](../crates/fedkr-federation/Cargo.toml)은 `MIT OR Apache-2.0`이며 아직 공개 패키지로 발행하지 않는다. `oxjsonld 0.2.8`과 `oxrdf 0.3.6`의 허용 라이선스와 [고지 원본](licenses/supplemental.json)을 기록했다. 외부 컨텍스트 파일이나 타 제품 구현을 복제하지 않았다.
- 후보 검토 시 `json-ld 0.21.4`의 전이 의존성에 현 정책에서 허용하지 않는 MPL이 있었고, `0.23.0`의 후보 그래프는 유지보수 중단 권고를 통과하지 못했다. 이를 위해 [정책](dependency-policy.md)을 완화하지 않았다.
- [오프라인 테스트](../crates/ap-core/tests/reading.rs)는 미디어 타입·별칭·명시적 IRI·중복·목록·비용을 검증한다. [연합 테스트](../crates/fedkr-federation/src/activitypub.rs)와 [대체 경로 테스트](../crates/fedkr-federation/src/proof_fallback_tests.rs)는 가짜 전송을 사용한다. [발행기](../crates/fedkr-federation/src/publication.rs)의 Create/Note도 발송 없이 같은 판독기로 읽는다.
- [기여 검사](github-contributions.md)에서 웹·서버·기능별 테스트와 라이선스를 확인한다. 기본 테스트에서는 외부 연합 서버나 운영 회원 데이터를 사용하지 않는다. 서명 없는 공개 조회는 위 명령으로 별도 실행한다.

## 참고 규격과 호환성 자료

| 우선순위 | 원문 | 확인할 내용 |
| --- | --- | --- |
| 1 | ActivityPub [§3.2 객체 조회](https://www.w3.org/TR/activitypub/#retrieving-objects) · [§5.6 공개 수신자](https://www.w3.org/TR/activitypub/#public-addressing) · [outbox](https://www.w3.org/TR/activitypub/#outbox) | 요청 헤더, Public의 세 표기, 컬렉션과 개별 항목의 관계 |
| 2 | [ActivityStreams Core §2.1](https://www.w3.org/TR/activitystreams-core/#jsonld) · [Vocabulary](https://www.w3.org/TR/activitystreams-vocabulary/) · [실제 컨텍스트 JSON](https://www.w3.org/ns/activitystreams.jsonld) | AS2에서의 생략·확장·재정의 제한과 각 속성의 실제 매핑 |
| 3 | [JSON-LD 1.1 §4.1](https://www.w3.org/TR/json-ld11/#scoped-contexts) · 처리 알고리즘 [§4.1](https://www.w3.org/TR/json-ld11-api/#context-processing-algorithm), [§5.1](https://www.w3.org/TR/json-ld11-api/#expansion-algorithm), [§5.2](https://www.w3.org/TR/json-ld11-api/#iri-expansion), [값 확장](https://www.w3.org/TR/json-ld11-api/#value-expansion) | 순서, 중첩, 속성·타입별 범위, IRI와 문자열의 구분. AS2가 참조하는 1.0과 달리 1.1 기능 전체를 지원하겠다는 뜻은 아님 |
| 4 | [로더 §9.4](https://www.w3.org/TR/json-ld11-api/#remote-document-and-context-retrieval) · [W3C 테스트 목록](https://w3c.github.io/json-ld-api/tests/) | 로더 경계와 예상 출력의 근거. 외부 테스트를 통째로 편입하지 않음 |
| 5 | [Fedify 어휘 예시](https://fedify.dev/manual/vocab) · [Fedify 변경 기록](https://fedify.dev/changelog) · [Mastodon 확장 문서](https://docs.joinmastodon.org/spec/activitypub/) | 실제 형식과 확장 컨텍스트 후보 조사용. 타 제품 구현이나 지원 범위를 그대로 따르지 않음 |
