#!/bin/sh
# aca.peer host wrapper: delegates to `aca plugin peer ...`.
# Only clear session identity when invoked by the owner UI menu so highlighting a session row still works.
set -eu

if [ "${ACA_INVOKED_BY:-}" = "menu" ]; then
  unset ACA_SESSION_ID ACA_RUN_GEN ACA_ROUTER_SHIFT
fi

bin="${ACA_BIN:-aca}"
case "${1:-}" in
  bind)
    a="${ACA_ARG_A:?missing argument a}"
    b="${ACA_ARG_B:?missing argument b}"
    if [ -n "${ACA_ARG_MAX_ROUNDS:-}" ]; then
      exec "$bin" plugin peer bind "$a" "$b" --max-rounds "$ACA_ARG_MAX_ROUNDS"
    else
      exec "$bin" plugin peer bind "$a" "$b"
    fi
    ;;
  reset)
    s="${ACA_ARG_SESSION:?missing argument session}"
    exec "$bin" plugin peer reset "$s"
    ;;
  list)
    exec "$bin" plugin peer list
    ;;
  rows)
    exec "$bin" plugin peer list --rows
    ;;
  *)
    printf 'aca.peer: unknown command %s\n' "${1:-}" >&2
    exit 1
    ;;
esac
