#!/usr/bin/env bash
# A panel feed that shows the thermal zones and polls them only while the
# centre panel is open.
#
# ~/.config/nosh/config.toml:
#
#   [panel_feed]
#   command = ["feeds/thermal.sh"]
#
# nosh writes `open` or `close` on stdin; each line printed on stdout is one
# complete snapshot. See docs/panel-feed.md.
set -u

INTERVAL=5

emit() {
    local cards="" separator="" zone kind milli
    for zone in /sys/class/thermal/thermal_zone*; do
        [[ -r $zone/temp && -r $zone/type ]] || continue
        kind=$(<"$zone/type")
        milli=$(<"$zone/temp")
        cards+="$separator{\"id\":\"${zone##*/}\",\"label\":\"$kind\",\"value\":\"$((milli / 1000))°\"}"
        separator=","
    done
    printf '{"title":"Thermal","unit":"°","message":"No thermal zones","cards":[%s]}\n' "$cards"
}

open=0
while true; do
    if ((open)); then
        read -r -t "$INTERVAL" line
        status=$?
        # Above 128 means the timeout passed with no new line.
        if ((status > 128)); then
            emit
            continue
        fi
    else
        read -r line
        status=$?
    fi
    # nosh closed stdin: it is shutting down.
    ((status == 0)) || exit 0

    case $line in
    open)
        open=1
        emit
        ;;
    close) open=0 ;;
    *) ;; # Unknown lines are for newer versions of nosh.
    esac
done
