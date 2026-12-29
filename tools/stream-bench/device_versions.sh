#!/bin/sh
# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0
#
# Usage: device_versions.sh DOCROOT
# Writes "name<TAB>version" for the operating system, the EdgeFirst services
# and the web UI in DOCROOT, with the first 12 digits of each SHA-256. A
# service that is running is asked for its version at the path it runs from.

running() {
    name=$(printf '%.15s' "$1")
    for process in /proc/[0-9]*; do
        comm=
        { read -r comm <"$process/comm"; } 2>/dev/null
        [ "$comm" = "$name" ] || continue
        path=$(tr '\0' '\n' <"$process/cmdline" 2>/dev/null | head -n 1)
        case $path in /*) [ -x "$path" ] && echo "$path" && return ;; esac
    done
    return 1
}

digest() { sha256sum "$1" 2>/dev/null | cut -c1-12; }

(
    . /etc/os-release
    printf 'os\t%s %s\n' "$PRETTY_NAME" "$BUILD_ID"
)
printf 'kernel\t%s\n' "$(uname -r)"

for service in camera model fusion lidarpub radarpub imu navsat recorder replay websrv \
    odometry costmap planner controller; do
    program=$(running "edgefirst-$service") ||
        program=$(command -v "edgefirst-$service") || continue
    printf '%s\t%s (%s)\n' "$service" \
        "$(timeout 5 "$program" --version </dev/null 2>/dev/null | head -n 1)" \
        "$(digest "$program")"
done

if cd "$1" 2>/dev/null; then
    printf 'webui\t%s\n' "$(find . -type f | sort | while read -r file; do
        sha256sum "$file"
    done | sha256sum | cut -c1-12)"
fi
