#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="${DIST_DIR:-${ROOT_DIR}/dist}"
STAGE_ROOT="${ROOT_DIR}/stage"

# Optional local deploy config (gitignored): SERVER_URL, ADMIN_TOKEN, DEPLOY_DIR, SSH_HOST, RESTART_CMD, TARGET
# Command-line / environment variables take precedence over .env.deploy.
_CLI_TARGET="${TARGET:-}"
_CLI_SERVER_URL="${SERVER_URL:-}"
_CLI_ADMIN_TOKEN="${ADMIN_TOKEN:-}"
_CLI_DEPLOY_DIR="${DEPLOY_DIR:-}"
_CLI_SSH_HOST="${SSH_HOST:-}"
_CLI_RESTART_CMD="${RESTART_CMD:-}"
if [ -f "${ROOT_DIR}/.env.deploy" ]; then
  # shellcheck disable=SC1091
  set -a
  source "${ROOT_DIR}/.env.deploy"
  set +a
fi
TARGET="${_CLI_TARGET:-${TARGET:-}}"
SERVER_URL="${_CLI_SERVER_URL:-${SERVER_URL:-}}"
ADMIN_TOKEN="${_CLI_ADMIN_TOKEN:-${ADMIN_TOKEN:-}}"
DEPLOY_DIR="${_CLI_DEPLOY_DIR:-${DEPLOY_DIR:-}}"
SSH_HOST="${_CLI_SSH_HOST:-${SSH_HOST:-}}"
RESTART_CMD="${_CLI_RESTART_CMD:-${RESTART_CMD:-}}"

