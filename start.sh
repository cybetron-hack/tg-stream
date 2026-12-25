#!/bin/sh
if [ -n "$USER_SESSION_STRING" ]; then
  python3 /usr/local/bin/user_streamer.py &
fi
exec /usr/local/bin/apex-tg-rust
