#!/bin/sh
if [ -n "$USER_SESSION_STRING" ]; then
  (
    while true; do
      python3 /usr/local/bin/user_streamer.py
      echo "Pyrogram sidecar exited ($?); restarting in 3s..."
      sleep 3
    done
  ) &
fi
exec /usr/local/bin/apex-tg-rust
