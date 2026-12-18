#!/bin/sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$repo_root"

cargo build --release

data_dir=$(mktemp -d)
mkdir -p "$data_dir/coordinator" "$data_dir/shard-a" "$data_dir/shard-b"
cp examples/cluster-demo/shard-a.json "$data_dir/shard-a/documents.json"
cp examples/cluster-demo/shard-b.json "$data_dir/shard-b/documents.json"

if [ -z "${SEARCH_CLUSTER_TOKEN:-}" ]; then
    SEARCH_CLUSTER_TOKEN=$(openssl rand -hex 32)
fi

SEARCH_BIND=127.0.0.1:3101 \
SEARCH_INDEX_DIR="$data_dir/shard-a" \
SEARCH_CLUSTER_TOKEN="$SEARCH_CLUSTER_TOKEN" \
target/release/rust-search-engine >"$data_dir/shard-a.log" 2>&1 &
shard_a_pid=$!

SEARCH_BIND=127.0.0.1:3102 \
SEARCH_INDEX_DIR="$data_dir/shard-b" \
SEARCH_CLUSTER_TOKEN="$SEARCH_CLUSTER_TOKEN" \
target/release/rust-search-engine >"$data_dir/shard-b.log" 2>&1 &
shard_b_pid=$!

SEARCH_BIND=127.0.0.1:3100 \
SEARCH_INDEX_DIR="$data_dir/coordinator" \
SEARCH_CLUSTER_SHARDS=http://127.0.0.1:3101,http://127.0.0.1:3102 \
SEARCH_CLUSTER_TOKEN="$SEARCH_CLUSTER_TOKEN" \
target/release/rust-search-engine >"$data_dir/coordinator.log" 2>&1 &
coordinator_pid=$!

cleanup() {
    kill "$coordinator_pid" "$shard_a_pid" "$shard_b_pid" 2>/dev/null || true
    wait "$coordinator_pid" 2>/dev/null || true
    wait "$shard_a_pid" 2>/dev/null || true
    wait "$shard_b_pid" 2>/dev/null || true
    rm -rf "$data_dir"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

attempt=0
until curl --fail --silent http://127.0.0.1:3100/api/cluster/health >/dev/null; do
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 40 ]; then
        cat "$data_dir/coordinator.log" "$data_dir/shard-a.log" "$data_dir/shard-b.log" >&2
        exit 1
    fi
    sleep 0.25
done

printf 'Cluster health:\n'
curl --fail --silent http://127.0.0.1:3100/api/cluster/health
printf '\nFederated search results:\n'
curl --fail --silent 'http://127.0.0.1:3100/api/search?q=rust&page=1&per_page=10'
printf '\n'
printf 'Demo servers are running. Press Ctrl-C to stop them.\n'
while kill -0 "$coordinator_pid" 2>/dev/null; do
    sleep 1
done
