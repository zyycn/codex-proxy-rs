#!/usr/bin/env bash
set -euo pipefail

specs="$(mktemp -d "$RUNNER_TEMP/admin-openapi.XXXXXXXX")"
generate=(cargo run --locked -p gateway-api --features openapi --example admin_openapi)
(cd backend && "${generate[@]}") > "$specs/revision.json"
echo "ADMIN_OPENAPI_PATH=$specs/revision.json" >> "$GITHUB_ENV"

if [[ "$GITHUB_EVENT_NAME" != pull_request ]]; then
  exit 0
fi

# 基线尚无导出命令时仅跳过历史比较。已有命令的构建或导出失败必须报错。
git fetch --no-tags --depth=1 origin "${BASE_SHA:?missing PR base}"
base="$(mktemp -d "$RUNNER_TEMP/admin-base.XXXXXXXX")"
git archive "$BASE_SHA" backend release/version.yaml | tar -x -C "$base"
has_export="$(
  cd "$base/backend"
  cargo metadata --locked --no-deps --format-version 1 |
    jq 'any(.packages[]; .name == "gateway-api" and .features.openapi and
        any(.targets[]; .kind == ["example"] and .name == "admin_openapi"))'
)"
if [[ "$has_export" == false ]]; then
  echo "No admin API export on the base commit; skipping initial comparison."
  exit 0
fi
(cd "$base/backend" && "${generate[@]}") > "$specs/base.json"
if cmp -s "$specs/base.json" "$specs/revision.json"; then
  exit 0
fi

docker run --rm --network none --read-only --volume "$specs:/specs:ro" \
  tufin/oasdiff:v1.47.0@sha256:7a58d575062c58f4a7d21e9e5473369be1a319bf8eef60a6fba01864f44c42c2 \
  breaking --fail-on ERR --allow-external-refs=false /specs/base.json /specs/revision.json
