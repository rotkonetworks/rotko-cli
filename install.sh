#!/bin/sh
set -eu

REPO="rotkonetworks/rotko-cli"
BIN="rotko"
VERSION="${ROTKO_VERSION:-latest}"

fail() {
    echo "rotko install: $*" >&2
    exit 1
}

download() {
    url="$1"
    dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$dest"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        fail "curl or wget is required"
    fi
}

sha256_file() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        fail "sha256sum or shasum is required to verify the download"
    fi
}

os="$(uname -s)"
arch="$(uname -m)"

case "$os" in
    Linux)
        os_target="unknown-linux-musl"
        ;;
    Darwin)
        os_target="apple-darwin"
        if [ "$arch" = "x86_64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ]; then
            arch="aarch64"
        fi
        ;;
    *)
        fail "unsupported OS: $os (for Windows, use install.ps1)"
        ;;
esac

case "$arch" in
    x86_64 | amd64)
        arch_target="x86_64"
        ;;
    aarch64 | arm64)
        arch_target="aarch64"
        ;;
    *)
        fail "unsupported architecture: $arch"
        ;;
esac

target="${arch_target}-${os_target}"
archive="${BIN}-${target}.tar.gz"

if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
else
    base_url="https://github.com/${REPO}/releases/download/${VERSION}"
fi

if [ -n "${ROTKO_INSTALL_DIR:-}" ]; then
    install_dir="$ROTKO_INSTALL_DIR"
elif [ "$(id -u)" = "0" ]; then
    install_dir="/usr/local/bin"
else
    install_dir="${HOME}/.local/bin"
fi

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT INT TERM

echo "Downloading ${archive} (${VERSION})..."
download "${base_url}/${archive}" "${tmpdir}/${archive}"
download "${base_url}/sha256sums.txt" "${tmpdir}/sha256sums.txt"

expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "${tmpdir}/sha256sums.txt")"
[ -n "$expected" ] || fail "checksum entry not found for ${archive} in sha256sums.txt"

actual="$(sha256_file "${tmpdir}/${archive}")"
if [ "$actual" != "$expected" ]; then
    fail "checksum mismatch for ${archive} (expected ${expected}, got ${actual})"
fi

tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
[ -f "${tmpdir}/${BIN}" ] || fail "archive did not contain ${BIN}"

mkdir -p "$install_dir"
cp "${tmpdir}/${BIN}" "${install_dir}/${BIN}"
chmod 755 "${install_dir}/${BIN}"

"${install_dir}/${BIN}" --version
echo "Installed to ${install_dir}/${BIN}"

case ":${PATH}:" in
    *":${install_dir}:"*) ;;
    *)
        echo ""
        echo "Add ${install_dir} to your PATH:"
        echo "  export PATH=\"${install_dir}:\$PATH\""
        ;;
esac
