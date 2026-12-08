#!/usr/bin/env bash
# Usage: check-readme-version.sh VERSION [README]
# Fails unless the release version README names is VERSION everywhere it
# names one: the attestation example, the install URL and its tar path
# (`tmpmail-VERSION-TARGET`, `/download/vVERSION/`), the .deb and .rpm
# names (`tmpmail-cli_VERSION_amd64.deb`, `tmpmail-cli-VERSION-1.x86_64.rpm`),
# and the library's `version = "MAJOR.MINOR"`; and that the release badge
# (assets/badges/release.svg, next to README) shows vVERSION. Run by
# release.yml on a `v*` tag.
set -euo pipefail
if [ $# -lt 1 ] || [ -z "$1" ]; then
  echo "usage: $0 VERSION [README]" >&2
  exit 2
fi
v="$1"
readme="${2:-README.md}"
core="${v%%[-+]*}"   # 0.4.0-rc.1 -> 0.4.0
minor="${core%.*}"   # -> 0.4
fail=0
need() {
  if ! grep -Fq -- "$1" "$readme"; then
    echo "::error file=$readme::$readme doesn't name $2: expected \`$1\`"
    fail=1
  fi
}
need "gh attestation verify tmpmail-$v-" "version $v in the attestation example"
need "releases/download/v$v/tmpmail-$v-" "version $v in the install URL"
need "tmpmail-$v-x86_64-unknown-linux-musl/tmpmail" "version $v in the install tar path"
need "tmpmail-cli_${v}_amd64.deb" "version $v in the .deb name"
need "tmpmail-cli-$v-1.x86_64.rpm" "version $v in the .rpm name"
need "tmpmail = { version = \"$minor\"" "library version $minor"
# The release badge is a file in the repo, not a live shields.io lookup (those
# time out behind GitHub's image proxy), so it is bumped by hand each release.
badge="$(dirname "$readme")/assets/badges/release.svg"
if ! grep -Fq -- "<title>release: v$v</title>" "$badge" 2>/dev/null; then
  echo "::error file=$badge::$badge doesn't show v$v: regenerate it with curl -sfo $badge https://img.shields.io/badge/release-v$v-orange"
  fail=1
fi
# Every version named in those forms, whole (a pre-release suffix included).
while IFS= read -r hit; do
  line="${hit%%:*}"
  text="${hit#*:}"
  case "$text" in
    "tmpmail = { version = \"$minor\"" | "/download/v$v/" | "tmpmail-$v-x86_64" | "tmpmail-$v-aarch64" | \
      "tmpmail-cli_${v}_amd64" | "tmpmail-cli_${v}_arm64" | "tmpmail-cli-$v-1.x86_64" | "tmpmail-cli-$v-1.aarch64") ;;
    *)
      echo "::error file=$readme,line=$line::$readme names another version than $v: $text"
      fail=1
      ;;
  esac
done < <(grep -noE 'tmpmail-[0-9][0-9A-Za-z.+-]*-(x86_64|aarch64)|tmpmail-cli_[0-9][0-9A-Za-z.+~-]*_(amd64|arm64)|tmpmail-cli-[0-9][0-9A-Za-z.+~-]*-1\.(x86_64|aarch64)|/download/v[^/[:space:]]+/|tmpmail = \{ version = "[^"]*"' "$readme" || true)
if [ "$fail" = 0 ]; then
  echo "$readme names version $v in every release link and the library version"
fi
exit "$fail"
