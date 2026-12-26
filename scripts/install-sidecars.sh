#!/usr/bin/env bash
# Installs the stable, beta and nightly zebrad sidecars downloaded from the
# zebrad-sidecars.yml artifacts into src-tauri/binaries, restoring the
# executable bit that artifacts drop, and checks each against its channel pin:
#
#   - zebrad-build-info.txt, when present, must name the pinned commit; nightly
#     and a custom-ref stable must have one;
#   - `zebrad --version` must report the pinned version (check_reported_version
#     in scripts/lib.sh, which deletes a mismatching binary);
#   - every channel's offline documentation (book/index.html, config.html,
#     changes.html under src-tauri/resources/zebra-docs/) must be present.
#
# A custom-ref stable development build (bundle.yml's `zebrad_ref` input) has
# no expected version: it must report `zebrad <something>`, its commit comes
# from --custom-commit, and on Linux a binary that does not run (probably a
# newer glibc than the ubuntu:22.04 container) only warns and sets runs=false,
# so the Linux install smoke tests are skipped.
#
# Pins come from the environment: {STABLE,BETA,NIGHTLY}_ZEBRAD_{VERSION,COMMIT}.
# Under GitHub Actions it writes `runs=` (and `short=` for a custom build) to
# $GITHUB_OUTPUT and the development build summary to $GITHUB_STEP_SUMMARY,
# each only if that variable is set. Used by release.yml (build and bundle_sign
# jobs) and bundle.yml.
#
# Usage: scripts/install-sidecars.sh --target TRIPLE [--exe-suffix SUFFIX]
#          [--from DIR] [--custom-ref REF --custom-commit SHA]
#          [--skip-docs-check]
#
#   --from DIR   holds one directory per channel, as download-artifact writes
#                them (default: $RUNNER_TEMP/sidecars)
#   --custom-ref an empty REF means a pinned build, so callers can pass the
#                workflow's (possibly empty) ref unconditionally

set -euo pipefail

die() {
    echo "::error::$*"
    exit 1
}

usage() {
    sed -n 's/^# \{0,1\}//; /^Usage:/,/^$/p' "$0" >&2
    exit 2
}

target=""
exe_suffix=""
from="${RUNNER_TEMP:+${RUNNER_TEMP}/sidecars}"
custom_ref=""
custom_commit=""
docs_check=true
while [ $# -gt 0 ]; do
    case "$1" in
        --target) target="${2:-}"; shift 2 || usage ;;
        --exe-suffix) exe_suffix="${2:-}"; shift 2 || usage ;;
        --from) from="${2:-}"; shift 2 || usage ;;
        --custom-ref) custom_ref="${2:-}"; shift 2 || usage ;;
        --custom-commit) custom_commit="${2:-}"; shift 2 || usage ;;
        --skip-docs-check) docs_check=false; shift ;;
        -h | --help) usage ;;
        *) echo "unknown argument: $1" >&2; usage ;;
    esac
done
[ -n "${target}" ] || die "install-sidecars: --target is required"
[ -n "${from}" ] || die "install-sidecars: --from is required outside GitHub Actions (no RUNNER_TEMP)"
if [ -n "${custom_ref}" ] && [ -z "${custom_commit}" ]; then
    die "install-sidecars: --custom-ref needs --custom-commit"
fi
from="$(cd "${from}" && pwd)" || die "install-sidecars: ${from} is not a directory"

cd "$(dirname "${BASH_SOURCE[0]}")/.."
# shellcheck source=scripts/lib.sh
. scripts/lib.sh

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

