#!/usr/bin/env bash
set -u

script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
project_dir="$(CDPATH= cd -- "$script_dir/.." && pwd)"
cd "$project_dir" || exit 1

if [[ -z "${XDG_RUNTIME_DIR:-}" || ! -d "$XDG_RUNTIME_DIR" ]]; then
  printf '%s\n' "XDG_RUNTIME_DIR must point to a user runtime directory." >&2
  exit 1
fi

make build || exit $?

uid="$(id -u)"
runtime_dir="$(mktemp -d "$XDG_RUNTIME_DIR/l-tasktabs-broker.XXXXXX")" || exit 1
chmod 700 "$runtime_dir"
socket_path="$runtime_dir/broker.sock"
nonce="$(od -An -N32 -tx1 /dev/urandom | tr -d '[:space:]')"
broker_pid=""
app_pid=""

cleanup()
{
  if [[ -n "$app_pid" ]]; then
    kill "$app_pid" 2>/dev/null || true
  fi
  if [[ -n "$broker_pid" ]]; then
    sudo -n kill "$broker_pid" 2>/dev/null || true
  fi
  rm -rf -- "$runtime_dir"
}
trap cleanup EXIT

printf '%s\n' "Authenticating sudo for the development broker..."
sudo -v || exit $?

sudo -n "$project_dir/target/debug/l-tasktabs-elevated" \
  "$socket_path" "$uid" "$nonce" &
broker_pid=$!

for _ in {1..50}; do
  [[ -S "$socket_path" ]] && break
  if ! kill -0 "$broker_pid" 2>/dev/null; then
    wait "$broker_pid" 2>/dev/null || true
    printf '%s\n' "The development broker exited before creating its socket." >&2
    exit 1
  fi
  sleep 0.1
done

if [[ ! -S "$socket_path" ]]; then
  printf '%s\n' "Timed out waiting for the development broker socket." >&2
  exit 1
fi

export LTT_BROKER_SOCKET="$socket_path"
export LTT_BROKER_NONCE="$nonce"
printf '%s\n' "Broker is running. Starting L-TaskTabs (shared elevation mode)."
"$project_dir/target/debug/l-tasktabs" &
app_pid=$!
wait "$app_pid"
