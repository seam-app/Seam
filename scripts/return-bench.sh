#!/bin/sh
# Every cell of the way-home bench (crates/seam-daemon/src/tests/return_crossing.rs and
# return_accounts.rs) in one table. Simulated: mock computers over loopback, no real input.
#   scripts/return-bench.sh [all|forced|natural] [log file]
#   scripts/return-bench.sh join <old log> <new log>
# forced:  chosen reports in a forced order. The time limits of the code still run on the clock:
#          a play that came too late for them is counted as "not judged"
# natural: hand models against the clock, the result depends on the machine's load
# join:    the same cells of two runs side by side, for example of two versions
# "failed" is a cursor given away again, one that is not where the hand put it, or a play that
# could not be set up. SEAM_RETURN_FULL=0 plays the short series.
set -u
part=${1:-all}
if [ "$part" = join ]; then
    [ $# -eq 3 ] || { echo "join <old log> <new log>" >&2; exit 2; }
    echo "cell | plays old/new | failed old | failed new | landing old | landing new"
    awk -F ' [|] ' '
        { sub(/\r$/, "") }
        !/bench [|] / { next }
        { sub(/^.*bench [|] /, ""); $0 = $0 }
        FNR == NR { if (!($1 in old)) order[++n] = $1; old[$1] = $2; oldbad[$1] = $3; oldend[$1] = $5; next }
        { if (!($1 in old) && !($1 in new)) order[++n] = $1; new[$1] = $2; newbad[$1] = $3; newend[$1] = $5 }
        function show(v) { return v == "" ? "-" : v }
        END { for (i = 1; i <= n; i++) { c = order[i]
            print c " | " show(old[c]) "/" show(new[c]) " | " show(oldbad[c]) " | " show(newbad[c]) " | " show(oldend[c]) " | " show(newend[c]) } }
    ' "$2" "$3"
    exit
fi
log=${2:-return-bench.log}
tests=crossing_bench::return_crossing
case $part in
    all) set -- "$tests" ;;
    forced) set -- "$tests" --skip "$tests::first_tries" --skip "$tests::natural_reversal" ;;
    natural) set -- "$tests::first_tries" "$tests::natural_reversal" ;;
    *) echo "all, forced, natural or join, not $part" >&2; exit 2 ;;
esac
SEAM_RETURN_FULL=${SEAM_RETURN_FULL:-1} cargo test -p seam-daemon --lib -j 2 -- --test-threads=1 \
    --skip capture_start_and_stop_lifecycle_without_grab \
    --skip windows_clipboard_watcher_start_stop_lifecycle_without_touching_clipboard \
    --include-ignored --nocapture "$@" > "$log" 2>&1
code=$?
echo "cell | plays | failed | wrong place | landing | kind"
sed -n 's/^.*bench | //p' "$log"
grep '^test result' "$log" || tail -n 20 "$log"
echo "exit code $code (failing cells make it 101)"
exit $code
