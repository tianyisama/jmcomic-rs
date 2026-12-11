#!/usr/bin/env bash
set -euo pipefail
jmapi_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
export JM_PROJECT_ROOT="${JM_PROJECT_ROOT:-$jmapi_dir}"
if [[ ! -f "$JM_PROJECT_ROOT/option.yml" && -f "$JM_PROJECT_ROOT/option.example.yml" ]]; then
  cp -- "$JM_PROJECT_ROOT/option.example.yml" "$JM_PROJECT_ROOT/option.yml"
fi
if [[ -x "$jmapi_dir/jmapi-rust" ]]; then
  exec "$jmapi_dir/jmapi-rust"
fi
exec "$jmapi_dir/target/release/jmapi-rust"
