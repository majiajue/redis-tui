#!/bin/sh
set -eu

resources=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
printf '\033]0;Redis TUI\007'
exec "$resources/../MacOS/redis-tui-rust" --connection-form
