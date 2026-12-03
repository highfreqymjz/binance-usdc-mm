#!/bin/zsh
# usage: guard.sh SECONDS CMD...  — runs CMD with a wall-clock alarm and a 4 GB RSS watchdog.
# Every local run of the decision_latency harness goes under it, one run at a
# time: the reference solve runs production code whose failure modes include
# unbounded loops and unbounded memory. Peak RSS is reported on exit.
limit_kb=$((4 * 1024 * 1024))
secs=$1; shift
perl -e 'alarm shift; exec @ARGV' "$secs" "$@" &
pid=$!
peak=0
while kill -0 $pid 2>/dev/null; do
  rss=$(ps -o rss= -p $pid 2>/dev/null | tr -d ' ')
  if [[ -n "$rss" ]]; then
    (( rss > peak )) && peak=$rss
    if (( rss > limit_kb )); then
      echo "guard: RSS ${rss} KB > 4 GB, killing $pid" >&2
      kill -9 $pid
    fi
  fi
  sleep 1
done
wait $pid
rc=$?
echo "guard: exit $rc, peak RSS ${peak} KB" >&2
exit $rc
