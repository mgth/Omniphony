#!/usr/bin/env bash
# The script of the install-linux-deps action (action.yml says what PACKAGES,
# MODE and PIPEWIRE take). Run from the root of the checkout.
#
# No pipefail: the pipelines below are checked by what they produce.
set -e

MINIMUM=0.3.65
read -r -d '' -a packages <<<"$PACKAGES" || true
if [ "${#packages[@]}" -eq 0 ]; then
  echo "no package to install" >&2
  exit 1
fi
case "$PIPEWIRE" in
  require | print | ignore) ;;
  *) echo "unknown pipewire check: '$PIPEWIRE'" >&2; exit 1 ;;
esac

# retry <attempts> <seconds between two> <what it is, for the error> <command…>
retry() {
  local attempts=$1 pause=$2 what=$3 attempt
  shift 3
  for ((attempt = 1; ; attempt++)); do
    if "$@"; then
      return 0
    fi
    if [ "$attempt" -eq "$attempts" ]; then
      echo "$what failed after $attempt attempts" >&2
      return 1
    fi
    sleep "$pause"
  done
}

# `apt-get update` can hang rather than fail when a mirror is unwell, so it is
# bounded: a retry loop is useless against a command that never returns.
#
# The install is NOT capped, deliberately. The archive mirror is often merely
# slow — a 27 MB package crawling at a few hundred kB/s is not a stall, and a
# per-command cap turns a slow run into a failed one (it did: exit 124
# mid-download). `timeout-minutes` on the job is the right backstop for a
# genuine stall; here we only retry, so a dropped download gets another go.
bounded_update() { sudo timeout 180 apt-get update; }
install_packages() { sudo apt-get install -y "${packages[@]}"; }
update_and_install() { bounded_update && install_packages; }

# The PPA is added by hand, not with add-apt-repository: that tool fetches the
# archive's signing key through Launchpad's API, which answers 500
# (GPGKeyTemporarilyNotFoundError) whenever Launchpad is unwell — as it was on
# 2026-09-21, for hours. The key is vendored instead
# (.github/keys/pipewire-upstream-ppa.asc, fingerprint
# FC43B7352BCC0EC8AF2EEB8B25088A0359807596, the one the API reports for the PPA
# and the one its InRelease is signed with), so only the archive host itself is
# needed.
add_ppa_with_vendored_key() {
  local suite
  sudo install -d -m 755 /etc/apt/keyrings
  gpg --dearmor < .github/keys/pipewire-upstream-ppa.asc \
    | sudo tee /etc/apt/keyrings/pipewire-upstream-ppa.gpg > /dev/null
  suite="$(. /etc/os-release && echo "$VERSION_CODENAME")"
  echo "deb [signed-by=/etc/apt/keyrings/pipewire-upstream-ppa.gpg] https://ppa.launchpadcontent.net/pipewire-debian/pipewire-upstream/ubuntu $suite main" \
    | sudo tee /etc/apt/sources.list.d/pipewire-upstream.list > /dev/null
}

# `apt-get update` exits 0 when the PPA answers 503 (it only warns and keeps
# the stock index), and the install then picks Ubuntu's 0.3.48, which libspa
# refuses long after this step passed. Launchpad does answer 503
# intermittently, so the update is retried until the candidate version
# actually comes from the PPA.
update_from_ppa() {
  local candidate
  sudo apt-get update || return 1
  candidate="$(apt-cache policy libpipewire-0.3-dev | awk '/Candidate:/ { print $2 }')"
  if [ -n "$candidate" ] && dpkg --compare-versions "$candidate" ge "$MINIMUM"; then
    echo "PipeWire candidate from the PPA: $candidate"
    return 0
  fi
  echo "PipeWire candidate is '$candidate' (the PPA index was not fetched); retrying" >&2
  return 1
}

case "$MODE" in
  archive)
    retry 3 10 "apt-get update" bounded_update
    retry 3 10 "apt-get install" install_packages
    ;;
  archive-joint)
    retry 3 10 "apt-get" update_and_install
    ;;
  ppa-launchpad)
    retry 3 10 "adding the PipeWire PPA" \
      sudo add-apt-repository ppa:pipewire-debian/pipewire-upstream -y
    retry 3 10 "apt-get update" sudo apt-get update
    install_packages
    ;;
  ppa-vendored-key)
    add_ppa_with_vendored_key
    retry 8 20 "fetching the PipeWire PPA's index" update_from_ppa
    install_packages
    ;;
  *)
    echo "unknown mode: '$MODE'" >&2
    exit 1
    ;;
esac

if [ "$PIPEWIRE" = ignore ]; then
  exit 0
fi
installed="$(dpkg-query -W -f='${Version}' libpipewire-0.3-dev)"
if [ "$PIPEWIRE" = require ] && ! dpkg --compare-versions "$installed" ge "$MINIMUM"; then
  echo "libpipewire-0.3-dev $installed installed; Omniphony supports >= $MINIMUM" >&2
  exit 1
fi
echo "libpipewire-0.3-dev $installed"
