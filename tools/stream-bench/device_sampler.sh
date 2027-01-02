#!/bin/sh
# Copyright 2026 Au-Zone Technologies Inc.
# SPDX-License-Identifier: Apache-2.0
#
# Usage: device_sampler.sh INTERVAL_S COUNT
# Writes COUNT readings of /proc and /sys to standard output, INTERVAL_S apart.

interval=${1:-5}
count=${2:-1}

echo "@host $(getconf CLK_TCK 2>/dev/null || echo 100) $(getconf PAGESIZE 2>/dev/null || echo 4096)"

n=0
while [ "$n" -lt "$count" ]; do
    [ "$n" -eq 0 ] || sleep "$interval"
    n=$((n + 1))
    echo "@sample" || exit 0
    echo "@uptime"
    cat /proc/uptime
    echo "@cpu"
    grep '^cpu' /proc/stat
    echo "@processes"
    cat /proc/[0-9]*/stat 2>/dev/null
    echo "@memory"
    grep -E '^(MemTotal|MemAvailable):' /proc/meminfo
    echo "@network"
    grep ':' /proc/net/dev
    echo "@tcp"
    cat /proc/net/tcp /proc/net/tcp6 2>/dev/null
    echo "@temperature"
    for zone in /sys/class/thermal/thermal_zone*; do
        [ -r "$zone/temp" ] && echo "$(cat "$zone/type") $(cat "$zone/temp" 2>/dev/null)"
    done
    echo "@clock"
    for cpu in /sys/devices/system/cpu/cpu[0-9]*; do
        [ -r "$cpu/cpufreq/scaling_cur_freq" ] &&
            echo "${cpu##*/} $(cat "$cpu/cpufreq/scaling_cur_freq")"
    done
    echo "@end"
done
