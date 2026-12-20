#!/bin/sh
# Installs Reason Network for macOS or Linux. In a terminal it first hands over to Reason's own setup
# (https://reasonmachines.com/install.sh … network: sign in, create or join a network, and get its invite line);
# otherwise, or when told not to, it installs this engine on its own.
#
#   curl -fsSL <this url> | sh                      install, then set up
#   curl -fsSL <this url> | sh -s -- <team link>    install, then join that team
#   curl -fsSL <this url> | sh -s -- <team link> --as <name>     the same, non-interactive
#   curl -fsSL <this url> | sh -s -- init <team> --as <name>     install and start a team, non-interactive
#
# Environment: REASON_NETWORK_BIN_DIR (default ~/.local/bin), REASON_NETWORK_VERSION (a tag like v0.10.4; default latest), REASON_NETWORK_REPO,
# REASON_NETWORK_DOWNLOAD_BASE (a mirror serving the release files), REASON_NETWORK_NO_PROMPT (never ask anything: updates),
# REASON_NETWORK_NEWER_THAN (the version that is running: install only a later one, as the daemon's own updates do),
# REASON_NETWORK_SHA256SUMS (the archives' checksums, as lines of "<sha256>  <archive>", which the daemon's updates take
# from the release's signed manifest: the archive is checked against these, and its .sha256 file isn't downloaded).
set -eu

repo="${REASON_NETWORK_REPO:-reason-machines/reason-network}"
bin_dir="${REASON_NETWORK_BIN_DIR:-$HOME/.local/bin}"
version="${REASON_NETWORK_VERSION:-latest}"

say() { printf '%s\n' "$*"; }
die() { say "reason-network install: $*" >&2; exit 1; }
# Whether version $1 is later than $2, by their first three numbers, each as far as it is digits ("0.12.18-rc1" is 0,
# 12 and 18; one that is left out is 0). In sh alone: not every machine has awk.
later() {
  a="$1." b="$2."
  for i in 1 2 3; do
    x="${a%%.*}" y="${b%%.*}"
    a="${a#*.}" b="${b#*.}"
    x="${x%%[!0-9]*}" y="${y%%[!0-9]*}"
    [ "${x:-0}" -eq "${y:-0}" ] || { [ "${x:-0}" -gt "${y:-0}" ]; return; }
  done
  return 1
}

case "$(uname -s)" in
  Darwin) os=apple-darwin ;;
  Linux) os=unknown-linux-musl ;;
  *) die "reason-network runs on macOS and Linux here (on Windows, use install.ps1)" ;;
esac
case "$(uname -m)" in
  arm64 | aarch64) arch=aarch64 ;;
  x86_64 | amd64) arch=x86_64 ;;
  *) die "unsupported CPU: $(uname -m)" ;;
esac
target="$arch-$os"

# Starting fresh in a terminal: Reason's setup, the same as `curl -fsSL https://reasonmachines.com/install.sh | bash -s
# -- network`. You sign in to Reason in your browser, create or join a network there, and this computer's coding agents
# are set up; it ends with the invite line. Reason's CLI then installs and updates this engine. Never asked when joining
# with a link, for agents, or for updates.
if [ $# -eq 0 ] && [ -z "${REASON_NETWORK_NO_PROMPT:-}" ] && [ ! -e "$bin_dir/reason-network" ] && (exec </dev/tty) 2>/dev/null; then
  say "Reason Network: sign in to Reason in your browser (free: Google, GitHub, Apple or email), then create or join a network."
  printf 'Use your Reason account? [Y/n] '
  read -r answer </dev/tty || answer=n
  case "$answer" in
    [nN]*) ;;
    *)
      installer="$(curl -fsSL https://reasonmachines.com/install.sh)" || die "couldn't reach reasonmachines.com; try again"
      exec bash -c "$installer" install.sh network </dev/tty
      ;;
  esac
fi

if [ -n "${REASON_NETWORK_DOWNLOAD_BASE:-}" ]; then
  base="$REASON_NETWORK_DOWNLOAD_BASE"
elif [ "$version" = latest ]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/$version"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

archive="reason-network-$target.tar.gz"
say "Downloading reason-network for $target..."
curl -fsSL "$base/$archive" -o "$tmp/reason-network.tar.gz" || die "download failed ($base/$archive)"
if [ -n "${REASON_NETWORK_SHA256SUMS:-}" ]; then
  # The checksums the release's signed manifest gives (the daemon's updates check that): not the file next to the
  # archive, which whoever can change the archive can change too. Lines of "<sha256>  <archive>", as such a file has.
  want=""
  while read -r sum name; do
    if [ "$name" = "$archive" ]; then want="$sum"; fi
  done <<EOF
