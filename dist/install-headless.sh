#!/usr/bin/env bash
# Installs, upgrades or uninstalls zeal-headless under systemd (docs/HEADLESS.md, "systemd").
# Run it as root from the folder the release tarball unpacks to
# (zeal-headless-<version>-<target>), which holds zeal-headless, zeal-headless.service and
# headless.example.toml next to this script:
#
#   sudo ./install-headless.sh install              # can be run again: it never overwrites the config
#   sudo ./install-headless.sh upgrade              # a new binary and unit, then a restart
#   sudo ./install-headless.sh uninstall [--purge]  # --purge also removes /etc/zeal and the user
#
# --dry-run prints each command instead of running it. --root DIR puts every path under DIR,
# for testing; under it the commands that act on the system (useradd, userdel, systemctl and
# the config check) are printed and skipped. /var/lib/zeal, the chain data, is never deleted.
set -euo pipefail

readonly USER_NAME=zeal
readonly BIN=/usr/local/bin/zeal-headless
readonly UNIT=/etc/systemd/system/zeal-headless.service
readonly OVERRIDES=/etc/systemd/system/zeal-headless.service.d
readonly CONF_DIR=/etc/zeal
readonly CONF=/etc/zeal/headless.toml
readonly SECRETS=/etc/zeal/secrets.env
readonly DATA=/var/lib/zeal

usage() {
  cat <<'EOF'
Usage: install-headless.sh [--dry-run] [--root DIR] install|upgrade|uninstall [--purge]

  install            add the zeal user, the binary, the unit, /etc/zeal/headless.toml (only
                     when missing) and /etc/zeal/secrets.env (only when missing), then check
  upgrade            replace the binary and the unit, check, then restart a running service
  uninstall          stop and disable the service, remove the unit and the binary
  uninstall --purge  also remove /etc/zeal and the zeal user
  --dry-run          print each command instead of running it
  --root DIR         put every path under DIR (testing); skip useradd, userdel, systemctl, check
EOF
}

dry_run=0
root=""
purge=0
cmd=""
while (($#)); do
  case "$1" in
    --dry-run) dry_run=1 ;;
    --root)
      (($# >= 2)) || { usage >&2; exit 2; }
      root="${2%/}"
      shift
      ;;
    --root=*) root="${1#--root=}"; root="${root%/}" ;;
    --purge) purge=1 ;;
    -h | --help) usage; exit 0 ;;
    install | upgrade | uninstall)
      [[ -z "$cmd" ]] || { usage >&2; exit 2; }
      cmd="$1"
      ;;
    *) printf 'install-headless.sh: unknown argument %s\n' "$1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done
[[ -n "$cmd" ]] || { usage >&2; exit 2; }
if ((purge)) && [[ "$cmd" != uninstall ]]; then
  printf 'install-headless.sh: --purge goes with uninstall only\n' >&2
  exit 2
