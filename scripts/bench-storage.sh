#!/usr/bin/env bash
# Times common commands on the file and SQLite backends at several list
# sizes, to find where SQLite starts to win (SQLITE_HINT_AT in src/db.rs).
#
#   scripts/bench-storage.sh               # sizes 300 1000 5000 10000 50000
#   scripts/bench-storage.sh 2000 20000    # custom sizes
#
# Needs hyperfine (brew install hyperfine) and jq. Builds a release binary
# with the sqlite feature and works in throwaway HOME directories only.
set -euo pipefail

for tool in hyperfine jq; do
  command -v "$tool" >/dev/null || { echo "need $tool (brew install $tool)" >&2; exit 1; }
done

sizes=("$@")
[ ${#sizes[@]} -gt 0 ] || sizes=(300 1000 5000 10000 50000)

cd "$(dirname "$0")/.."
cargo build --release --locked --features sqlite --quiet
bin="$PWD/target/release/rtask"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# A tasks.tsv with $1 tasks: ~1 in 3 done, mixed projects, priorities and due
# dates, a short note on every 10th.
make_home() {
  local n=$1 home=$2 now
  now=$(date +%s)
  mkdir -p "$home/.local/share/rtask"
  printf 'file\n' > "$home/.local/share/rtask/storage"
  awk -v n="$n" -v now="$now" 'BEGIN {
    printf "rtask-tasks 1\tnext_id=%d\tlast_batch=0\n", n + 1
    for (i = 1; i <= n; i++) {
      due = (i % 4 == 0) ? sprintf("2027-%02d-%02d", i % 12 + 1, i % 28 + 1) : ""
      note = (i % 10 == 0) ? "Some notes\\nwith a second line" : ""
      printf "%d\t%d\t%d\t%d\t%d\t%s\tproject%d\tTask number %d with a title\t%s\n",
        i, (i % 3 == 0), i % 3 + 1, now - i, now - i, due, i % 8, i, note
    }
  }' > "$home/.local/share/rtask/tasks.tsv"
}

printf '%-8s %-7s %10s %10s %10s %10s\n' tasks backend "list --json" show mod add
for n in "${sizes[@]}"; do
  for backend in file sqlite; do
    home="$work/$n-$backend"
    make_home "$n" "$home"
    if [ "$backend" = sqlite ]; then
      HOME="$home" "$bin" storage sqlite >/dev/null
    fi
    mid=$((n / 2))
    HOME="$home" hyperfine -N --warmup 3 --runs 30 --style none \
      --export-json "$home/bench.json" \
      "$bin list --all --json" \
      "$bin show $mid" \
      "$bin mod $mid -P 1" \
      "$bin add bench task" >/dev/null 2>&1
    # Mean wall time per command, in ms. hyperfine 1.x exports .mean;
    # 2.x exports per-run .measurements instead.
    jq -r --arg n "$n" --arg b "$backend" \
      '[.results[] | (.mean // ([.measurements[].time_wall_clock.value] | add / length)) * 1000] | "\($n) \($b) " + (map(. * 10 | round / 10 | tostring) | join(" "))' \
      "$home/bench.json" | awk '{ printf "%-8s %-7s %10s %10s %10s %10s\n", $1, $2, $3, $4, $5, $6 }'
  done
done
