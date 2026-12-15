# fediverse.kr — 한국어 연합우주 길잡이

서로 다른 SNS에 가입한 두 사람이 어떻게 같은 글을 보고 답할까요? [fediverse.kr](https://fediverse.kr)에서 두 사람의 화면을 나란히 보고, 나에게 맞는 서버를 찾아보세요. 가입은 고른 서버에서 합니다.

[연합우주 알아보기](https://fediverse.kr/start) · [가입할 서버 찾기](https://fediverse.kr/servers) · [친구 팔로우하기](https://fediverse.kr/start/find) · [변경 기록](changelog.md)

## 무엇을 볼 수 있나요?

- [소프트웨어](https://fediverse.kr/platforms)에서 짧은 글, 사진, 블로그 등 용도별로 비교할 수 있습니다.
- [서버 목록](https://fediverse.kr/servers)에서는 가입 조건과 최근 접속 상태를 확인할 수 있습니다. 로그인하면 서버를 등록하거나 정보를 수정할 수 있습니다.
- [커뮤니티](https://fediverse.kr/community)에서 한국어로 교류하는 모임과 프로젝트를 찾을 수 있습니다.

소식 받기: [운영 공지](https://ap.fediverse.kr/users/notice) · [서버·소프트웨어 소식](https://ap.fediverse.kr/users/news) · [장애·복구](https://ap.fediverse.kr/users/ping)

## 개발과 검증

Rust와 Dioxus로 웹과 서버를 함께 만듭니다. PostgreSQL에 데이터를 저장하고 Diesel로 조회합니다. DB를 설정하지 않아도 예시 데이터로 화면을 볼 수 있습니다.

[로컬 실행](docs/development.md) · [기여하기](CONTRIBUTING.md) · [문서 안내](docs/README.md) · [CI 실행 결과](https://github.com/fediverse-kr/fediverse-kr/actions/workflows/ci.yml)

## 컨테이너

[GitHub Releases](https://github.com/fediverse-kr/fediverse-kr/releases)에서 버전별 변경 사항과 `ghcr.io/fediverse-kr/fediverse-kr` 이미지의 다이제스트를 확인하세요. Linux AMD64와 ARM64를 지원합니다. [실행 설정](deploy/RELEASE_HANDOFF.md)

## 라이선스

프로젝트 코드는 [MIT](LICENSE-MIT) 또는 [Apache-2.0](LICENSE-APACHE)입니다. [제3자 자료](docs/licenses/assets-manifest.md)와 [기존 프로젝트](docs/licenses/phoenix-reference.MIT.txt)의 저작권과 고지는 별도로 유지합니다.
