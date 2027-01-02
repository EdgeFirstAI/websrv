#!/bin/sh
# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0
#
# Usage: device_versions.sh DOCROOT
# Writes "name<TAB>description" for the operating system, the EdgeFirst services
# and the web UI in DOCROOT. A service is described by its program: the first 12
# digits of the SHA-256, the size, the time of modification in UTC and the path.
# The programs are only read.

os_release() { sed -n "s/^$1=//p" /etc/os-release | tr -d "\"'"; }

digest() { sha256sum 2>/dev/null <"$1" | cut -c1-12; }

# Sets load, pid and program to the state, main process and first command of the
# systemd unit $1.
read_unit() {
    load= pid=0 program=
    while IFS= read -r line; do
        case $line in
            LoadState=*) load=${line#*=} ;;
            MainPID=*) pid=${line#*=} ;;
            ExecStart=*path=*)
                [ -n "$program" ] && continue
                program=${line#*path=}
                program=${program%% ;*}
                ;;
        esac
    done <<END
$(systemctl show -p LoadState -p MainPID -p ExecStart "$1.service" 2>/dev/null)
END
}

# Writes the description of the service $1.
service() {
    installed=
    for unit in "edgefirst-$1" "$1"; do
        read_unit "$unit"
        [ "$load" = loaded ] || continue
        installed=${installed:-$unit}
        [ "$pid" != 0 ] && installed=$unit && break
    done
    read_unit "${installed:-edgefirst-$1}"
    if [ "$load" != loaded ]; then
        echo "not installed"
        return
    fi
    file=$program
    state=
    if [ "$pid" = 0 ]; then
        state=", not running"
    elif running=$(readlink "/proc/$pid/exe" 2>/dev/null) && [ -r "/proc/$pid/exe" ]; then
        program=$running
        file=/proc/$pid/exe
    else
        state=", program of the running process not readable"
    fi
    if [ -f "$file" ] && [ -r "$file" ]; then
        modified=$(date -u -d "@$(stat -L -c %Y "$file")" '+%Y-%m-%d %H:%M:%S')
        echo "$(digest "$file"), $(stat -L -c %s "$file") bytes, $modified, $program$state"
    else
        echo "unreadable, $program$state"
    fi
}

printf 'os\t%s %s\n' "$(os_release PRETTY_NAME)" "$(os_release BUILD_ID)"
printf 'kernel\t%s\n' "$(uname -r)"

for name in camera model fusion lidarpub radarpub imu navsat recorder replay websrv \
    odometry costmap planner controller; do
    printf '%s\t%s\n' "$name" "$(service "$name")"
done

if cd "$1" 2>/dev/null; then
    printf 'webui\t%s\n' "$(find . -type f | sort | while read -r file; do
        sha256sum "$file"
    done | sha256sum | cut -c1-12)"
fi
