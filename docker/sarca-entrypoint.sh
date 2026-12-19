#!/bin/sh
# Start as root so named volumes can be chown'd, then drop to nobody.
set -eu

WORK_DIR="${WORK_DIR:-/work}"

# Docker fixes a container's DNS servers when the container starts. If the host
# had none yet (the container came up at boot before the network manager wrote
# /etc/resolv.conf), Docker falls back to defaults that answer nothing, and the
# container never resolves anything until it is started again: no downloads, no
# uploads. Wait for the Telegram API host to resolve; if it does not and Docker
# says it used fallback servers, exit so the restart policy starts the container
# again with the host's servers. A real outage still starts the server, so the
# web UI stays reachable. The server's DNS watchdog covers the same fault later
# in the process's life (sarca/src/services/dns_watchdog.rs).
wait_for_dns() {
	[ -z "${TELEGRAM_PROXY_URL:-}" ] || return 0
	command -v getent >/dev/null 2>&1 || return 0
	host="${TELEGRAM_API_BASE_URL:-https://api.telegram.org}"
	host="${host#*://}"
	host="${host%%/*}"
	host="${host%%:*}"
	case "$host" in
	'' | \[*) return 0 ;; # no host, or an IPv6 literal
	*[!0-9.]*) ;;
	*) return 0 ;; # an IPv4 literal needs no lookup
	esac

	limit="${DNS_WAIT_SECS:-60}"
	waited=0
	until getent hosts "$host" >/dev/null 2>&1; do
		if [ "$waited" -ge "$limit" ]; then
			if grep -qs 'Used default nameservers' /etc/resolv.conf; then
				echo "sarca-entrypoint: $host does not resolve after ${waited}s and Docker gave this container fallback DNS servers (the host had none when it started); exiting so it restarts with the host's servers" >&2
				exit 75
			fi
			echo "sarca-entrypoint: $host does not resolve after ${waited}s; starting anyway" >&2
			return 0
		fi
		sleep 2
		waited=$((waited + 2))
	done
}

wait_for_dns

mkdir -p "$WORK_DIR/uploads" "$WORK_DIR/chunk_cache" "$WORK_DIR/preview_cache"

if [ "$(id -u)" -eq 0 ]; then
	chown -R nobody:nogroup "$WORK_DIR" 2>/dev/null || chown -R 65534:65534 "$WORK_DIR"
	if command -v runuser >/dev/null 2>&1; then
		exec runuser -u nobody -g nogroup -- /sarca
	fi
	exec su -s /bin/sh nobody -c 'exec /sarca'
fi

# Already non-root: cannot chown volumes; run the app as-is.
exec /sarca
