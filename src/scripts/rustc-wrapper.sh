#!/bin/sh
# RUSTC_WRAPPER for dynamic mode: run each rustc under incr, as the dash hook does for leaves.
if [ "${INCR_ACTIVE:-}" = 1 ] || [ -z "${INCR_SYS_PATH:-}" ]; then exec "$@"; fi
dirs= prev=
for a; do
	case $a in -|-vV|-V|--version|--print*) exec "$@" ;; esac
	# -L search dirs: rustc picks crates by name and hash, so their listing is not an input.
	case $prev in -L) dirs=$dirs:${a#*=} ;; esac
	case $a in -L?*) a=${a#-L}; dirs=$dirs:${a#*=} ;; esac
	prev=$a
done
export INCR_UNLISTED_DIRS="${dirs#:}"
if [ -n "${INCR_CACHE_DIR:-}" ]; then
	INCR_ACTIVE=1 exec "$INCR_SYS_PATH" --try "$INCR_TRY_PATH" --cache "$INCR_CACHE_DIR" --observe "$INCR_OBSERVE_PATH" "$@"
fi
INCR_ACTIVE=1 exec "$INCR_SYS_PATH" --try "$INCR_TRY_PATH" --no-cache --observe "$INCR_OBSERVE_PATH" "$@"
