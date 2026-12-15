#!/usr/bin/env bash
# Package only the sanitized bundle. Test the exact OCI config before publication.
set -euo pipefail
: "${RUNNER_TEMP:?}" "${ARCH:?}" "${GITHUB_SHA:?}" "${GITHUB_REF_NAME:?}"
context="$RUNNER_TEMP/context"
layout="$RUNNER_TEMP/oci"
image=fediverse-kr:smoke
builder=$(docker buildx create --driver docker-container \
  --driver-opt image=docker.io/moby/buildkit@sha256:baf6138eb8c37644800c7c913fba051e840ebb9ba13eaf92d92ef9a1712d0b4c)
docker buildx build --builder "$builder" --platform "linux/$ARCH" --network none --provenance=false \
  --label "org.opencontainers.image.source=$GITHUB_SERVER_URL/$GITHUB_REPOSITORY" \
  --label "org.opencontainers.image.revision=$GITHUB_SHA" \
  --label "org.opencontainers.image.version=$GITHUB_REF_NAME" \
  --output "type=oci,dest=$layout,tar=false" -f "$context/Containerfile" "$context"
docker buildx rm "$builder"
skopeo copy "oci:$layout" "docker-daemon:$image"
config=$(skopeo inspect --raw "oci:$layout" | jq -er '.config.digest')
docker image inspect "$image" | jq -e --arg id "$config" --arg arch "$ARCH" '
  .[0] | .Id == $id and .Os == "linux" and .Architecture == $arch and
  .Config.User == "65532:65532" and .Config.Entrypoint == ["/app/server"] and
  (.Config.Env | contains(["FEDKR_DATABASE_URL=", "FEDKR_PUBLIC_ORIGIN="]))'

# Only loopback is reachable in the shared namespace; no published ports or real credentials.
pg=$(docker run -d --network none --tmpfs /var/lib/postgresql/data:rw,size=512m \
  -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_DB=fedkr_test -e PGPORT=16439 \
  postgres:16-alpine@sha256:38fc304aa5b136f221507ef048367b45c83eb46f171b72bb944de128966a79d6 \
  postgres -c listen_addresses=127.0.0.1 -p 16439)
cleanup() {
  if [[ -n ${app:-} ]]; then docker rm -f "$app" >/dev/null; fi
  docker rm -fv "$pg" >/dev/null
}
trap cleanup EXIT
for _ in {1..60}; do
  if docker exec "$pg" pg_isready -h 127.0.0.1 -p 16439 -U postgres -d fedkr_test; then break; fi
  sleep 1
done
docker exec "$pg" pg_isready -h 127.0.0.1 -p 16439 -U postgres -d fedkr_test
app=$(docker run -d --network "container:$pg" --cap-drop ALL --security-opt no-new-privileges \
  --read-only --tmpfs /media:rw,uid=65532,gid=65532,mode=0700 \
  -e FEDKR_DATABASE_URL=postgresql://postgres@127.0.0.1:16439/fedkr_test \
  -e FEDKR_PUBLIC_ORIGIN=http://127.0.0.1:8080 -e FEDKR_MEDIA_DIR=/media -e FEDKR_MEDIA_BACKEND=fs "$image")
fetch() { docker exec "$pg" wget -T 4 -qO- "http://127.0.0.1:8080/$1"; }
for _ in {1..60}; do
  if fetch readyz >/dev/null; then break; fi
  if [[ $(docker inspect -f '{{.State.Running}}' "$app") != true ]]; then docker logs "$app"; exit 1; fi
  sleep 1
done
for path in healthz readyz '' login api/member/dm-login/available; do fetch "$path" >/dev/null; done
for file in "$context/public/"{THIRD-PARTY-NOTICES.html,third-party-inventory.json,assets/*.wasm,assets/*.js}; do
  test -s "$file"
  fetch "${file#"$context/public/"}" | cmp - "$file"
done
