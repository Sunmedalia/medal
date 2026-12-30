#!/bin/sh
# One process per fixture. The executable prints nearest-rank timings in ns.
set -eu
export LC_ALL=C
binary=${1:-target/release/examples/long_session}
samples=${2:-21}
case $(uname -s) in
    Darwin) flag=-l ;;
    Linux) flag=-v ;; # GNU time
    *) echo 'Use macOS or Linux with /usr/bin/time' >&2; exit 1 ;;
esac
stats=$(mktemp)
trap 'rm -f "$stats"' EXIT
echo 'entries,shape,operation,p50_ns,p95_ns,peak_rss_bytes'
for n in 100 1000 10000; do
    for shape in linear fork compact; do
        if ! rows=$(/usr/bin/time "$flag" "$binary" "$n" "$shape" "$samples" 2>"$stats"); then
            cat "$stats" >&2
            exit 1
        fi
        rss=$(awk '
            /maximum resident set size/ { print $1 }
            /Maximum resident set size/ { printf "%.0f\n", $NF * 1024 }
        ' "$stats")
        if [ -z "$rss" ]; then cat "$stats" >&2; exit 1; fi
        printf '%s\n' "$rows" | awk -v rss="$rss" '{print $0 "," rss}'
    done
done
