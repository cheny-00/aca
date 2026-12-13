#!/bin/sh
# aca.discord: take in what you said in the channel (the timer, once a minute) or, with check, say what the bot can see.
# bot keeps the gateway connection (bot.py); event hands it events as JSON lines on stdin, the way the bot does.
# Reading takes a bot (a webhook can only post): with token, channel or user empty nothing is asked of Discord.
if [ -z "$ACA_SETTING_TOKEN" ] || [ -z "$ACA_SETTING_CHANNEL" ] || [ -z "${ACA_SETTING_USER:-$ACA_SETTING_MENTION}" ]; then
  case "$1" in
    check) echo "aca.discord: set token, channel and user (or mention) to take messages in" ;;
    tidy) echo "aca.discord: set token, channel and user (or mention) first" ;;
    bot)
      # A service is started again soon after it exits: wait a while here instead of every few seconds
      if [ "$ACA_INVOKED_BY" = cli ]; then echo "aca.discord: set token, channel and user (or mention) first"; else sleep 60; fi ;;
  esac
  exit 0
fi
command -v python3 >/dev/null 2>&1 || { echo "aca.discord: needs python3"; exit 0; }
dir=$(dirname "$0")
# The bot's heartbeat is stale and its service is on, yet neither running nor loaded in launchd: nothing would start it again
# (a reload that failed, say). Install it again, at most once in 10 minutes, with a line in the plugin log
revive() {
  q="$ACA_PLUGIN_ID.bot"
  stamp="$ACA_PLUGIN_STATE_DIR/bot-revived"
  last=$(cat "$stamp" 2>/dev/null)
  case "$last" in '' | *[!0-9]*) last=0 ;; esac
  [ $(($1 - last)) -ge 600 ] || return 0
  row=$("$ACA_BIN" plugin service --json 2>/dev/null | grep -F "\"id\":\"$q\"")
  for want in '"enabled":true' '"supported":true' '"running":false' '"loaded":false'; do
    case "$row" in *"$want"*) ;; *) return 0 ;; esac
  done
  mkdir -p "$ACA_PLUGIN_STATE_DIR" && printf '%s\n' "$1" >"$stamp"
  echo "aca.discord: the bot's service was on but neither running nor loaded: $("$ACA_BIN" plugin service restart "$q" 2>&1)"
}
case "${1:-pull}" in
  pull)
    # The bot takes messages in as they come: while its heartbeat is fresh, the timer has nothing to do
    beat=$(cat "$ACA_PLUGIN_STATE_DIR/heartbeat-$ACA_SETTING_CHANNEL" 2>/dev/null)
    case "$beat" in '' | *[!0-9]*) beat=0 ;; esac
    now=$(date +%s)
    [ $((now - beat)) -ge 90 ] || exit 0
    revive "$now"
    ;;
  bot) exec python3 -B "$dir/bot.py" ;;
esac
exec python3 "$dir/aca_discord.py" "$@"
