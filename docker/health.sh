#!/usr/bin/env bash
# The health check of the image: asks the server for /health where it really listens, whether that
# address came from TALONSEARCH_HTTP, an option or talonsearch.json. The kernel knows it.
set -u

sockets=" "
for process in /proc/[0-9]*; do
  if [[ "$(cat "$process/comm" 2>/dev/null)" == talonsearch* ]]; then
    for file in "$process"/fd/*; do
      sockets+="$(readlink "$file" 2>/dev/null) "
    done
  fi
done

# <address as in /proc/net/tcp>: each 32 bits are in the byte order of the processor, lowest first.
address() {
  local hex="$1" bytes="" i
  for ((i = 0; i < ${#hex}; i += 8)); do
    bytes+="${hex:i+6:2}${hex:i+4:2}${hex:i+2:2}${hex:i:2}"
  done
  if [[ "$bytes" =~ ^0+$ ]]; then
    echo 127.0.0.1 # Any address, and the server takes IPv4 on [::] too.
  elif ((${#bytes} == 8)); then
    echo "$((16#${bytes:0:2})).$((16#${bytes:2:2})).$((16#${bytes:4:2})).$((16#${bytes:6:2}))"
  else
    sed 's/..../&:/g; s/:$//' <<<"$bytes"
  fi
}

while read -r _ local _ state _ _ _ _ _ inode _; do
  if [[ "$state" == 0A && "$sockets" == *" socket:[$inode] "* ]]; then
    exec 3<>"/dev/tcp/$(address "${local%:*}")/$((16#${local#*:}))" || exit 1
    printf 'GET /health HTTP/1.0\r\n\r\n' >&3
    grep -q '"ok":true' <&3
    exit
  fi
done < <(cat /proc/net/tcp /proc/net/tcp6 2>/dev/null)

# With a Unix socket only, bash cannot ask, so a server that listens has to do.
while read -r _ _ _ flags _ _ inode _; do
  if [[ "$flags" == 00010000 && "$sockets" == *" socket:[$inode] "* ]]; then
    exit 0
  fi
done </proc/net/unix
echo "the server does not listen" >&2
exit 1
