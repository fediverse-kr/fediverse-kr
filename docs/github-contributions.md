# CI와 릴리스

[GitHub 저장소](https://github.com/fediverse-kr/fediverse-kr)가 소스 정본입니다. 검토한 PR은 여기서 `main`에 병합합니다. 소스 변경, 버전 발행과 서비스 배포는 별개입니다.

## GitHub에서 검사하는 것

[`Project checks`](../.github/workflows/ci.yml)는 `main` 푸시와 `main` 대상 PR에서 실행합니다. 수동 실행도 가능합니다. 저장소는 읽기만 허용하며 배포 키나 운영 데이터를 쓰지 않습니다.

| 작업 | 검사 범위 |
| --- | --- |
| 문서 | Markdown의 상대 링크와 앵커, 버전과 변경 기록, 기여·탐색·고지 스크립트 테스트 |
| 브라우저 | `wasm32-unknown-unknown` 대상 `web` 구성의 `cargo check --locked` |
| 서버 | Linux x86-64 서버와 임시 PostgreSQL 통합 테스트, 연합 라이브러리의 기본 구성과 `publish` 구성 |

실제 웹 번들, 브라우저 동작, 외부 서비스 연동과 [의존성 정책](dependency-policy.md)은 별도 검사입니다. CI 성공이 보안 권고 해소나 배포 완료를 뜻하지 않습니다.

## 버전과 변경 기록

수정은 패치, 기능 추가는 마이너, 호환성이 깨지는 변경은 메이저를 올립니다.

1. 다음 버전에서 달라지는 점을 `docs/changelog/vX.Y.Z-unreleased.md` 한 파일에 모읍니다. 제목은 `# vX.Y.Z-unreleased`로 쓰고 [변경 기록](../changelog.md) 맨 위에 링크합니다. 개발 중에는 앱 버전을 직전 릴리스로 유지합니다.
2. 릴리스 커밋에서 파일명·제목·색인 링크의 `-unreleased`를 빼고 루트 `Cargo.toml`과 `Cargo.lock`의 앱 버전을 맞춥니다. 직전 태그와 비교해 사용자와 운영자에게 남는 차이만 적습니다.
3. `python3 scripts/check_docs.py`로 확인합니다. 릴리스 커밋을 `main`에 반영하고 해당 커밋의 CI와 [의존성 검사](dependency-policy.md)를 확인합니다.

### 릴리스 노트와 기여자 표기

- [기존 릴리스 노트](changelog/v0.1.1.md)처럼 주제별로 사용자에게 달라진 점을 짧게 씁니다. PR 없이 직접 반영한 변경도 직전 태그와 비교해 포함합니다. 필요한 경우에만 `## 운영자 안내`를 덧붙입니다.
- GitHub 릴리스 본문을 요약할 때는 해당 태그의 `docs/changelog/vX.Y.Z.md`로 연결합니다. 운영에 필요한 안내와 이미지 태그·다이제스트는 본문에도 남깁니다.
- 외부 기여가 있으면 처음 반영한 버전의 본문 끝에 한 사람당 한 줄씩 `기여: @username (#123)`을 덧붙입니다. 실제 계정명은 백틱 없이 쓰고, PR이 없으면 번호 대신 해당 커밋 링크를 씁니다.
- 서비스 공지는 주요 변경 사항 한두 문장과 해당 버전의 GitHub 릴리스 노트 링크로 끝냅니다. 기여자 이름은 반복하지 않습니다.

## 태그 릴리스

유지보수자가 검증한 커밋에 `vX.Y.Z` 태그를 만들어 푸시하면 [릴리스 워크플로](../.github/workflows/release.yml)가 실행됩니다. 기존 태그를 다른 커밋으로 옮기지 않습니다.

- GitHub Actions에서 Linux AMD64와 ARM64용 서버·웹 묶음과 제3자 고지를 각각 만듭니다. 두 컨테이너 모두 임시 PostgreSQL로 기동과 HTTP 응답을 확인합니다.
- 두 이미지를 하나의 `ghcr.io/fediverse-kr/fediverse-kr:vX.Y.Z`로 발행합니다. 익명으로 읽은 이미지 다이제스트가 일치해야 [GitHub Release](https://github.com/fediverse-kr/fediverse-kr/releases)를 만듭니다. 최초 발행 때 패키지가 비공개라면 패키지 설정에서 공개한 뒤 실패한 작업만 다시 실행합니다.
- 운영 배포는 자동으로 실행되지 않습니다. [배포 인계](../deploy/RELEASE_HANDOFF.md)에 따라 해당 릴리스의 다이제스트를 고정합니다. 운영 키와 데이터는 GitHub Actions에 넣지 않습니다.
