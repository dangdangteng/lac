#!/usr/bin/env bash
# Build the release binary and create the distributable archive.
# The archive ships only `lac` and config.example.toml:
# - project instruction files (AGENTS.md/AGENTS.md/CLAUDE.md/LAC.md) are auto-injected
#   into every system prompt when lac runs in the unpacked directory, so shipping the
#   repository's own AGENTS.md would burn tokens on developer docs;
# - skills/ is already compiled into the binary via include_str!;
# - README / AGENTS.md are not needed at runtime (`lac help` has built-in docs).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

cargo build --release --locked
BIN="$ROOT/target/release/lac"

# Version single source: Cargo.toml -> `lac --version`. Verify the freshly
# built binary matches the manifest so the archive name always follows the
# project version (dist/lac-<version>-<target>.tar.gz).
CARGO_VER="$(awk -F'"' '/^version = /{print $2; exit}' Cargo.toml)"
VER="$("$BIN" --version | awk '{print $2}')"
if [ "$VER" != "$CARGO_VER" ]; then
    echo "error: binary version '$VER' != Cargo.toml version '$CARGO_VER'" >&2
    exit 1
fi
TARGET="${TARGET:-$(rustc -vV | awk '/^host: /{print $2}')}"
NAME="lac-${VER}-${TARGET}"
OUT="$ROOT/dist"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
PKG="$STAGE/$NAME"

mkdir -p "$PKG" "$OUT"
cp "$BIN" "$PKG/lac"
chmod 755 "$PKG/lac"
cp config.example.toml "$PKG/"

ARCHIVE="$OUT/$NAME.tar.gz"
COPYFILE_DISABLE=1 tar -czf "$ARCHIVE" -C "$STAGE" "$NAME"

# Hard guard: only the binary, config example and the directory entry may ship.
# Instruction files would be auto-injected from the unpacked directory; README
# and skills/ are redundant (skills are embedded, docs live in `lac help`).
if tar -tzf "$ARCHIVE" | grep -Ev "^${NAME}/(lac|config\\.example\\.toml)?$" | grep -q .; then
    echo "error: archive contains files outside the whitelist:" >&2
    tar -tzf "$ARCHIVE" | grep -Ev "^${NAME}/(lac|config\\.example\\.toml)?$" >&2
    rm -f "$ARCHIVE"
    exit 1
fi

(cd "$OUT" && shasum -a 256 "$NAME.tar.gz" > "$NAME.tar.gz.sha256")
echo "packaged: $ARCHIVE"
tar -tzf "$ARCHIVE"
cat "$OUT/$NAME.tar.gz.sha256"
