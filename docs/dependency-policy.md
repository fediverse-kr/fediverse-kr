# 의존성 정책과 검사 방법

[GitHub CI](github-contributions.md)와 별도로 지원 대상 전체의 의존성을 점검합니다. 운영 키는 필요하지 않습니다.

## Linux 준비

안정판 Rust와 rustup을 준비합니다. Ubuntu 24.04 기준:

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libpq-dev python3 pandoc
rustup target add wasm32-unknown-unknown
cargo install cargo-deny --version 0.20.2 --locked
cargo fetch --locked
```

ARM64에서는 먼저 `export FEDKR_TEST_TARGET=aarch64-unknown-linux-gnu`를 실행합니다. 기본값은 `x86_64-unknown-linux-gnu`입니다.

```sh
python3 scripts/check_docs.py
python3 scripts/test-contribution-checks.py
python3 scripts/check-contribution.py quick
```

`quick`은 WASM(`web`)과 현재 Linux 아키텍처(`server`)를 검사하고 서버 단위 테스트와 연합 라이브러리 테스트를 실행합니다. RustSec 데이터를 갱신한 뒤 WASM과 Linux 두 아키텍처의 의존성을 검사합니다. 다른 아키텍처의 바이너리까지 실행하는 것은 아닙니다. 차단 대상 권고가 있으면 종료 코드는 0이 아닙니다.

## 격리 PostgreSQL

폐기 가능한 별도 환경에서만 실행하세요. [CI 설정](../.github/workflows/ci.yml)의 서버 작업은 PostgreSQL 16으로 빈 클러스터를 만들고 종료합니다. 테스트는 `127.0.0.1:16439/fedkr_test`만 허용합니다. 이관 검사는 DB 서버가 보는 주소도 확인하므로 Docker 포트 전달로 대신하지 마세요. 포트가 사용 중이면 기존 서비스를 건드리지 말고 격리 환경을 바꾸세요.

```sh
# CI와 같은 임시 클러스터와 로컬 테스트 사용자로만 실행합니다.
export FEDKR_TEST_DATABASE_URL=postgresql://fedkr_test@127.0.0.1:16439/fedkr_test
python3 scripts/check-contribution.py database
```

테스트용 DB를 생성할 수 있는 권한이 필요합니다. 서버 테스트를 직렬로 실행하며, 별도 격리 환경이 필요한 Akkoma 전송과 S3 객체 왕복은 제외합니다. `quick`에서 권고가 발견돼도 DB 검사는 따로 실행할 수 있습니다.

## `cargo deny` 규칙

- [deny.toml](../deny.toml)은 취약점, 관리 중단, 안전성 문제와 철회된 패키지를 검사합니다. 권고 DB는 최대 14일 전까지 허용합니다.
- 라이선스는 명시한 목록만 허용합니다. 이 목록은 앱 라이선스와 별개입니다. 중복 버전은 경고하고 와일드카드 버전, OpenSSL과 native-tls 도입은 거부합니다.
- crates.io 외에는 [Dioxus 구성 요소](https://github.com/DioxusLabs/components)의 고정 리비전 `bf007c15d0cf4d04d3181cc46cf12325aa773955`을 사용합니다.

## 서명·시간·캐시 의존성

- `RUSTSEC-2023-0071`: 앱과 연합 라이브러리 모두 `rsa 0.10.0`을 사용합니다. 기존 PKCS#1·PKCS#8 키와 RSA-SHA256 서명 형식을 유지합니다.
- `RUSTSEC-2026-0543`: 관리가 중단된 `chrono` 대신 `sad-chrono 0.5.2`를 사용합니다. Diesel, OAuth2, Dioxus도 같은 날짜·시간 타입을 사용해야 합니다.
- `RUSTSEC-2026-0253`: Dioxus 서버의 캐시는 `lru 0.19.2`를 사용합니다.

간접 의존성이 이전 버전 범위를 요구하므로 루트 `Cargo.toml`의 `[patch.crates-io]`에서 [시간](../crates/chrono-compat/src/lib.rs)과 [캐시](../crates/lru-compat/src/lib.rs) 호환 모듈을 지정합니다. 잠금 파일에서 `+fedkr.compat`이 붙은 항목은 새 구현을 다시 내보내는 로컬 모듈입니다. 이전 버전의 코드는 포함하지 않습니다.

상위 패키지가 새 구현을 직접 지원하면 해당 모듈을 제거합니다. 변경할 때마다 `cargo tree --locked --no-default-features --features server`로 실제 구현 경로를 확인하고, 지원하는 세 구성에서 권고 예외 없이 검사합니다.
