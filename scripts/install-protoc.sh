#!/usr/bin/env bash
# Installs the protobuf compiler (protoc) pinned in .github/tool-versions.env
# from its GitHub release zip, checked against the PROTOC_SHA256_<PLATFORM> pin
# before it is unpacked, and puts its bin directory first on PATH for the later
# steps of the job (through GITHUB_PATH). The source builds of zebrad in
# zebrad-sidecars.yml need it; this replaces arduino/setup-protoc, which
# resolved a moving `23.x` and checked no hash. The whole release tree is kept:
# protoc finds the well-known .proto files in the include/ directory next to
# its bin/.
#
# Usage: scripts/install-protoc.sh [--platform KEY] [--dest DIR] [--pins FILE] [--dry-run]
#   --platform KEY  X86_64_LINUX, AARCH64_LINUX, X86_64_MACOS, AARCH64_MACOS or
#                   X86_64_WINDOWS (default: from uname)
#   --dest DIR      where to unpack the release (default: $RUNNER_TEMP/protoc,
#                   else $TMPDIR/protoc, else /tmp/protoc); emptied first
#   --pins FILE     the pins to read (default: this repository's .github/tool-versions.env)
#   --dry-run       print the download, its expected hash and the PATH line; fetch nothing
#
# Environment: GITHUB_PATH, appended to when set (printed otherwise).
# Requires: bash, curl, unzip (or 7z), sha256sum or shasum.

set -euo pipefail

die() {
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
        echo "::error::$*"
    fi
    echo "install-protoc: error: $*" >&2
    exit 1
}

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
platform=""
dest="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/protoc"
pins="${repo_root}/.github/tool-versions.env"
dry_run=false
while [ $# -gt 0 ]; do
    case "$1" in
        --platform) [ $# -ge 2 ] || die "--platform needs a value"; platform="$2"; shift 2 ;;
        --dest) [ $# -ge 2 ] || die "--dest needs a directory"; dest="$2"; shift 2 ;;
        --pins) [ $# -ge 2 ] || die "--pins needs a file"; pins="$2"; shift 2 ;;
        --dry-run) dry_run=true; shift ;;
        -h | --help) sed -n '2,/^$/{s/^# \{0,1\}//p;}' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) die "unknown argument: $1 (see --help)" ;;
    esac
done

# The pins, read as install-pinned-tools.sh reads them: KEY=value lines, `#`
# comments and blank lines skipped, CRs dropped.
[ -f "${pins}" ] || die "${pins} does not exist"
while IFS= read -r line || [ -n "${line}" ]; do
    line="${line%$'\r'}"
    case "${line}" in
        '' | '#'*) continue ;;
    esac
    [[ "${line}" =~ ^[A-Z][A-Z0-9_]*= ]] || die "malformed line in ${pins}: ${line}"
    export "${line?}"
done < "${pins}"
[ -n "${PROTOC_VERSION:-}" ] || die "PROTOC_VERSION is not in ${pins}"

if [ -z "${platform}" ]; then
    case "$(uname -s)-$(uname -m)" in
        Linux-x86_64) platform=X86_64_LINUX ;;
        Linux-aarch64 | Linux-arm64) platform=AARCH64_LINUX ;;
        Darwin-x86_64) platform=X86_64_MACOS ;;
        Darwin-arm64) platform=AARCH64_MACOS ;;
        MINGW*-x86_64 | MSYS*-x86_64 | CYGWIN*-x86_64) platform=X86_64_WINDOWS ;;
        *) die "no pinned protoc for $(uname -s) $(uname -m)" ;;
    esac
fi
# The release names each platform its own way.
case "${platform}" in
    X86_64_LINUX) asset_platform=linux-x86_64; exe="" ;;
    AARCH64_LINUX) asset_platform=linux-aarch_64; exe="" ;;
    X86_64_MACOS) asset_platform=osx-x86_64; exe="" ;;
    AARCH64_MACOS) asset_platform=osx-aarch_64; exe="" ;;
    X86_64_WINDOWS) asset_platform=win64; exe=.exe ;;
    *) die "unknown --platform ${platform}" ;;
esac
var="PROTOC_SHA256_${platform}"
want="${!var:-}"
[ -n "${want}" ] || die "${var} is not in ${pins}"

asset="protoc-${PROTOC_VERSION}-${asset_platform}.zip"
url="https://github.com/protocolbuffers/protobuf/releases/download/v${PROTOC_VERSION}/${asset}"
if command -v cygpath > /dev/null 2>&1; then
    dest="$(cygpath -u "${dest}")"
fi
bin="${dest}/bin"
path_line="${bin}"
if command -v cygpath > /dev/null 2>&1; then
    path_line="$(cygpath -w "${bin}")"
fi

echo "install-protoc: protoc ${PROTOC_VERSION} for ${platform}, pins ${pins}"
if [ "${dry_run}" = true ]; then
    echo "would fetch ${url}"
    echo "    sha256 ${want} (${var}); unpack into ${dest}"
    echo "PATH: would add ${path_line}"
    exit 0
fi

sha256_of() {
    # From stdin, as in install-pinned-tools.sh (Windows paths and sha256sum).
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum < "$1" | cut -d' ' -f1
    else
        shasum -a 256 < "$1" | cut -d' ' -f1
    fi
}

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
curl --proto '=https' --tlsv1.2 -sSfL --retry 3 -o "${work}/${asset}" "${url}"
got="$(sha256_of "${work}/${asset}")"
[ "${got}" = "${want}" ] || die "${asset} has sha256 ${got}, expected ${want} (${var})"
echo "${asset}: sha256 ${got} OK"

rm -rf "${dest}"
mkdir -p "${dest}"
if command -v unzip > /dev/null 2>&1; then
    unzip -q -o "${work}/${asset}" -d "${dest}"
elif command -v 7z > /dev/null 2>&1; then
    7z x -y -o"${dest}" "${work}/${asset}" > /dev/null
else
    die "neither unzip nor 7z is installed"
fi
chmod +x "${bin}/protoc${exe}"

# `libprotoc 23.4`; Windows may end the line with a CR.
reported="$("${bin}/protoc${exe}" --version | tr -d '\r')"
[ "${reported}" = "libprotoc ${PROTOC_VERSION}" ] \
    || die "protoc --version is '${reported}', expected libprotoc ${PROTOC_VERSION}"
echo "${reported}"

if [ -n "${GITHUB_PATH:-}" ]; then
    printf '%s\n' "${path_line}" >> "${GITHUB_PATH}"
else
    echo "PATH: add ${path_line}"
fi
