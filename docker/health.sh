#!/usr/bin/env bash
# The health check of the image: asks the server for /health where it really listens, whether that
# address came from TALONSEARCH_HTTP, an option or talonsearch.json. The kernel knows it.
set -u

sockets=" "
for process in /proc/[0-9]*; do
  if [[ "$(cat "$process/comm" 2>/dev/null)" == talonsearch* ]]; then
    # One program for all of them: there is a file for each open connection.
    sockets+="$(find "$process/fd" -type l -printf '%l ' 2>/dev/null)"
    # A Unix socket can have a path from there.
    cd "$process/cwd" || continue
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

# With a Unix socket only. Bash cannot open one, but Debian always has Perl.
while read -r _ _ _ flags _ _ inode path; do
  if [[ "$flags" == 00010000 && "$sockets" == *" socket:[$inode] "* ]]; then
    exec perl -MIO::Socket::UNIX -e '
      my $server = IO::Socket::UNIX->new($ARGV[0]) or do { warn "$ARGV[0]: $!\n"; exit 1 };
      $server->print("GET /health HTTP/1.0\r\n\r\n");
      while (<$server>) { exit 0 if /"ok":true/ }
      exit 1' "$path"
  fi
done </proc/net/unix
echo "the server does not listen" >&2
exit 1
