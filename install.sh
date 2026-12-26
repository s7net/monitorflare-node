#!/bin/sh
# Installs, updates or removes the MonitorFlare node. Your own MonitorFlare serves this file:
#   curl -fsSL https://status.example.com/node.sh | sh -s -- <token>      install, or change the token
#   curl -fsSL https://status.example.com/node.sh | sh                    update
#   curl -fsSL https://status.example.com/node.sh | sh -s -- uninstall    remove everything
set -eu

BIN=/usr/local/bin/monitorflare-node
COMMAND=/usr/local/bin/mf-node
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
  rm -f "$BIN" "$COMMAND" "$CONF" "$UNIT"
  systemctl daemon-reload
  say "MonitorFlare node was removed from this server."
}

# The command people type on the server afterwards.
write_command() {
  cat > "$1" <<'COMMAND_END'
#!/bin/sh
# Looks after the MonitorFlare node on this server. Written by its installer.
set -eu
BIN=/usr/local/bin/monitorflare-node
CONF=/etc/monitorflare-node.env
SERVICE=monitorflare-node

help() {
  cat <<'HELP_END'
mf-node: the MonitorFlare node on this server

  mf-node status      is it running, which version, and its last messages
  mf-node test        can it reach your MonitorFlare?
  mf-node logs        follow its messages (Ctrl+C to leave)
  mf-node update      install the newest version
  mf-node restart     start it again
  mf-node stop        stop it until "mf-node start" or the next reboot
  mf-node start       start it
  mf-node version     the installed version
  mf-node uninstall   remove it from this server
HELP_END
}
setting() { sed -n "s/^$1=//p" "$CONF"; }
fail() { printf 'Error: %s\n' "$*" >&2; exit 1; }

status() {
  state=$(systemctl is-active "$SERVICE" || true)
  if [ "$state" = active ]; then state="running since $(systemctl show -p ActiveEnterTimestamp "$SERVICE" | cut -d= -f2-)"; fi
  printf 'State:    %s\nVersion:  %s\nPanel:    %s\n\nLast messages:\n' "$state" "$("$BIN" --version)" "$(setting MF_URL)"
  journalctl -u "$SERVICE" -n 5 --no-pager -o short-iso
  systemctl is-active --quiet "$SERVICE"
}
test_panel() {
  MF_URL=$(setting MF_URL) MF_TOKEN=$(setting MF_TOKEN) "$BIN" --check >/dev/null || exit 1
  echo "Connected: $(setting MF_URL) accepts this server."
}
update() {
  url=$(setting MF_URL)
  old=$("$BIN" --version)
  script=$(mktemp)
  trap 'rm -f "$script"' EXIT
  if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 3 --connect-timeout 15 -o "$script" "$url/node.sh"
  else wget -q -T 15 -O "$script" "$url/node.sh"; fi || fail "could not reach $url"
  sh "$script"
  new=$("$BIN" --version)
  if [ "$old" = "$new" ]; then echo "Version $new was already the newest."; else echo "Updated from $old to $new."; fi
}
uninstall() {
  systemctl disable --now "$SERVICE" >/dev/null 2>&1 || true
  rm -f "$BIN" "$CONF" "/etc/systemd/system/$SERVICE.service" /usr/local/bin/mf-node
  systemctl daemon-reload
  echo "MonitorFlare node was removed from this server."
}

# In a function, because an update replaces this file while it runs.
main() {
  case ${1:-help} in
    help|-h|--help) help; exit ;;
    version|-v|--version) "$BIN" --version; exit ;;
    status|test|logs|update|restart|stop|start|uninstall) ;;
    *) help >&2; exit 2 ;;
  esac
  if [ "$(id -u)" != 0 ]; then
    command -v sudo >/dev/null 2>&1 || fail "run it as root"
    exec sudo /usr/local/bin/mf-node "$@"
  fi
  case $1 in
    status) status ;;
    test) test_panel ;;
    logs) exec journalctl -u "$SERVICE" -n 50 -f -o short-iso ;;
    update) update ;;
    uninstall) uninstall ;;
    *) systemctl "$1" "$SERVICE"; echo "Done: $1" ;;
  esac
  exit
}
main "$@"
COMMAND_END
  chmod 755 "$1"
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
  write_command "$work/command"
  mv -f "$work/command" "$COMMAND"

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
  if command -v restorecon >/dev/null 2>&1; then restorecon "$BIN" "$COMMAND" "$CONF" "$UNIT" >/dev/null 2>&1 || true; fi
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
  say "Type mf-node to see what you can do here, for example: mf-node status"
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
