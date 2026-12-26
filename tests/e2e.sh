#!/bin/bash
# Installs the node on this machine with systemd against a local MonitorFlare on port 8799, in both modes, and removes it.
# Usage: tests/e2e.sh <program>. With PUBLISHED=1 it runs the command from the panel instead, with the released files.
set -Eeuo pipefail
exec 3>&1
trap 'echo "::error::line $LINENO: $(sudo journalctl -u monitorflare-node -n 20 --no-pager -o cat 2>&1 | tr "\n" "~")"' ERR
P=http://127.0.0.1:8799
say() { echo "== $*" >&3; }
COOKIE="auth=$(curl -fsS $P/api/auth/login -H 'Content-Type: application/json' -d '{"username":"admin","password":"local-test-only"}' | jq -r .token)"
api() { curl -fsS -H "cookie: $COOKIE" -H 'Content-Type: application/json' "$@"; }
field() { api $P/api/admin/nodes | jq -r ".nodes[] | select(.id == \"$1\") | $2"; }
# wait_for <seconds> <id> <jq filter> <expected>
wait_for() { for _ in $(seq "$1"); do [ "$(field "$2" "$3")" = "$4" ] && return; sleep 1; done; echo "::error::$3 is $(field "$2" "$3"), not $4; $(api $P/api/admin/nodes | jq -c .)"; return 1; }
if [ -n "${PUBLISHED:-}" ]; then install() { curl -fsSL $P/node.sh | sh -s -- "$@"; }
else install() { sudo MF_URL=$P MF_BIN="$BIN" sh install.sh "$@"; }; BIN=$(realpath "$1"); fi

say "a wrong token changes nothing"
if install abc.def; then echo "::error::a wrong token was accepted"; exit 1; fi
[ ! -e /etc/monitorflare-node.env ] && [ ! -e /usr/local/bin/monitorflare-node ]

say "the server sends"
new=$(api $P/api/admin/nodes -d '{"name":"push","every":1}'); id=$(jq -r .id <<<"$new")
install "$(jq -r .token <<<"$new")"
[ "$(field "$id" .state)" = up ]
[ "$(sudo stat -c %a /etc/monitorflare-node.env)" = 600 ]
systemctl is-enabled -q monitorflare-node
wait_for 150 "$id" '.last != null' true
field "$id" . | jq -e --argjson cores "$(nproc)" --arg host "$(hostname)" '.info.cores == $cores and .info.host == $host and .last[7] > 1 and .last[19] > 1 and (.last | length) == 51 and .last[27] > 0 and .last[40] > 0 and (.info.units | length) > 2 and (.info.cards | length) > 0 and (.info.ports | map(.[0]) | index(8799)) != null and (.info.busy | length) == $cores and (.info.top | length) > 3 and (.info.disks | length) > 0 and .info.disks[0][0] == "/"'
pid=$(systemctl show -p MainPID --value monitorflare-node)
[ "$(ps -o user= -p "$pid")" != root ]
used=$(awk -v k="$(getconf CLK_TCK)" '{print ($14 + $15) * 1000 / k}' "/proc/$pid/stat"); age=$(ps -o etimes= -p "$pid" | tr -d ' ')
echo "::notice::memory $(awk '/VmRSS/{print $2}' "/proc/$pid/status") kB (private $(sudo awk '/^Private/{s+=$2} END{print s}' "/proc/$pid/smaps_rollup") kB), CPU $used ms in $age s, $(sudo ls "/proc/$pid/task" | wc -l) thread(s)"
[ "$(awk '/VmRSS/{print $2}' "/proc/$pid/status")" -lt 16000 ]

say "live numbers while the page is open"
# live_for <seconds> <id>: asks like an open page until a reading arrives.
live_for() { for _ in $(seq "$1"); do api "$P/api/admin/nodes/$2/live" | jq -e '.supported and .at > 0 and (.point | length) == 51 and .info.cores > 0' >/dev/null && return; sleep 1; done; echo "::error::no live numbers: $(api "$P/api/admin/nodes/$2/live" | head -c 300)"; return 1; }
live_for 20 "$id"
first=$(api "$P/api/admin/nodes/$id/live" | jq .at); sleep 7
api "$P/api/admin/nodes/$id/live" | jq -e --argjson first "$first" '.at > $first' >/dev/null || { echo "::error::no new reading since $first: $(api "$P/api/admin/nodes/$id/live" | jq -c .at) $(tail -5 "$RUNNER_TEMP/log" | tr '\n' '~')"; exit 1; }
# Every second when the page wants that, and nothing any more once it is closed.
api "$P/api/admin/nodes/$id/live?every=1" >/dev/null; sleep 6; first=$(api "$P/api/admin/nodes/$id/live?every=1" | jq .at); sleep 3
api "$P/api/admin/nodes/$id/live?every=1" | jq -e --argjson first "$first" '.at > $first + 1' >/dev/null
api "$P/api/admin/nodes/$id/live?every=0" >/dev/null; sleep 3
api "$P/api/admin/nodes/$id/live?every=1" | jq -e '.supported and .at == null' >/dev/null

