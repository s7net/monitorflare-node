#!/bin/sh
# Installs, updates or removes the MonitorFlare node. Your own MonitorFlare serves this file:
#   curl -fsSL https://status.example.com/node.sh | sh -s -- <token>      install, or change the token
#   curl -fsSL https://status.example.com/node.sh | sh                    update
#   curl -fsSL https://status.example.com/node.sh | sh -s -- uninstall    remove everything
set -eu

BIN=/usr/local/bin/monitorflare-node
CONF=/etc/monitorflare-node.env
UNIT=/etc/systemd/system/monitorflare-node.service

say() { printf '%s\n' "$*"; }
fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }
fetch() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 3 --connect-timeout 15 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then wget -q -T 15 -O "$2" "$1"
  else fail "curl or wget is needed"; fi
}

uninstall() {
  systemctl disable --now monitorflare-node >/dev/null 2>&1 || true
  rm -f "$BIN" "$CONF" "$UNIT"
  systemctl daemon-reload
  say "MonitorFlare node was removed from this server."
}

install_node() {
  url=${MF_URL:-}
  token=${1:-}
  case $url in https://*|http://127.0.0.1:*) ;; *) fail "run the command that the panel shows" ;; esac
  case $token in
    '') [ -f "$CONF" ] || fail "the token is missing; copy the whole command from the panel" ;;
    *[!a-zA-Z0-9.]*) fail "the token is not valid; copy the whole command from the panel" ;;
  esac
  case $(uname -m) in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "there is no build for $(uname -m) yet" ;;
  esac

  # Next to where it goes, so the last step is a rename and a running copy is never half written.
  work=$(mktemp -d /usr/local/bin/.monitorflare-node.XXXXXX)
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' INT TERM
  if [ -n "${MF_BIN:-}" ]; then
    cp "$MF_BIN" "$work/node"
  else
    say "Downloading..."
    fetch "$url/node/monitorflare-node-$arch" "$work/node" || fail "could not download the program from $url"
    fetch "$url/node/monitorflare-node-$arch.sha256" "$work/sum" || fail "could not download the checksum from $url"
    [ "$(cut -d' ' -f1 "$work/sum")" = "$(sha256sum "$work/node" | cut -d' ' -f1)" ] || fail "the download is damaged; run the command again"
  fi
  chmod 755 "$work/node"

  [ -n "$token" ] || token=$(sed -n 's/^MF_TOKEN=//p' "$CONF")
  # Asked before anything changes, so a wrong token leaves a working installation alone.
  port=$(MF_URL=$url MF_TOKEN=$token "$work/node" --check) || fail "MonitorFlare did not accept this server"

  (umask 077; printf 'MF_URL=%s\nMF_TOKEN=%s\n' "$url" "$token" > "$work/env")
  mv -f "$work/env" "$CONF"
  mv -f "$work/node" "$BIN"

  # systemd before 235 cannot make a user by itself.
  version=$(systemctl --version | sed -n '1s/^systemd \([0-9]*\).*/\1/p')
  if [ "${version:-0}" -ge 235 ]; then user='DynamicUser=yes'; else user='User=nobody'; fi
  cat > "$UNIT" <<UNIT_END
[Unit]
Description=MonitorFlare node
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=0

[Service]
ExecStart=$BIN
EnvironmentFile=$CONF
$user
Restart=always
RestartSec=10
# 77: this server was removed in the panel.
RestartPreventExitStatus=77
Nice=10
MemoryMax=48M
TasksMax=32
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=read-only
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=

[Install]
WantedBy=multi-user.target
UNIT_END
  if command -v restorecon >/dev/null 2>&1; then restorecon "$BIN" "$CONF" "$UNIT" >/dev/null 2>&1 || true; fi
  systemctl daemon-reload
  systemctl enable monitorflare-node >/dev/null 2>&1
  systemctl restart monitorflare-node

  if [ "$port" != 0 ]; then
    if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q '^Status: active'; then
      ufw allow "$port/tcp" >/dev/null && say "Opened port $port in ufw."
    elif command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
      firewall-cmd -q --permanent --add-port="$port/tcp" && firewall-cmd -q --reload && say "Opened port $port in firewalld."
    fi
    say "If your provider has its own firewall, open TCP port $port there too."
  fi
  sleep 2
  systemctl is-active --quiet monitorflare-node || fail "it did not start; see: journalctl -u monitorflare-node"
  say "Done. This server now shows in MonitorFlare."
}

# In a function, so a download that stops halfway runs nothing.
main() {
  [ "$(uname -s)" = Linux ] || fail "only Linux is supported"
  if [ "$(id -u)" != 0 ]; then
    command -v sudo >/dev/null 2>&1 || fail "run it as root"
    # The script comes through a pipe, so it is fetched again for sudo to run.
    self=$(mktemp)
    fetch "${MF_URL:?run the command that the panel shows}/node.sh" "$self"
    code=0
    sudo sh "$self" "$@" || code=$?
    rm -f "$self"
    exit "$code"
  fi
  [ -d /run/systemd/system ] || fail "this server does not use systemd, which the node needs"
  if [ "${1:-}" = uninstall ]; then uninstall; else install_node "${1:-}"; fi
}

main "$@"
