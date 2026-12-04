#!/usr/bin/env bash
# Build release binaries and pack a Linux/macOS tar.gz under dist/.
set -euo pipefail

die() {
  echo "error: $*" >&2
  exit 1
}

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

get_package_version() {
  local workspace_toml="$repo_root/Cargo.toml"
  local app_toml="$repo_root/apps/swarm/Cargo.toml"
  local version=""

  if [[ -f "$workspace_toml" ]]; then
    version="$(awk '
      /^\[workspace\.package\]/ { in_pkg=1; next }
      /^\[/ { in_pkg=0 }
      in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
        if (match($0, /"[^"]+"/)) {
          print substr($0, RSTART+1, RLENGTH-2)
          exit
        }
      }
    ' "$workspace_toml")"
  fi

  if [[ -z "$version" && -f "$app_toml" ]]; then
    version="$(awk '
      /^[[:space:]]*version[[:space:]]*=/ {
        if (match($0, /"[^"]+"/)) {
          print substr($0, RSTART+1, RLENGTH-2)
          exit
        }
      }
    ' "$app_toml")"
  fi

  [[ -n "$version" ]] || die "could not find a package version in workspace Cargo.toml or apps/swarm/Cargo.toml"
  printf '%s\n' "$version"
}

os_name="$(uname -s | tr '[:upper:]' '[:lower:]')"
arch_name="$(uname -m)"
case "$os_name" in
  linux) platform="linux" ;;
  darwin) platform="darwin" ;;
  *) die "unsupported OS for package.sh: $(uname -s)" ;;
esac
case "$arch_name" in
  x86_64|amd64) arch="x86_64" ;;
  aarch64|arm64) arch="aarch64" ;;
  *) die "unsupported architecture for package.sh: $arch_name" ;;
esac
triple="${platform}-${arch}"

version="$(get_package_version)"
echo "Packaging Swarm ${version} (${triple})"

echo "Building release binaries (cargo build --release --locked)..."
cargo build --release --locked -p swarm -p swarm-cli

if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  target_root="${CARGO_TARGET_DIR%/}"
else
  target_root="$repo_root/target"
fi
release_dir="$target_root/release"

swarm_bin="$release_dir/swarm"
swarm_cli_bin="$release_dir/swarm-cli"
[[ -f "$swarm_bin" ]] || die "missing release binary: $swarm_bin (check CARGO_TARGET_DIR)"
[[ -f "$swarm_cli_bin" ]] || die "missing release binary: $swarm_cli_bin (check CARGO_TARGET_DIR)"

git_sha=""
if [[ -z "$(git status --porcelain)" ]]; then
  git_sha="$(git rev-parse --short HEAD)"
  [[ -n "$git_sha" ]] || die "git rev-parse --short HEAD returned an empty SHA"
  archive_base="swarm-${version}-${git_sha}-${triple}"
else
  echo "Working tree is dirty; omitting git SHA from archive name."
  archive_base="swarm-${version}-${triple}"
fi

dist_dir="$repo_root/dist"
stage_dir="$dist_dir/$archive_base"
archive_path="$dist_dir/${archive_base}.tar.gz"

rm -rf "$stage_dir"
rm -f "$archive_path"
mkdir -p "$stage_dir/docs"

cp "$swarm_bin" "$stage_dir/swarm"
cp "$swarm_cli_bin" "$stage_dir/swarm-cli"
chmod +x "$stage_dir/swarm" "$stage_dir/swarm-cli"

[[ -d "$repo_root/profiles" ]] || die "missing profiles directory: $repo_root/profiles"
cp -R "$repo_root/profiles" "$stage_dir/profiles"

[[ -f "$repo_root/docs/user-guide.md" ]] || die "missing user guide: $repo_root/docs/user-guide.md"
cp "$repo_root/docs/user-guide.md" "$stage_dir/docs/user-guide.md"

[[ -f "$repo_root/README.md" ]] || die "missing README.md: $repo_root/README.md"
cp "$repo_root/README.md" "$stage_dir/README.md"

for license_name in LICENSE LICENSE.md LICENSE.txt COPYING; do
  if [[ -f "$repo_root/$license_name" ]]; then
    cp "$repo_root/$license_name" "$stage_dir/$license_name"
    break
  fi
done

echo "Creating $archive_path ..."
tar -C "$dist_dir" -czf "$archive_path" "$archive_base"

echo "Done: $archive_path"
ls -l "$archive_path"
