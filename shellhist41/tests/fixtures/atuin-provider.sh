#!/bin/sh

# The uncapped listing exceeds the adapter's stdout limit.
if [ "$1 $2 $3" != "search --limit 20" ]; then
    exec head -c 5000000 /dev/zero
fi
shift 3
while [ "$#" -gt 0 ]; do
    [ "$1" != "--reverse" ] || exit 1
    shift
done
i=81
while [ "$i" -le 100 ]; do
    printf 'entry %s\000' "$i"
    i=$((i + 1))
done
