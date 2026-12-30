#!/bin/sh
shift
verb="$1"
status=0
for unit; do
    file="$HOME/.config/systemd/user/$unit"
    case "$unit" in
    tapekeepd.service) pid="$HOME/service.pid" ;;
    tapekeep-watch.service) pid="$HOME/watch.pid" ;;
    *) continue ;;
    esac
    running() { [ -e "$pid" ] && kill -0 "$(cat "$pid")" 2>/dev/null; }
    start() {
        eval "exec env $(sed -n 's/^Environment=//p; s/^ExecStart=//p' "$file" | tr '\n' ' ')" > /dev/null 2>&1 &
        echo $! > "$pid"
    }
    stop() {
        running && kill "$(cat "$pid")"
        while running; do sleep 0.05; done
        rm -f "$pid"
    }
    case "$verb" in
    show) [ -e "$file" ] && echo "$file" ;;
    enable) running || start ;;
    restart) stop; start ;;
    is-active) running || status=3 ;;
    stop|disable) stop ;;
    esac
done
exit "$status"
