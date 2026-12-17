#!/usr/bin/env bash
# Runs on a Boat sandbox, as `user`. Idempotent; also used to upgrade a machine. A version of `-`
# upgrades a running machine live: T3 is left as it runs, neither installed nor restarted.
#   T3BOAT_SECRET=<watchdog-secret> provision.sh <t3-version|-> <sleep-after-secs> <snapshot-name> <mint-upstream-token:0|1> <name> <sandbox-id>
# Expects watchdog.mjs next to it. Prints one JSON line: {"environmentId", "upstreamToken"?}.
set -euo pipefail

version="$1" sleep_after="$2" snapshot="$3" mint_upstream="$4" name="$5" sandbox="$6"
secret="$T3BOAT_SECRET"
here="$(cd "$(dirname "$0")" && pwd)"
t3="$HOME/.local/bin/t3"
boat_dir="$HOME/.t3boat"
units="$HOME/.config/systemd/user"
mkdir -p "$boat_dir" "$units" "$HOME/.t3/userdata"
chmod 700 "$boat_dir"

# T3 server pinned to the desktop app's version, as a systemd service that survives resumes.
# It is restarted only when something it runs on changed: a restart drops every T3 Code
# connection, and most upgrades only touch the watchdog. Live, what it reads below takes effect
# at its next start.
live=0
[ "$version" != - ] || live=1
restart_t3=0
if [ "$live" = 0 ] && [ "$("$t3" --version 2>/dev/null || true)" != "t3 v$version" ]; then
  if ! curl -fsSL https://t3.codes/install.sh | T3CODE_VERSION="$version" sh >"$boat_dir/install.log" 2>&1; then
    echo "T3 install failed" >&2
    tail -n 40 "$boat_dir/install.log" >&2
    exit 1
  fi
  restart_t3=1
fi
# What was downloaded ahead is installed now, or passed over: its launcher would keep T3 from
# pruning it.
[ "$live" = 1 ] || rm -f "$boat_dir/staged/t3"
settings="$HOME/.t3/userdata/settings.json"
before="$(cat "$settings" 2>/dev/null || true)"
node -e '
  const fs = require("fs"), f = process.argv[1];
  const s = fs.existsSync(f) ? JSON.parse(fs.readFileSync(f, "utf8")) : {};
  s.linkedEnvironmentsEnabled = true;
  fs.writeFileSync(f, JSON.stringify(s, null, 2));
' "$settings"
[ "$before" = "$(cat "$settings")" ] || restart_t3=1
# The machine's name, as other devices show it (T3 Connect, linked environments). T3 reads it
# from here as it starts; without it, they show the sandbox's hostname.
machine_info="PRETTY_HOSTNAME=$name"
if [ "$(cat /etc/machine-info 2>/dev/null || true)" != "$machine_info" ]; then
  echo "$machine_info" | sudo tee /etc/machine-info >/dev/null
  restart_t3=1
fi
# Boat's Claude credential (Agents & Proxying) reaches login shells only: Boat keeps it in
# /run/ascii-secrets/env.sh, which ~/.bashrc sources, and changes it whenever the account's does.
# T3 runs as a service, so while Boat has one for Claude, the watchdog has T3 start Claude through
# this launcher, which takes what a clean login shell has each time: the same as `claude` over SSH,
# Boat's loader rules included (Claude's own login on the machine wins), and current without
# restarting T3. Swapped in by a rename, so a Claude start never finds it half written and a
# launcher running meanwhile keeps reading the old one.
install -m 700 /dev/stdin "$boat_dir/claude.next" <<'SH'
#!/usr/bin/env bash
# T3's Claude: `claude` from PATH (this file isn't on it), with the Claude credential a clean login
# shell gets from Boat. Only variables the login shell sets are added; a failed or slow one adds none.
# A Claude instance in T3 with its own credential or login keeps it, even one set empty.
[ -z "${ANTHROPIC_API_KEY+x}${ANTHROPIC_AUTH_TOKEN+x}${ANTHROPIC_BASE_URL+x}${CLAUDE_CODE_OAUTH_TOKEN+x}${CLAUDE_CONFIG_DIR+x}" ] ||
  exec claude "$@"
# A OneCLI agent session t3boat attached to this machine: Claude sends its requests to the OneCLI
# gateway, which adds the vault's credential, so the machine holds the session's token and no key.
# Asked for on this machine, so it comes before Boat's credential. The file is read, never run:
# only these two names are taken from it.
onecli="$HOME/.t3boat/onecli.env"
if [ -r "$onecli" ]; then
  while IFS= read -r pair || [ -n "$pair" ]; do
    case "${pair%%=*}" in
      ANTHROPIC_BASE_URL | ANTHROPIC_AUTH_TOKEN) export "$pair" ;;
    esac
  done < "$onecli"
  [ -z "${ANTHROPIC_BASE_URL-}" ] || [ -z "${ANTHROPIC_AUTH_TOKEN-}" ] || exec claude "$@"
  unset ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN
