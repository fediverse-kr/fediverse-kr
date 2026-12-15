#!/usr/bin/env bash
# Native GitHub-hosted runner. No registry or deployment credentials.
set -euo pipefail
: "${RUNNER_TEMP:?}" "${MACHINE:?}"
case "$MACHINE" in
  x86_64)
    profile=linux-server
    dx_hash=4363e4ed2a3f1eb7f4d38d2d59aed59ce43271c44c16b425e92c89a64761fbe7
    about_hash=9099a59e820c38a68b9d65f300662a567d56562f9a10f6aa4c7e86c17c2566af ;;
  aarch64)
    profile=linux-aarch64-server
    dx_hash=8f1a17d3218700ffbe15e6540d936a178b2556fc801121a31082e3ba4ab9ef55
    about_hash=af5169282fb6f84e13471493f405437e43ac517744c9ae12fbe2cdf0a6f0e5a8 ;;
  *) exit 1 ;;
esac
host="$MACHINE-unknown-linux-gnu"
about="cargo-about-0.9.2-$MACHINE-unknown-linux-musl"
tools="$RUNNER_TEMP/release-tools"
mkdir "$tools"
fetch() {
  curl --retry 3 --max-time 180 -fsSL "https://github.com/$1" -o "$tools/$2.tar.gz"
  printf '%s  %s\n' "$3" "$tools/$2.tar.gz" | sha256sum -c -
}
fetch "DioxusLabs/dioxus/releases/download/v0.7.10/dx-$host.tar.gz" dx "$dx_hash"
fetch "EmbarkStudios/cargo-about/releases/download/0.9.2/$about.tar.gz" about "$about_hash"
tar -xzf "$tools/dx.tar.gz" -C "$tools" dx
tar -xzf "$tools/about.tar.gz" -C "$tools" --strip-components=1 "$about/cargo-about"
export PATH="$tools:$PATH"
dx --version 2>&1 | grep -E '(^|[^0-9.])0\.7\.10([^0-9.]|$)'
rustup target add wasm32-unknown-unknown
rustc -vV | grep -Fx "host: $host"
cargo fetch --locked
dx build --web --fullstack true --release --bin fediversekr2 --locked \
  --debug-symbols false 2>&1 | tee "$RUNNER_TEMP/dx.log"
if grep -Eq '(^|[[:space:]])ERROR([[:space:]]|:)|wasm-opt.*(failed|error)' "$RUNNER_TEMP/dx.log"; then exit 1; fi
# dx regenerates assets/tailwind.css. Hash the final inputs, not the pre-build CSS.
git diff --exit-code --name-only -- . ':(exclude)assets/tailwind.css'
python3 scripts/generate-third-party-notices.py --cargo-about "$tools/cargo-about" \
  --profile "$profile" --output-dir "$RUNNER_TEMP/notices"
python3 scripts/prepare-container-context.py --bundle "$PWD/target/dx/fediversekr2/release/web" \
  --notices "$RUNNER_TEMP/notices" --output "$RUNNER_TEMP/context"
