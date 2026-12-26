#!/usr/bin/env bash
# Packs the zeal-headless release tarball, zeal-headless-<version>-<target>.tar.gz, in OUT:
# the binary, dist/zeal-headless.service, dist/headless.example.toml,
# dist/install-headless.sh and docs/HEADLESS.md, in the folder
# zeal-headless-<version>-<target>. release.yml packs the release's tarballs with it;
# bundle.yml packs and installs one every week.
#
# The packed HEADLESS.md links to the other docs at the release's tag
# (https://github.com/ZcashFoundation/zebra-launcher/blob/v<version>/docs/...), and to
# the unit and the install script next to it, so its links work outside the checkout.
#
# Reproducible: the same inputs give the same bytes. Names are sorted, owners are 0:0,
# every mtime is SOURCE_DATE_EPOCH (by default the last commit's time), file modes are
# fixed (755 for the binary and the install script, 644 for the rest), and gzip records
# no name or time.
#
# The binary must embed the UI: its --version prints `ui <16 hex digits>`, not the
# placeholder a build without ZEAL_WEB_DIST (or ui/dist) embeds.
#
# Usage: scripts/pack-headless.sh --target T --version V --binary PATH --out DIR

set -euo pipefail

readonly REPO_URL=https://github.com/ZcashFoundation/zebra-launcher

usage() {
    echo "usage: pack-headless.sh --target TRIPLE --version VERSION --binary PATH --out DIR" >&2
    exit 2
}

target=""
version=""
binary=""
out=""
while [ $# -gt 0 ]; do
    case "$1" in
        --target | --version | --binary | --out)
            [ $# -ge 2 ] || usage
            case "$1" in
                --target) target="$2" ;;
                --version) version="$2" ;;
                --binary) binary="$2" ;;
                --out) out="$2" ;;
            esac
            shift 2
            ;;
        -h | --help) usage ;;
        *) echo "pack-headless: unknown argument $1" >&2; usage ;;
    esac
done
[ -n "${target}" ] && [ -n "${version}" ] && [ -n "${binary}" ] && [ -n "${out}" ] || usage

# Plain names only: they become a folder name and part of a URL.
[[ "${target}" =~ ^[A-Za-z0-9_.-]+$ ]] || { echo "pack-headless: bad target ${target}" >&2; exit 2; }
[[ "${version}" =~ ^[0-9A-Za-z.+-]+$ ]] || { echo "pack-headless: bad version ${version}" >&2; exit 2; }
[ -f "${binary}" ] || { echo "pack-headless: ${binary} does not exist" >&2; exit 1; }

binary="$(cd "$(dirname "${binary}")" && pwd)/$(basename "${binary}")"
mkdir -p "${out}"
out="$(cd "${out}" && pwd)"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"

if [ -z "${SOURCE_DATE_EPOCH:-}" ]; then
    # The release and bundle jobs run this as root in an ubuntu:22.04 container, on a
    # checkout the runner's user owns: git there refuses the repository as of dubious
    # ownership (CVE-2022-24765) unless it is marked safe. Mark only this repository,
    # for this one command.
    SOURCE_DATE_EPOCH="$(git -c safe.directory="${repo_root}" log -1 --format=%ct)"
fi
[[ "${SOURCE_DATE_EPOCH}" =~ ^[0-9]+$ ]] || {
    echo "pack-headless: SOURCE_DATE_EPOCH is not a number: ${SOURCE_DATE_EPOCH}" >&2
    exit 1
}

reported="$("${binary}" --version)"
echo "${reported}"
if ! grep -qE '^ui [0-9a-f]{16}$' <<< "${reported}"; then
    echo "::error::zeal-headless embedded no UI: its --version says placeholder"
    exit 1
fi

name="zeal-headless-${version}-${target}"
stage="$(mktemp -d)"
trap 'rm -rf "${stage}"' EXIT
dir="${stage}/${name}"
mkdir "${dir}"

cp "${binary}" "${dir}/zeal-headless"
cp dist/zeal-headless.service dist/headless.example.toml dist/install-headless.sh "${dir}/"

# The links, rewritten: ../dist/X to X (shipped next to it), any other ../X to the tag's X,
# and a doc next to it (X.md or X.md#anchor) to the tag's docs/X.md.
blob="${REPO_URL}/blob/v${version}"
sed -E \
    -e 's#\]\(\.\./dist/([^)]*)\)#](\1)#g' \
    -e "s#\\]\\(\\.\\./([^)]*)\\)#](${blob}/\\1)#g" \
    -e "s#\\]\\(([A-Za-z0-9_.-]+\\.md)(\\#[^)]*)?\\)#](${blob}/docs/\\1\\2)#g" \
    docs/HEADLESS.md > "${dir}/HEADLESS.md"

for file in zeal-headless.service headless.example.toml install-headless.sh; do
    [ -f "${dir}/${file}" ] || { echo "pack-headless: ${file} missing from dist/" >&2; exit 1; }
done
# Every link left is absolute, an anchor, or a file shipped next to it.
broken=0
while IFS= read -r link; do
    target_file="${link#*](}"
    target_file="${target_file%)}"
    if [ ! -f "${dir}/${target_file}" ]; then
        echo "pack-headless: the packed HEADLESS.md links to ${target_file}, which is not packed" >&2
        broken=1
    fi
done < <(grep -oE '\]\([^)]*\)' "${dir}/HEADLESS.md" | grep -vE '\]\((https?:|#)' || true)
[ "${broken}" = 0 ] || exit 1

chmod 755 "${dir}" "${dir}/zeal-headless" "${dir}/install-headless.sh"
chmod 644 "${dir}/zeal-headless.service" "${dir}/headless.example.toml" "${dir}/HEADLESS.md"

tarball="${out}/${name}.tar.gz"
tar -C "${stage}" --sort=name --mtime="@${SOURCE_DATE_EPOCH}" \
    --owner=0 --group=0 --numeric-owner -cf - "${name}" \
    | gzip -n -9 > "${tarball}"
echo "Packed ${tarball}"
sha256sum "${tarball}"
