#!/bin/sh
# Test handler. Reads /in/params.json, writes /out/result.json.
# Optional params: {"sleep": N} waits N seconds, {"exit": N} exits with code N,
# {"mem_mb": N} allocates about N MB (for OOM tests).
set -eu
num() { sed -n "s/.*\"$1\"[ ]*:[ ]*\([0-9][0-9]*\).*/\1/p" /in/params.json | head -n1; }
mem=$(num mem_mb)
if [ -n "$mem" ]; then
  x=$(head -c "$((mem * 1024 * 1024))" /dev/zero | tr '\0' 'x'); echo "${#x}" > /dev/null
fi
s=$(num sleep)
[ -n "$s" ] && sleep "$s"
cp /in/params.json /out/result.json
echo "echo handler finished" >&2
code=$(num exit)
exit "${code:-0}"
