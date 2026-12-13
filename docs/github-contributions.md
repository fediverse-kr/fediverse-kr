# CI와 소스 공개

## GitHub에서 검사하는 것

[`Project checks`](../.github/workflows/ci.yml)는 `main` 푸시와 `main` 대상 PR에서 실행합니다. 수동 실행도 가능합니다. 저장소는 읽기만 허용하며 배포 키나 운영 데이터를 쓰지 않습니다.

| 작업 | 검사 범위 |
| --- | --- |
| 문서 | Markdown의 상대 링크와 앵커, 버전과 변경 기록, 기여·탐색·소스 동기화·고지 스크립트 테스트 |
| 브라우저 | `wasm32-unknown-unknown` 대상 `web` 구성의 `cargo check --locked` |
| 서버 | Linux x86-64 서버와 임시 PostgreSQL 통합 테스트, 연합 라이브러리의 기본 구성과 `publish` 구성 |

실제 웹 번들, 브라우저 동작, 외부 서비스 연동과 [의존성 정책](dependency-policy.md)은 별도 검사입니다. CI 성공이 보안 권고 해소나 배포 완료를 뜻하지 않습니다.

## 버전 준비

앱 버전은 루트 `Cargo.toml`의 `package.version`을 따릅니다. 수정은 패치, 기능 추가는 마이너, 호환성이 깨지는 변경은 메이저를 올립니다. 버전을 정할 때:

1. 매니페스트와 `Cargo.lock`의 앱 버전을 맞춥니다. 다른 패키지까지 갱신하지 않습니다.
2. `docs/changelog/vX.Y.Z.md`에 사용자에게 달라진 점을 적고 [변경 기록](../changelog.md) 맨 위에 링크합니다.
3. Python 3.11 이상과 Pandoc으로 `python3 scripts/check_docs.py`를 실행합니다.

버전 노트는 Git 태그나 릴리스를 만들지 않습니다. 같은 버전 안의 배포는 소스 커밋과 이미지 다이제스트로 구분합니다.

## 배포 후 공개

유지보수자가 [PR](../CONTRIBUTING.md)을 검토하고 저작자 정보를 보존해 정본에 반영합니다. 직접 빌드해 배포한 뒤, 운영에서 검증한 소스 트리만 GitHub `main`에 공개합니다. PR을 GitHub에서 먼저 병합하지 않습니다.

공개 커밋의 `Source-commit`은 정본의 전체 SHA입니다. 공개 이력에는 정본의 과거 커밋이나 개인 이메일을 가져오지 않습니다. 별도 승인한 문서·저장소 설정 변경만 재배포 없이 공개할 수 있습니다.

```sh
python3 scripts/test-source-sync.py
python3 scripts/sync-public-source.py \
  --revision "$SOURCE_SHA" \
  --remote https://github.com/fediverse-kr/fediverse-kr.git
```

같은 커밋을 다시 게시해도 중복되지 않습니다. 공개 이력이 어긋나면 덮어쓰지 않고 중단합니다. 게시한 트리와 CI 결과를 확인해 PR에 연결합니다.
