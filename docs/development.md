# 로컬에서 실행하기

프로젝트 루트에서 시작합니다. [Linux 도구 준비](dependency-policy.md)를 마친 뒤 `cargo fetch --locked`로 의존성을 받습니다. 화면을 실행할 때는 `Cargo.toml`의 Dioxus와 같은 버전의 `dx`를 사용합니다. Cargo 검사에는 `dx`가 필요 없습니다.

## 화면만 보기

```sh
cargo install dioxus-cli --version 0.7.10 --locked --root "$HOME/.local/fedkr-dx"
"$HOME/.local/fedkr-dx/bin/dx" serve --web --fullstack true --bin fediversekr2 --addr 127.0.0.1 --port 12239 --open false --interactive false --locked
```

`http://127.0.0.1:12239`를 엽니다. DB가 **미설정**일 때만 예시를 보여 줍니다. 이때 `/healthz`는 200, `/readyz`는 503입니다. 설정한 DB의 연결 실패를 예시로 숨기지 않습니다. `.env`는 자동으로 읽지 않습니다.

## 어디를 수정하나요?

| 기능 | 시작할 파일이나 디렉터리 |
| --- | --- |
| 홈과 공통 메뉴 | [portal.rs](../src/portal.rs), [landing.rs](../src/landing.rs) |
| 연합우주 예시 | [공통 화면](../src/social_demo.rs), [장면과 설명](../src/explainer/) |
| 서버와 소프트웨어 | [디렉터리](../src/directory/) |
| 계정과 관리 | [회원](../src/membership/), [운영 도구](../src/moderation/) |
| 저장과 백그라운드 작업 | [DB](../src/backend/db/), [마이그레이션](../migrations/diesel/), [워커](../src/backend/runtime.rs) |

## 데이터가 필요한 경우

Linux 테스트에는 [격리 PostgreSQL](dependency-policy.md)을 사용합니다. 기존 Windows 개발 환경은 PostgreSQL 17 도구를 준비한 뒤 다음 명령을 사용합니다.

```powershell
./scripts/dev.ps1 -Mode Setup
./scripts/dev.ps1 -Mode Start
./scripts/dev.ps1 -Mode Test
```

개발 DB `fedkr_dev`와 테스트 DB `fedkr_test`는 용도가 다릅니다. 운영 자료나 실제 계정 키를 복사하지 마세요.
