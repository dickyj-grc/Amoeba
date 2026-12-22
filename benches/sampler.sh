# Memory sampler for benches/run.sh, sourced by it (and by benches/tests).
#
# One round is one `docker stats --no-stream` call. Its rows go to
# $RAW/mem.tsv (round start, container, usage), then one line to
# $RAW/rounds.tsv (start, end, docker exit status, row count). The rounds.tsv
# line is written last, so a round without one was cut short; report.py
# leaves such rows out and says how many there were.
#
# Only the sampler process writes these two files, and stop_sampler returns
# after it has exited, so nothing is written once the report starts.
#
# Settings:
#   BENCH_STATS_TIMEOUT  whole seconds one docker stats call may take (default 15)
#   BENCH_SAMPLE_PAUSE   pause between rounds, in seconds (default 0.5)
# run.sh checks both before it starts anything.

SAMPLER=""
SAMPLER_LAST_PID=""

sample_round() {
  local start end status=0 rows tmp="$RAW/.round" group
  start="$(date +%s.%N)"
  # TERM at the timeout, KILL 2 s later if TERM is ignored. docker stats runs
  # in a session of its own, whose id goes to .round-group, and the whole
  # group is killed once the call is over: not every `timeout` (uutils' for
  # one) signals what the command started.
  : > "$RAW/.round-group"
  timeout -k 2 "${BENCH_STATS_TIMEOUT:-15}" \
    setsid -w sh -c 'echo $$ > "$1"; shift; exec "$@"' sh "$RAW/.round-group" \
    docker stats --no-stream --format '{{.Name}}\t{{.MemUsage}}' > "$tmp" 2> /dev/null || status=$?
  group="$(cat "$RAW/.round-group")"
  # Usually nothing is left; the group is then gone and kill fails.
  [ -z "$group" ] || kill -KILL -- "-$group" 2> /dev/null || true
  end="$(date +%s.%N)"
  rows=$(wc -l < "$tmp")
  sed "s/^/$start\t/" "$tmp" >> "$RAW/mem.tsv"
  printf '%s\t%s\t%s\t%s\n' "$start" "$end" "$status" "$rows" >> "$RAW/rounds.tsv"
  rm -f "$tmp" "$RAW/.round-group"
}

start_sampler() {
  rm -f "$RAW/.sampler-stop"
  (
    set +e
    # The stop file, not a signal, ends the loop, so the round in flight
    # finishes and is recorded before the process exits.
    while [ ! -e "$RAW/.sampler-stop" ]; do
      sample_round
      [ -e "$RAW/.sampler-stop" ] && break
      sleep "${BENCH_SAMPLE_PAUSE:-0.5}"
    done
  ) &
  SAMPLER=$!
}

process_tree() { # pid and all its descendants, parents first
  local child
  printf '%s\n' "$1"
  for child in $(pgrep -P "$1" 2> /dev/null); do
    process_tree "$child"
  done
}

stop_sampler() { # waits for the round in flight; safe to call when not running
  [ -n "$SAMPLER" ] || return 0
  local pid="$SAMPLER" waited=0 tree
  local limit=$(((${BENCH_STATS_TIMEOUT:-15} + 10) * 10)) # tenths of a second
  : > "$RAW/.sampler-stop"
  while kill -0 "$pid" 2> /dev/null && [ "$waited" -lt "$limit" ]; do
    sleep 0.1
    waited=$((waited + 1))
  done
  if kill -0 "$pid" 2> /dev/null; then
    # Should not happen (docker stats has its own timeout). Its unfinished
    # round has no rounds.tsv line, so the report leaves it out. The tree is
    # listed before any kill, so a child whose parent dies first (and is
    # handed to init) is still found; KILL follows for those ignoring TERM.
    printf 'sampler did not stop in time; killing it\n' >&2
    tree="$(process_tree "$pid")"
    # shellcheck disable=SC2086 # one pid per word
    kill -TERM $tree 2> /dev/null || true
    sleep 1
    # shellcheck disable=SC2086
    kill -KILL $tree 2> /dev/null || true
    # docker stats' own session, if the round got that far.
    tree="$(cat "$RAW/.round-group" 2> /dev/null)" || true
    [ -z "$tree" ] || kill -KILL -- "-$tree" 2> /dev/null || true
  fi
  # A killed sampler exits non-zero; that must not end a `set -e` caller.
  wait "$pid" 2> /dev/null || true
  SAMPLER=""
  SAMPLER_LAST_PID="$pid"
  rm -f "$RAW/.sampler-stop" "$RAW/.round" "$RAW/.round-group"
  return 0
}
