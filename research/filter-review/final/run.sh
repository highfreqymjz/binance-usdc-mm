set -uo pipefail
umask 077
test ! -e data10 || exit 1
date -u > started
export MM_QUOTE_READ_ONLY=1
mkfifo incoming
(tee wire10.tsv < incoming | python3 -B public_opportunity.py > decisions.tsv; echo "${PIPESTATUS[@]}" > observer.exit) 2>observer.err &
(while test ! -e exit; do if test -s data10/public-learner.json; then cat data10/public-learner.json; echo; fi; sleep 2; done) >monitor &
timeout 1680 python3 feed.py 2>feed.err | timeout 1860 ./study --venue binance --environment live --symbol SOLUSDC --maximum-bytes 16777216 research --config /tmp/publicstudy.RELwWT/study.json --output data10 >report10 2>study.err
echo "${PIPESTATUS[@]}" >exit
wait
date -u > finished
cat started finished exit; wc -l report10 wire10.tsv; tail -c 320 study.err; tail -c 260 feed.err
