// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

// Installs window.streamTiming with frame times, long tasks and memory, and
// no scans, on a page that does not provide it.
(() => {
    if (window.streamTiming) return
    const nowMs = () => performance.timeOrigin + performance.now()
    let startedMs, intervalsMs, longTasks, memory, previous
    const sampleMemory = () => {
        if (performance.memory) memory.push({ atMs: nowMs(), usedBytes: performance.memory.usedJSHeapSize })
    }
    const reset = () => {
        startedMs = nowMs()
        intervalsMs = []
        longTasks = []
        memory = []
        previous = undefined
        sampleMemory()
    }
    const onFrame = (at) => {
        if (previous !== undefined) intervalsMs.push(at - previous)
        previous = at
        requestAnimationFrame(onFrame)
    }
    reset()
    requestAnimationFrame(onFrame)
    setInterval(sampleMemory, 10000)
    if (PerformanceObserver.supportedEntryTypes.includes('longtask')) {
        new PerformanceObserver((list) => {
            for (const entry of list.getEntries()) {
                longTasks.push({ startMs: performance.timeOrigin + entry.startTime, durationMs: entry.duration })
            }
        }).observe({ entryTypes: ['longtask'] })
    }
    window.streamTiming = {
        reset,
        report: () => ({
            version: 1,
            page: null,
            topic: null,
            startedMs,
            offset: { deviceMinusPageMs: null, uncertaintyMs: null, samples: 0 },
            scans: [],
            frames: { count: intervalsMs.length, intervalsMs },
            longTasks,
            memory,
        }),
    }
})()