usage() {
  cat <<'EOF'
Usage: scripts/skill.sh <command> [skill_name]

Commands:
  list                     List all skills, types, and versions
  build [skill|all]        Build Rust skill(s) or sync/check Python skill(s)
  package [skill|all]      Build and package skill(s) into dist/*.zip
  deploy <skill|all>       Package and deploy to local DEPLOY_DIR or remote SSH_HOST
  test [skill|all]         Run tests (cargo test / python syntax + lock check)
  release <skill>          Bump patch version if needed, commit and push release tag
  clean                    Remove dist/ and stage/ directories

Environment variables:
  SERVER_URL   xa-server HTTP URL for API deploy (default: http://127.0.0.1:37890 when DEPLOY_DIR is unset)
  ADMIN_TOKEN  Optional Bearer token; required only if xa-server config (TOML) sets admin_token
  TARGET       Rust cross-compile target (auto-detected from /api/v1/skills/deploy/info during HTTP deploy)
  DEPLOY_DIR   Target skills directory (overrides HTTP deploy; local path or remote path when SSH_HOST is set)
  SSH_HOST     Remote SSH target (e.g. root@192.168.1.10) for remote directory deployment
  RESTART_CMD  Optional command to run after directory deploy (e.g. "docker restart xa-buddy")
  DRY_RUN      Set to 1 to preview release tag commands without pushing
EOF
}

die() {
  echo "ERROR: $*" >&2
  exit 1
}

read_skill_meta() {
  local skill_dir="$1"
  python3 - "$skill_dir" <<'PY'
import pathlib, sys, tomllib

skill_dir = pathlib.Path(sys.argv[1])
manifest_path = skill_dir / "skill.toml"
if not manifest_path.is_file():
    sys.exit(1)

with manifest_path.open("rb") as f:
    m = tomllib.load(f)

skill_id = m.get("id", skill_dir.name)
version = m.get("version", "0.0.0")
entrypoint = m.get("entrypoint", "")
has_ui = "true" if (skill_dir / "ui").is_dir() else "false"

cargo_path = skill_dir / "Cargo.toml"
if cargo_path.is_file():
    kind = "rust"
    with cargo_path.open("rb") as f:
        c = tomllib.load(f)
    pkg_name = c.get("package", {}).get("name", skill_id)
    bin_name = pathlib.Path(entrypoint).name if entrypoint else pkg_name
else:
    kind = "python"
    pkg_name = skill_id
    bin_name = ""

print(f"{kind}|{skill_id}|{version}|{pkg_name}|{bin_name}|{has_ui}")
PY
}

list_all_skills() {
  local d
  for d in "${ROOT_DIR}"/skills/*; do
    if [ -d "$d" ] && [ -f "$d/skill.toml" ]; then
      basename "$d"
    fi
  done
}

resolve_skills() {
  local target="${1:-all}"
  if [ "$target" = "all" ] || [ -z "$target" ]; then
    list_all_skills
  else
    [ -f "${ROOT_DIR}/skills/${target}/skill.toml" ] || die "Skill '${target}' not found under skills/"
    echo "$target"
  fi
}

sha256_file() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file"
  else
    shasum -a 256 "$file"
  fi
}

platform_label_for_target() {
  local target="${1:-}"
  case "$target" in
    "")
      echo "$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m)"
      ;;
    x86_64-unknown-linux-musl)
      echo "linux-x86_64-musl"
      ;;
    aarch64-unknown-linux-musl)
      echo "linux-aarch64-musl"
      ;;
    *)
      echo "$target"
      ;;
  esac
}

cmd_list() {
  printf "%-12s %-8s %-14s %-10s %s\n" "SKILL" "TYPE" "ID" "VERSION" "UI"
  printf "%-12s %-8s %-14s %-10s %s\n" "-----" "----" "--" "-------" "--"
  local name meta kind skill_id version pkg_name bin_name has_ui
  for name in $(list_all_skills); do
    meta="$(read_skill_meta "${ROOT_DIR}/skills/${name}")"
    IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"
    printf "%-12s %-8s %-14s %-10s %s\n" "$name" "$kind" "$skill_id" "$version" "$has_ui"
  done
}

build_one() {
  local name="$1"
  local skill_dir="${ROOT_DIR}/skills/${name}"
  local meta kind skill_id version pkg_name bin_name has_ui
  meta="$(read_skill_meta "$skill_dir")"
  IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"

  echo "==> Building ${name} (${kind}, v${version})"
  if [ "$kind" = "rust" ]; then
    if [ -n "${TARGET:-}" ]; then
      if command -v cargo-zigbuild >/dev/null 2>&1; then
        (cd "$ROOT_DIR" && cargo zigbuild --release -p "$pkg_name" --target "$TARGET")
      else
        (cd "$ROOT_DIR" && cargo build --release -p "$pkg_name" --target "$TARGET")
      fi
    else
      (cd "$ROOT_DIR" && cargo build --release -p "$pkg_name")
    fi
  else
    if [ -f "${skill_dir}/pyproject.toml" ]; then
      command -v uv >/dev/null 2>&1 || die "uv is required to build Python skill '${name}'"
      (cd "$skill_dir" && uv sync --frozen)
    fi
    local py_files
    py_files="$(find "$skill_dir" -maxdepth 2 -name '*.py' -not -path '*/.venv/*')"
    if [ -n "$py_files" ]; then
      # shellcheck disable=SC2086
      python3 -m py_compile $py_files
    fi
  fi
}

package_one() {
  local name="$1"
  local skill_dir="${ROOT_DIR}/skills/${name}"
  local meta kind skill_id version pkg_name bin_name has_ui
  meta="$(read_skill_meta "$skill_dir")"
  IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"

  mkdir -p "$DIST_DIR"
  local stage_dir="${STAGE_ROOT}/${name}"
  rm -rf "$stage_dir"
  mkdir -p "$stage_dir"

  local zip_name
  if [ "$kind" = "rust" ]; then
    build_one "$name"
    local platform bin_path
    platform="$(platform_label_for_target "${TARGET:-}")"
    if [ -n "${TARGET:-}" ]; then
      bin_path="${ROOT_DIR}/target/${TARGET}/release/${bin_name}"
    else
      bin_path="${ROOT_DIR}/target/release/${bin_name}"
    fi
    [ -f "$bin_path" ] || die "Built binary not found: ${bin_path}"

    mkdir -p "${stage_dir}/bin"
    cp "${skill_dir}/skill.toml" "${stage_dir}/skill.toml"
    if [ "$has_ui" = "true" ] && [ -d "${skill_dir}/ui" ]; then
      cp -r "${skill_dir}/ui" "${stage_dir}/ui"
    fi
    cp "$bin_path" "${stage_dir}/bin/${bin_name}"
    chmod +x "${stage_dir}/bin/${bin_name}"
    python3 "${ROOT_DIR}/scripts/package_manifest.py" "$skill_dir" "$stage_dir"
    zip_name="${pkg_name}-${platform}.zip"
  else
    # Validate Python files without polluting stage with .venv
    local py_files
    py_files="$(find "$skill_dir" -maxdepth 2 -name '*.py' -not -path '*/.venv/*')"
    if [ -n "$py_files" ]; then
      # shellcheck disable=SC2086
      python3 -m py_compile $py_files
    fi
    cp -r "${skill_dir}/." "$stage_dir/"
    rm -rf "${stage_dir}/.venv" "${stage_dir}/__pycache__" "${stage_dir}/.DS_Store"
    find "$stage_dir" -name '__pycache__' -exec rm -rf {} +
    find "$stage_dir" -name '.DS_Store' -delete
    find "$stage_dir" -name '*.pyc' -delete
    if [ -d "${stage_dir}/bin" ]; then
      chmod +x "${stage_dir}/bin/"*
    fi
    zip_name="${skill_id}-any.zip"
  fi

  local zip_path="${DIST_DIR}/${zip_name}"
  rm -f "$zip_path" "${zip_path}.sha256"
  (cd "$stage_dir" && zip -qr "$zip_path" .)
  (cd "$DIST_DIR" && sha256_file "$zip_name" > "${zip_name}.sha256")
  echo "==> Packaged: ${zip_path}"
  cat "${zip_path}.sha256"
}

deploy_one() {
  local name="$1"
  local skill_dir="${ROOT_DIR}/skills/${name}"
  local meta kind skill_id version pkg_name bin_name has_ui
  meta="$(read_skill_meta "$skill_dir")"
  IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"

  # Default mode: HTTP API deploy via POST /api/v1/skills/deploy (per SKILL_DEV_GUIDE.md)
  if [ -z "${DEPLOY_DIR:-}" ]; then
    local server="${SERVER_URL:-http://127.0.0.1:37890}"
    server="${server%/}"
    local auth_args=()
    if [ -n "${ADMIN_TOKEN:-}" ]; then
      auth_args=(-H "Authorization: Bearer ${ADMIN_TOKEN}")
    fi

    if [ "$kind" = "rust" ] && [ -z "${TARGET:-}" ]; then
      echo "==> Querying server platform info: ${server}/api/v1/skills/deploy/info"
      local info_json detected_target
      info_json="$(curl -fsSL ${auth_args[@]+"${auth_args[@]}"} "${server}/api/v1/skills/deploy/info")"
      detected_target="$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("rust_target",""))' <<<"$info_json")"
      if [ -n "$detected_target" ]; then
        TARGET="$detected_target"
        echo "==> Auto-selected Rust target: ${TARGET}"
      fi
    fi

    package_one "$name"

    local zip_name
    if [ "$kind" = "rust" ]; then
      zip_name="${pkg_name}-$(platform_label_for_target "${TARGET:-}").zip"
    else
      zip_name="${skill_id}-any.zip"
    fi
    local zip_path="${DIST_DIR}/${zip_name}"

    echo "==> Uploading ${zip_path} to ${server}/api/v1/skills/deploy"
    curl -fsSL -X POST "${server}/api/v1/skills/deploy" \
      ${auth_args[@]+"${auth_args[@]}"} \
      -H "Content-Type: application/zip" \
      --data-binary "@${zip_path}"
    echo ""
    echo "==> Deployed ${skill_id} (v${version}) via HTTP API successfully"
    return 0
  fi

  package_one "$name"

  local zip_name
  if [ "$kind" = "rust" ]; then
    zip_name="${pkg_name}-$(platform_label_for_target "${TARGET:-}").zip"
  else
    zip_name="${skill_id}-any.zip"
  fi
  local zip_path="${DIST_DIR}/${zip_name}"

  if [ -n "${SSH_HOST:-}" ]; then
    echo "==> Deploying ${skill_id} (v${version}) to ${SSH_HOST}:${DEPLOY_DIR}/${skill_id}"
    local remote_tmp="/tmp/${zip_name}"
    scp "$zip_path" "${SSH_HOST}:${remote_tmp}"
    ssh "$SSH_HOST" "set -euo pipefail
      mkdir -p '${DEPLOY_DIR}'
      rm -rf '${DEPLOY_DIR}/${skill_id}'
      mkdir -p '${DEPLOY_DIR}/${skill_id}'
      unzip -qo '${remote_tmp}' -d '${DEPLOY_DIR}/${skill_id}'
      rm -f '${remote_tmp}'
      if [ -d '${DEPLOY_DIR}/${skill_id}/bin' ]; then chmod +x '${DEPLOY_DIR}/${skill_id}/bin/'*; fi
    "
    if [ -n "${RESTART_CMD:-}" ]; then
      echo "==> Running remote restart: ${RESTART_CMD}"
      ssh "$SSH_HOST" "${RESTART_CMD}"
    fi
  else
    echo "==> Deploying ${skill_id} (v${version}) to ${DEPLOY_DIR}/${skill_id}"
    mkdir -p "$DEPLOY_DIR"
    rm -rf "${DEPLOY_DIR}/${skill_id}"
    mkdir -p "${DEPLOY_DIR}/${skill_id}"
    unzip -qo "$zip_path" -d "${DEPLOY_DIR}/${skill_id}"
    if [ -d "${DEPLOY_DIR}/${skill_id}/bin" ]; then
      chmod +x "${DEPLOY_DIR}/${skill_id}/bin/"*
    fi
    if [ -n "${RESTART_CMD:-}" ]; then
      echo "==> Running local restart: ${RESTART_CMD}"
      sh -c "${RESTART_CMD}"
    fi
  fi
  echo "==> Deployed ${skill_id} (v${version}) successfully"
}

cmd_test() {
  local target="${1:-all}"
  local ran_rust=0
  local name meta kind skill_id version pkg_name bin_name has_ui
  for name in $(resolve_skills "$target"); do
    meta="$(read_skill_meta "${ROOT_DIR}/skills/${name}")"
    IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"
    if [ "$kind" = "rust" ]; then
      if [ "$target" = "all" ]; then
        if [ "$ran_rust" -eq 0 ]; then
          echo "==> Running cargo test --workspace"
          (cd "$ROOT_DIR" && cargo test --workspace)
          ran_rust=1
        fi
      else
        echo "==> Running cargo test -p ${pkg_name}"
        (cd "$ROOT_DIR" && cargo test -p "$pkg_name")
      fi
    else
      echo "==> Checking Python skill ${name}"
      local skill_dir="${ROOT_DIR}/skills/${name}"
      python3 - "$skill_dir/skill.toml" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    tomllib.load(f)
PY
      local py_files
      py_files="$(find "$skill_dir" -maxdepth 2 -name '*.py' -not -path '*/.venv/*')"
      if [ -n "$py_files" ]; then
        # shellcheck disable=SC2086
        python3 -m py_compile $py_files
      fi
      if [ -f "${skill_dir}/pyproject.toml" ] && command -v uv >/dev/null 2>&1; then
        (cd "$skill_dir" && uv lock --check --offline >/dev/null 2>&1 || uv lock --check)
      fi
    fi
  done
  echo "==> All checks passed"
}

cmd_release() {
  local name="${1:-}"
  [ -n "$name" ] || die "Specify a skill name: make release SKILL=<name>"
  local skill_dir="${ROOT_DIR}/skills/${name}"
  [ -f "${skill_dir}/skill.toml" ] || die "Skill '${name}' not found"

  local meta kind skill_id version pkg_name bin_name has_ui
  meta="$(read_skill_meta "$skill_dir")"
  IFS='|' read -r kind skill_id version pkg_name bin_name has_ui <<<"$meta"
  local tag="${name}-v${version}"

  if [ -n "$(git -C "$ROOT_DIR" status --porcelain)" ]; then
    die "Working tree is not clean. Commit your changes before releasing ${name}."
  fi

  if git -C "$ROOT_DIR" rev-parse "$tag" >/dev/null 2>&1; then
    local next_version
    next_version="$(python3 - "$version" <<'PY'
import re, sys
match = re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)", sys.argv[1])
if not match:
    raise SystemExit(f"ERROR: Cannot auto-increment non-semver version: {sys.argv[1]}")
major, minor, patch = map(int, match.groups())
print(f"{major}.{minor}.{patch + 1}")
PY
    )"
    echo "==> Tag ${tag} already exists; upgrading ${name} from ${version} to ${next_version} before release"
    if [ "${DRY_RUN:-0}" = "1" ]; then
      echo "[DRY_RUN] Update ${skill_dir}/skill.toml version ${version} -> ${next_version}"
      [ ! -f "${skill_dir}/Cargo.toml" ] || echo "[DRY_RUN] Update ${skill_dir}/Cargo.toml version ${version} -> ${next_version}"
      [ ! -f "${skill_dir}/pyproject.toml" ] || echo "[DRY_RUN] Update ${skill_dir}/pyproject.toml version ${version} -> ${next_version}"
      if [ "$kind" = "rust" ]; then
        echo "[DRY_RUN] (cd ${ROOT_DIR} && cargo update --workspace --offline)"
        echo "[DRY_RUN] git add Cargo.lock"
      fi
      echo "[DRY_RUN] git add skills/${name}/skill.toml [package manifest]"
      echo "[DRY_RUN] git commit -m 'chore(${name}): bump version to ${next_version}'"
    else
    python3 - "$skill_dir" "$version" "$next_version" <<'PY'
import pathlib, re, sys

skill_dir = pathlib.Path(sys.argv[1])
old, new = sys.argv[2:]
for filename in ("skill.toml", "Cargo.toml", "pyproject.toml"):
    path = skill_dir / filename
    if not path.is_file():
        continue
    text = path.read_text()
    # Only update the package's top-level version declaration, never dependency versions.
    pattern = r'(?m)^(version\s*=\s*["\'])[^"\']+(["\'])\s*$'
    updated, count = re.subn(pattern, lambda m: m.group(1) + new + m.group(2), text, count=1)
    if count:
        path.write_text(updated)
    elif filename == "skill.toml":
        raise SystemExit(f"ERROR: Could not update {path} version {old}")
PY
    if [ "$kind" = "rust" ]; then
      echo "==> Updating Cargo.lock workspace package versions without changing locked dependencies"
      (cd "$ROOT_DIR" && cargo update --workspace --offline)
      git -C "$ROOT_DIR" add Cargo.lock
    fi
    git -C "$ROOT_DIR" add "skills/${name}/skill.toml"
    [ ! -f "${skill_dir}/Cargo.toml" ] || git -C "$ROOT_DIR" add "skills/${name}/Cargo.toml"
    [ ! -f "${skill_dir}/pyproject.toml" ] || git -C "$ROOT_DIR" add "skills/${name}/pyproject.toml"
    git -C "$ROOT_DIR" commit -m "chore(${name}): bump version to ${next_version}"
    fi
    version="$next_version"
    tag="${name}-v${version}"
  fi

  echo "==> Releasing ${name} (${skill_id}) as tag ${tag}"
  if [ "${DRY_RUN:-0}" = "1" ]; then
    echo "[DRY_RUN] git tag ${tag}"
    echo "[DRY_RUN] git push origin HEAD"
    echo "[DRY_RUN] git push origin ${tag}"
  else
    git -C "$ROOT_DIR" push origin HEAD
    git -C "$ROOT_DIR" tag "$tag"
    git -C "$ROOT_DIR" push origin "$tag"
  fi
}

cmd_clean() {
  rm -rf "$DIST_DIR" "$STAGE_ROOT"
  echo "==> Cleaned ${DIST_DIR} and ${STAGE_ROOT}"
}

main() {
  local cmd="${1:-help}"
  shift || true
  case "$cmd" in
    list)
      cmd_list
      ;;
    build)
      local name
      for name in $(resolve_skills "${1:-all}"); do
        build_one "$name"
      done
      ;;
    package)
      local name
      for name in $(resolve_skills "${1:-all}"); do
        package_one "$name"
      done
      ;;
    deploy)
      [ -n "${1:-}" ] || die "Specify SKILL=<name|all> (e.g. make deploy SKILL=gua DEPLOY_DIR=/path/to/skills)"
      local name
      for name in $(resolve_skills "$1"); do
        deploy_one "$name"
      done
      ;;
    test)
      cmd_test "${1:-all}"
      ;;
    release)
      cmd_release "${1:-}"
      ;;
    clean)
      cmd_clean
      ;;
    help|-h|--help)
      usage
      ;;
    *)
      usage
      die "Unknown command: ${cmd}"
      ;;
  esac
}

main "$@"