runs=true
for channel in stable beta nightly; do
    suffix=""
    [ "${channel}" = stable ] || suffix="-${channel}"
    prefix="$(tr '[:lower:]' '[:upper:]' <<<"${channel}")"
    version_var="${prefix}_ZEBRAD_VERSION"
    commit_var="${prefix}_ZEBRAD_COMMIT"
    expected_version="${!version_var:-}"
    expected_commit="${!commit_var:-}"
    custom=false
    if [ "${channel}" = stable ] && [ -n "${custom_ref}" ]; then
        custom=true
        expected_commit="${custom_commit}"
    fi
    [ "${custom}" = true ] || [ -n "${expected_version}" ] || die "install-sidecars: ${version_var} is not set"
    [ -n "${expected_commit}" ] || die "install-sidecars: ${commit_var} is not set"
    artifact="${from}/${channel}/zeal-zebrad${suffix}-${target}${exe_suffix}"
    sidecar="src-tauri/binaries/zeal-zebrad${suffix}-${target}${exe_suffix}"
    info="${from}/${channel}/zebrad-build-info.txt"
    [ -f "${artifact}" ] || die "the zebrad-${channel}-${target} artifact has no $(basename "${artifact}")"
    mkdir -p "$(dirname "${sidecar}")"
    cp "${artifact}" "${sidecar}"
    chmod +x "${sidecar}"
    if [ "${custom}" = true ] || [ "${channel}" = nightly ]; then
        test -s "${info}" || die "the zebrad-${channel}-${target} artifact has no zebrad-build-info.txt"
    fi
    if [ -f "${info}" ]; then
        cat "${info}"
        grep -qx "zebrad_commit=${expected_commit}" "${info}" \
            || die "${channel} zebrad-build-info.txt is not for Zebra commit ${expected_commit}"
    fi
    if [ "${custom}" = false ]; then
        check_reported_version "${sidecar}" "${expected_version}"
        "${sidecar}" --version | head -n 1
    else
        version_file="${work}/zebrad-version-${channel}.txt"
        if "${sidecar}" --version >"${version_file}" 2>&1; then
            cat "${version_file}"
            grep -q '^zebrad ' "${version_file}" \
                || die "the custom stable sidecar does not report 'zebrad <version>'"
        elif [ "${RUNNER_OS:-$(uname -s)}" = Linux ]; then
            cat "${version_file}"
            echo "::warning::the custom stable zebrad does not run in this ubuntu:22.04 container (probably a newer glibc); the Linux install smoke tests are skipped"
            runs=false
        else
            cat "${version_file}"
            die "the custom stable zebrad does not run"
        fi
    fi
    if [ "${docs_check}" = true ]; then
        for page in book/index.html config.html changes.html; do
            resource="src-tauri/resources/zebra-docs/${channel}/${page}"
            test -s "${resource}" || die "missing offline documentation ${resource}"
        done
    fi
done

echo "runs=${runs}"
[ -z "${GITHUB_OUTPUT:-}" ] || echo "runs=${runs}" >>"${GITHUB_OUTPUT}"

[ -n "${custom_ref}" ] || exit 0

info="${from}/stable/zebrad-build-info.txt"
version_string="$(sed -n 's/^zebrad_version=//p' "${info}")"
[ -z "${GITHUB_OUTPUT:-}" ] || echo "short=${custom_commit:0:7}" >>"${GITHUB_OUTPUT}"
echo "::warning title=Development build::stable zebrad from ${custom_ref} @ ${custom_commit} (${version_string}); beta and nightly remain pinned; unsigned and unverified, never release it"
[ -n "${GITHUB_STEP_SUMMARY:-}" ] || exit 0
{
    echo "## DEV BUILD (${target}): unsigned and unverified"
    echo
    echo "| | |"
    echo "| --- | --- |"
    echo "| stable zebrad ref | \`${custom_ref}\` |"
    echo "| stable Zebra commit | [\`${custom_commit}\`](https://github.com/ZcashFoundation/zebra/commit/${custom_commit}) |"
    echo "| stable zebrad --version | \`${version_string}\` |"
    echo "| beta zebrad | \`${BETA_ZEBRAD_VERSION:-}\` at \`${BETA_ZEBRAD_COMMIT:-}\` |"
    echo "| nightly zebrad | \`${NIGHTLY_ZEBRAD_VERSION:-}\` at \`${NIGHTLY_ZEBRAD_COMMIT:-}\` |"
    echo
    echo "> [!WARNING]"
    echo "> Stable was built from a Zebra git ref, not from a verified Zebra release, and nothing in this build is signed. Beta and nightly remain pinned. Use this build for testing only; never release or distribute it."
} >>"${GITHUB_STEP_SUMMARY}"