fi
# Values come back NUL-separated, so any value is safe, in a file: a pipe could be held open by
# something the profile starts in the background. Unlinked at once, so a killed launcher leaves none.
# The profile's own output goes nowhere.
values="$(mktemp "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/t3boat-claude.XXXXXX" 2>/dev/null)" || exec claude "$@"
exec 3>"$values" 4<"$values"
rm -f "$values"
user="$(id -un)"
if timeout -k 1 10 env -i HOME="$HOME" USER="$user" LOGNAME="$user" SHELL=/bin/bash PATH=/usr/local/bin:/usr/bin:/bin \
  bash -lc 'for n in ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL CLAUDE_CODE_OAUTH_TOKEN; do
    [ -z "${!n-}" ] || printf "%s=%s\0" "$n" "${!n}" >&3
  done' 4<&- </dev/null >/dev/null 2>&1; then
  # The profile has fd 3 too: only these four are taken from it.
  while IFS= read -r -d '' pair; do
    case "${pair%%=*}" in
      ANTHROPIC_API_KEY | ANTHROPIC_AUTH_TOKEN | ANTHROPIC_BASE_URL | CLAUDE_CODE_OAUTH_TOKEN) export "$pair" ;;
    esac
  done <&4
fi
exec 3>&- 4<&-
exec claude "$@"
SH
mv -f "$boat_dir/claude.next" "$boat_dir/claude"
# T3's Codex while a OneCLI agent session is attached: `codex` from PATH, its OpenAI requests sent
# to the OneCLI gateway with the session's token, which adds the vault's OpenAI credential. A
# provider of its own, so Codex's own login stays as it is and is used again once the file is gone.
# The file is read, never run: only these two names are taken from it.
install -m 700 /dev/stdin "$boat_dir/codex.next" <<'SH'
#!/usr/bin/env bash
onecli="$HOME/.t3boat/onecli.env"
url="" token=""
if [ -r "$onecli" ]; then
  while IFS= read -r pair || [ -n "$pair" ]; do
    case "${pair%%=*}" in
      ONECLI_OPENAI_BASE_URL) url="${pair#*=}" ;;
      ANTHROPIC_AUTH_TOKEN) token="${pair#*=}" ;;
    esac
  done < "$onecli"
fi
[ -n "$url" ] && [ -n "$token" ] || exec codex "$@"
export ONECLI_AGENT_TOKEN="$token"
exec codex -c 'model_provider="onecli"' \
  -c "model_providers.onecli={ name = \"OneCLI\", base_url = \"$url\", env_key = \"ONECLI_AGENT_TOKEN\", wire_api = \"responses\" }" \
  "$@"
SH
mv -f "$boat_dir/codex.next" "$boat_dir/codex"
if [ "$live" = 0 ]; then
  "$t3" service install --allow-downgrade >/dev/null
  systemctl --user daemon-reload
  systemctl --user is-active --quiet t3code.service || restart_t3=1
  [ "$restart_t3" = 0 ] || systemctl --user restart t3code.service
fi

ready=0
for _ in $(seq 1 120); do
  if curl -sf -o /dev/null http://127.0.0.1:3773/.well-known/t3/environment; then ready=1; break; fi
  sleep 0.5
done
if [ "$ready" != 1 ]; then
  echo "T3 server did not start" >&2
  tail -n 40 "$HOME/.t3/userdata/logs/boot-service.log" >&2 || true
  exit 1
fi

# Watchdog: its own read-only T3 token, kept across upgrades. It names its sandbox by id: no
# BOAT_ID in its env, so `boat stop self` can't resolve.
config="$boat_dir/config.json"
watchdog_token="$(node -e 'try{process.stdout.write(require(process.argv[1]).t3Token||"")}catch{}' "$config")"
if [ -z "$watchdog_token" ]; then
  watchdog_token="$("$t3" auth session issue --token-only --ttl 3650d --label t3boat-watchdog --scope orchestration:read)"
fi
SECRET="$secret" TOKEN="$watchdog_token" SLEEP="$sleep_after" SNAPSHOT="$snapshot" SANDBOX="$sandbox" node -e '
  const e = process.env;
  require("fs").writeFileSync(process.argv[1], JSON.stringify({
    secret: e.SECRET, t3Token: e.TOKEN, sleepAfterSecs: Number(e.SLEEP), snapshot: e.SNAPSHOT, sandbox: e.SANDBOX
  }, null, 2), { mode: 0o600 });
' "$config"
install -m 600 "$here/watchdog.mjs" "$boat_dir/watchdog.mjs"
cat >"$units/t3boat-watchdog.service" <<'UNIT'
[Unit]
Description=t3boat watchdog: stops this sandbox when idle
After=t3code.service

[Service]
ExecStart=/bin/bash -lc 'exec node --no-warnings %h/.t3boat/watchdog.mjs'
Restart=always
RestartSec=5
StandardOutput=append:%h/.t3boat/watchdog.log
StandardError=append:%h/.t3boat/watchdog.log

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user enable t3boat-watchdog.service >/dev/null 2>&1
systemctl --user restart t3boat-watchdog.service

upstream_token=""
if [ "$mint_upstream" = 1 ]; then
  upstream_token="$("$t3" auth session issue --token-only --ttl 3650d --label t3boat)"
fi
environment_id="$(curl -sf http://127.0.0.1:3773/.well-known/t3/environment | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>process.stdout.write(JSON.parse(s).environmentId))')"
ENV_ID="$environment_id" TOK="$upstream_token" node -e '
  const o = { environmentId: process.env.ENV_ID };
  if (process.env.TOK) o.upstreamToken = process.env.TOK;
  console.log(JSON.stringify(o));
'