# The released program and the panel of a new release may be some minutes apart, so this is for the one built here.
if [ -z "${PUBLISHED:-}" ]; then
say "an agent checks services"
service() { api $P/api/services -d "$1" | jq -r '.id // .service.id'; }
good=$(service '{"name":"good","url":"http://127.0.0.1:8799/api/version","method":"GET","timeout":5000,"expectedStatus":200,"checkType":"direct","keyword":"mf-build"}')
bad=$(service '{"name":"bad","url":"127.0.0.1:1","method":"GET","timeout":2000,"expectedStatus":200,"checkType":"tcp"}')
api -X PUT $P/api/admin/agents -d "{\"nodes\":[\"$id\"],\"services\":[\"$good\",\"$bad\"]}" >/dev/null
seen=
for _ in $(seq 130); do seen=$(api $P/api/admin/agents | jq -c --arg g "$good" --arg b "$bad" '[.services[] | select(.id == $g or .id == $b) | {n: .name, ok: .ballots[0].ok}] | sort_by(.n) | map(.ok)'); [ "$seen" = '[false,true]' ] && break; sleep 1; done
[ "$seen" = '[false,true]' ] || { echo "::error::agent results: $(api $P/api/admin/agents | jq -c .)"; exit 1; }
echo "::notice::memory with checks $(awk '/VmRSS/{print $2}' "/proc/$pid/status") kB"
for s in "$good" "$bad"; do curl -fsS -X DELETE -H "cookie: $COOKIE" "$P/api/services/$s" >/dev/null; done
fi

say "running it again without a token updates it"
install
sleep 1; [ "$(systemctl show -p MainPID --value monitorflare-node)" != "$pid" ]

say "the mf-node command"
mf-node status | grep "^State: *running" >/dev/null
mf-node test | grep "^Connected" >/dev/null
mf-node | grep "mf-node update" >/dev/null
if mf-node nonsense 2>/dev/null; then exit 1; fi
mf-node stop; if systemctl is-active -q monitorflare-node; then exit 1; fi
if mf-node status >/dev/null; then exit 1; fi
mf-node start; systemctl is-active -q monitorflare-node
# A new release is out some minutes before the panel that installs it, so the released one is compared with the panel.
if [ -n "${PUBLISHED:-}" ]; then wanted=$(api $P/api/admin/nodes | jq -r .version); else wanted=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1); fi
[ "$(mf-node version)" = "$wanted" ]
# The panel hands out released files only.
if [ -n "${PUBLISHED:-}" ]; then mf-node update | grep "already the newest" >/dev/null; fi

say "MonitorFlare asks"
new=$(api $P/api/admin/nodes -d '{"name":"pull","mode":"pull","every":1,"address":"127.0.0.1","port":9797}'); other=$(jq -r .id <<<"$new")
install "$(jq -r .token <<<"$new")"
for _ in $(seq 20); do ss -ltn | grep -q :9797 && break; sleep 1; done
# Nothing is said to someone without the key.
[ -z "$(printf 'GET / HTTP/1.1\r\n\r\n' | timeout 8 nc 127.0.0.1 9797 | head -c 100)" ]
curl -fsS "$P/__scheduled?cron=*+*+*+*+*" >/dev/null
wait_for 10 "$other" .state up
[ "$(field "$other" .closed)" = false ]
live_for 3 "$other"

say "removed in the panel: it stops by itself"
curl -fsS -X DELETE -H "cookie: $COOKIE" "$P/api/admin/nodes/$other" >/dev/null
sudo systemctl restart monitorflare-node
for _ in $(seq 15); do systemctl is-active -q monitorflare-node || break; sleep 1; done
sleep 12; ! systemctl is-active -q monitorflare-node

say "uninstall leaves nothing"
mf-node uninstall
install uninstall
for f in /usr/local/bin/monitorflare-node /etc/monitorflare-node.env /etc/systemd/system/monitorflare-node.service; do [ ! -e "$f" ]; done
ls -A /usr/local/bin | { ! grep -E 'monitorflare|mf-node'; }
echo "::notice::installation test passed on $(uname -m)"