$REASON_NETWORK_SHA256SUMS
EOF
  [ -n "$want" ] || die "$archive isn't in the release's signed checksums; not installing"
else
  curl -fsSL "$base/$archive.sha256" -o "$tmp/sum" || die "checksum download failed; not installing"
  want="$(cut -d' ' -f1 < "$tmp/sum")"
fi
if command -v shasum >/dev/null 2>&1; then
  got="$(shasum -a 256 "$tmp/reason-network.tar.gz" | cut -d' ' -f1)"
else
  got="$(sha256sum "$tmp/reason-network.tar.gz" | cut -d' ' -f1)"
fi
[ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch; not installing"
# As whoever runs this owns it, not as the archive says (releases up to v0.12.3 say 1001): as root, tar otherwise gives it
# to that owner, which a restricted root (in a user namespace) can't.
tar --no-same-owner -xzf "$tmp/reason-network.tar.gz" -C "$tmp"
# macOS knows a program by its code signature when it asks whether it may reach the local network. A build signed by
# a developer team keeps that answer across updates; an unsigned one is a new program every time. So a signed
# reason-network is only ever replaced by one its team signed, and no other build is run at all: the signature is
# verified (the team's name on a build changed since it was signed, or signed by anyone else, proves nothing).
if [ "$os" = apple-darwin ] && [ -e "$bin_dir/reason-network" ] && command -v codesign >/dev/null 2>&1; then
  have="$(codesign -dv "$bin_dir/reason-network" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
  # A team's id is ten capitals and digits. Anything else there (an unsigned build's "not set" too) names no team, and
  # is put into no requirement, where it could say something of its own.
  case "$have" in
    *[!ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789]*) ;;
    ??????????) codesign --verify --strict -R="anchor apple generic and certificate leaf[subject.OU] = \"$have\"" \
         "$tmp/reason-network" 2>/dev/null ||
         die "this build isn't signed by $have, as the installed one is; keeping that one (try again later)" ;;
  esac
fi
new="$("$tmp/reason-network" --version 2>/dev/null)" || die "the downloaded binary doesn't run here; not installing"
# An update takes only a later version than the one running: a release serving an older build (one with a hole fixed
# since, say) doesn't get it put back.
if [ -n "${REASON_NETWORK_NEWER_THAN:-}" ]; then
  later "${new##* }" "$REASON_NETWORK_NEWER_THAN" ||
    die "the release is ${new##* }, which is not newer than $REASON_NETWORK_NEWER_THAN; keeping that one"
fi
mkdir -p "$bin_dir"
# A new file moved into place: whatever runs the old one (a hook, an agent's tools) never sees a half-written binary.
install -m 755 "$tmp/reason-network" "$bin_dir/.reason-network.new"
mv -f "$bin_dir/.reason-network.new" "$bin_dir/reason-network"
say "Installed $bin_dir/reason-network ($("$bin_dir/reason-network" --version))"

case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) say "Note: $bin_dir is not on your PATH. Add this to your shell profile:"
     say "  export PATH=\"$bin_dir:\$PATH\"" ;;
esac

rm -rf "$tmp"
trap - EXIT INT TERM

# Hand over to reason-network: on its own (without Reason sign-in), it asks a few questions in your terminal. Under
# `curl | sh` our stdin is the script, so read answers from the terminal itself when there is one.
# (In a subshell: in dash, Ubuntu's sh, a failed redirection on `:` would end the whole script.)
if [ -z "${REASON_NETWORK_NO_PROMPT:-}" ] && (exec </dev/tty) 2>/dev/null; then
  case "${1:-}" in
    "") exec "$bin_dir/reason-network" </dev/tty ;;
    -*|init|join|setup) exec "$bin_dir/reason-network" "$@" </dev/tty ;;
    *) exec "$bin_dir/reason-network" join "$@" </dev/tty ;;
  esac
fi
case "${1:-}" in
  "") say ""; say "Next, in a terminal: reason-network" ;;
  -*|init|join|setup) exec "$bin_dir/reason-network" "$@" ;;
  *) exec "$bin_dir/reason-network" join "$@" ;;
esac