fi
if [[ -n "$root" && "$root" != /* ]]; then
  printf 'install-headless.sh: --root must be an absolute path\n' >&2
  exit 2
fi

src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

note() { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }

# The path on this system: under --root, inside DIR.
p() { printf '%s%s' "$root" "$1"; }

# Runs a command, or prints it under --dry-run.
run() {
  if ((dry_run)); then
    printf '+'
    printf ' %q' "$@"
    printf '\n'
  else
    "$@"
  fi
}

# Runs a command that acts on the system rather than on a path: printed and skipped under --root.
run_system() {
  if [[ -n "$root" ]]; then
    printf '# skipped under --root:'
    printf ' %q' "$@"
    printf '\n'
  else
    run "$@"
  fi
}

# systemd is running: not in most containers, nor in a chroot.
have_systemd() { [[ -z "$root" && -d /run/systemd/system ]]; }

run_systemctl() {
  if [[ -n "$root" ]]; then
    run_system systemctl "$@"
  elif have_systemd; then
    run systemctl "$@"
  else
    note "systemd is not running here: skipping systemctl $*"
  fi
}

user_exists() { getent passwd "$USER_NAME" >/dev/null 2>&1; }

# The files the tarball ships next to this script.
need_sources() {
  local file missing=0
  for file in "$@"; do
    if [[ ! -f "$src/$file" ]]; then
      if ((dry_run)); then
        warn "$src/$file is missing (ignored under --dry-run)"
      else
        printf 'install-headless.sh: %s is missing: run me from the unpacked release tarball\n' \
          "$src/$file" >&2
        missing=1
      fi
    fi
  done
  ((missing == 0)) || exit 1
}

need_root() {
  if ((dry_run == 0)) && [[ -z "$root" ]] && ((EUID != 0)); then
    printf 'install-headless.sh: run me as root (sudo), or with --dry-run\n' >&2
    exit 1
  fi
}

# `check` as the service would run it: the zeal user, the unit's data folder, and the full path,
# which does not depend on sudo's secure_path.
run_check() {
  local check=(env "STATE_DIRECTORY=$DATA" "$BIN" check --config "$CONF")
  if [[ -n "$root" ]]; then
    run_system runuser -u "$USER_NAME" -- "${check[@]}"
  elif command -v runuser >/dev/null 2>&1; then
    run runuser -u "$USER_NAME" -- "${check[@]}"
  else
    run sudo -u "$USER_NAME" -- "${check[@]}"
  fi
}

install_binary_and_unit() {
  # install, not cp: it replaces the file instead of writing into it, which a running binary
  # refuses (ETXTBSY).
  run install -m 755 "$src/zeal-headless" "$(p "$BIN")"
  run install -m 644 "$src/zeal-headless.service" "$(p "$UNIT")"
}

do_install() {
  need_sources zeal-headless zeal-headless.service headless.example.toml
  if [[ -n "$root" ]]; then
    run install -d -m 755 "$(p /usr/local/bin)" "$(p /etc/systemd/system)"
  fi
  if [[ -n "$root" ]] || ! user_exists; then
    run_system useradd --system --user-group --shell /usr/sbin/nologin \
      --home-dir "$DATA" --no-create-home "$USER_NAME"
  else
    note "user $USER_NAME exists"
  fi
  install_binary_and_unit
  run install -d -m 755 "$(p "$CONF_DIR")"
  if [[ -e "$(p "$CONF")" ]]; then
    note "$CONF exists: left as it is"
  else
    run install -m 644 "$src/headless.example.toml" "$(p "$CONF")"
  fi
  if [[ -e "$(p "$SECRETS")" ]]; then
    note "$SECRETS exists: left as it is"
  else
    local template
    template="$(mktemp)"
    # shellcheck disable=SC2064 # the path is fixed now
    trap "rm -f '$template'" EXIT
    cat >"$template" <<'EOF'
# Read by zeal-headless.service (EnvironmentFile), root only. The URLs are secrets: keep them
# here rather than in headless.toml, whose webhook URLs are copied into launcher.json.
# ZEAL_WEBHOOK_URL=https://hooks.example.com/...
# ZEAL_HEARTBEAT_URL=https://heartbeat.example.com/...
EOF
    run install -m 600 "$template" "$(p "$SECRETS")"
  fi
  run_systemctl daemon-reload
  run_check
  cat <<EOF

Installed. Edit $CONF (nodes, [web] admin_token: see docs/HEADLESS.md) and
$SECRETS (webhook URLs), run the check above again, then start it:

  sudo systemctl enable --now zeal-headless
EOF
}

do_upgrade() {
  need_sources zeal-headless zeal-headless.service
  if [[ -z "$root" ]] && ((dry_run == 0)) && ! user_exists; then
    printf 'install-headless.sh: no %s user: run install first\n' "$USER_NAME" >&2
    exit 1
  fi
  install_binary_and_unit
  run_systemctl daemon-reload
  run_check
  warn "restarting zeal-headless restarts every node it runs: they are its children"
  run_systemctl try-restart zeal-headless
  cat <<EOF

Upgraded. A Zeal that moves launcher.json to a newer schema first keeps the old file as
$DATA/launcher.json.v<N>, N its schema version. To go back: stop the service, put
that copy back as launcher.json, then run upgrade from the older release's tarball.
EOF
}

do_uninstall() {
  if [[ -n "$root" ]] || have_systemd; then
    if [[ -n "$root" || -e "$UNIT" ]]; then
      run_systemctl disable --now zeal-headless
    fi
  else
    note "systemd is not running here: skipping systemctl disable --now zeal-headless"
  fi
  run rm -f "$(p "$UNIT")"
  run rm -rf "$(p "$OVERRIDES")"
  run_systemctl daemon-reload
  run rm -f "$(p "$BIN")"
  if ((purge)); then
    run rm -rf "$(p "$CONF_DIR")"
    if [[ -n "$root" ]] || user_exists; then
      run_system userdel "$USER_NAME"
    fi
  fi
  local size=""
  if [[ -d "$(p "$DATA")" ]]; then
    size="$(du -sh "$(p "$DATA")" 2>/dev/null | cut -f1 || true)"
  fi
  warn "$DATA is kept${size:+ ($size)}: it holds every node's chain data, hundreds of GB on"
  warn "Mainnet, and launcher.json, which holds the config's webhook URLs. Delete it by hand:"
  warn "  sudo rm -r $DATA"
}

need_root
case "$cmd" in
  install) do_install ;;
  upgrade) do_upgrade ;;
  uninstall) do_uninstall ;;
esac
