// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Writes the body of a packed message with NEON instructions.

use std::arch::aarch64::{
    float32x4_t, uint8x16_t, vabsq_f32, vandq_s32, vandq_u32, vbsl_s16, vcleq_f32, vcvt_f64_f32,
    vcvt_high_f64_f32, vcvtaq_s64_f64, vdup_n_s16, vdupq_n_f32, vdupq_n_f64, vdupq_n_s32,
    vdupq_n_u8, veorq_s16, vget_low_f32, vld1q_f32, vld1q_s16, vld1q_u8, vmaxq_s32, vmaxvq_s32,
    vmovn_s32, vmovn_u32, vmulq_f64, vqabsq_s32, vqmovn_high_s64, vqmovn_s64,
    vreinterpretq_f32_f64, vreinterpretq_f32_u8, vreinterpretq_f64_f32, vreinterpretq_s32_u32,
    vreinterpretq_u8_s16, vshlq_n_s16, vshrq_n_s16, vst1_s16, vst1q_u8, vsubq_s16, vtrn1q_f32,
    vtrn1q_f64, vtrn2q_f32, vtrn2q_f64, vuzp1q_u8, vuzp2q_u8, vzip1q_u8, vzip2q_u8,
};

use super::{difference_code, Points, FINEST_STEP_UM, INVALID, MAX_STEPS};

/// Number of points worked on at a time, a multiple of 16.
const BLOCK: usize = 512;

/// The steps of a block's points on one axis, after those of the point before
/// the block.
type Steps = [i16; BLOCK + 1];

/// Bytes of a point that one load covers, and the planes they belong to.
struct Window {
    offset: usize,
    /// Position in the window, and the plane.
    planes: Vec<(usize, usize)>,
}

/// Fills in the body of a packed message and returns the size of a step.
pub(super) fn write_body(points: &Points, body: &mut [u8]) -> Option<u32> {
    let windows = windows(points);
    if write_planes(points, &windows, body, FINEST_STEP_UM) {
        return Some(FINEST_STEP_UM);
    }
    let step_um = points.step_um()?;
    write_planes(points, &[], body, step_um);
    Some(step_um)
}

/// Groups the planes after the positions into as few loads of 16 bytes as their
/// order in a point allows.
fn windows(points: &Points) -> Vec<Window> {
    let mut left: Vec<(usize, usize)> = points.planes.iter().copied().zip(6..).collect();
    left.sort_unstable();
    let mut windows: Vec<Window> = Vec::new();
    for (byte, plane) in left {
        match windows.last_mut() {
            Some(window) if byte < window.offset + 16 => {
                window.planes.push((byte - window.offset, plane));
            }
            _ => {
                let offset = byte.min(points.point_step.saturating_sub(16));
                windows.push(Window {
                    offset,
                    planes: vec![(byte - offset, plane)],
                });
            }
        }
    }
    windows
}

/// Writes the positions and the planes of `windows`. Returns false if a
/// coordinate is too far for the step, with the positions left incomplete.
fn write_planes(points: &Points, windows: &[Window], body: &mut [u8], step_um: u32) -> bool {
    let count = points.count;
    let mut steps: [Steps; 3] = [[0; BLOCK + 1]; 3];
    let mut in_range = true;
    let mut start = 0;
    while start < count {
        let length = BLOCK
            .min(count - start)
            .min(points.row - start % points.row);
        let offset = points.offset(start);
        in_range = in_range && read_steps(points, offset, length, step_um, &mut steps);
        if in_range {
            for (axis, steps) in steps.iter_mut().enumerate() {
                let (low, high) =
                    body[2 * axis * count..(2 * axis + 2) * count].split_at_mut(count);
                let block = start..start + length;
                write_differences(steps, &mut low[block.clone()], &mut high[block]);
                steps[0] = steps[length];
            }
        } else if windows.is_empty() {
            return false;
        }
        for window in windows {
            write_window(points, window, offset, start, length, body);
        }
        start += length;
    }
    in_range
}

/// Reads the coordinates of `length` points from `offset` on as steps. Returns
/// false if one of them is too far.
fn read_steps(
    points: &Points,
    offset: usize,
    length: usize,
    step_um: u32,
    steps: &mut [Steps; 3],
) -> bool {
    let [x, y, z] = points.axes;
    let adjacent = !points.big_endian && y == x + 4 && z == x + 8;
    let mut index = 0;
    // SAFETY: NEON is part of every aarch64 target. `load_positions` gets at
    // least 16 readable bytes at each of its four offsets, and the stores stay
    // within `steps`, as `index + 4 <= BLOCK`.
    unsafe {
        let scale = vdupq_n_f64(1e6 / f64::from(step_um));
        let mut farthest = vdupq_n_s32(0);
        while index < length {
            let first = offset + index * points.point_step;
            let last = first + 3 * points.point_step + x + 16;
            let position = if adjacent && index + 4 <= length && last <= points.data.len() {
                load_positions(&points.data[first + x..last], points.point_step)
            } else {
                let mut positions = [[0.0; 3]; 4];
                for (lane, position) in positions.iter_mut().enumerate().take(length - index) {
                    *position = points.position(first + lane * points.point_step);
                }
                [0, 1, 2].map(|axis| {
                    let lane = positions.map(|position| position[axis]);
                    vld1q_f32(lane.as_ptr())
                })
            };
            let finite = position.map(|v| vcleq_f32(vabsq_f32(v), vdupq_n_f32(f32::MAX)));
            let valid = vmovn_u32(vandq_u32(vandq_u32(finite[0], finite[1]), finite[2]));
            for axis in 0..3 {
                let v = position[axis];
                let low = vmulq_f64(vcvt_f64_f32(vget_low_f32(v)), scale);
                let high = vmulq_f64(vcvt_high_f64_f32(v), scale);
                let rounded =
                    vqmovn_high_s64(vqmovn_s64(vcvtaq_s64_f64(low)), vcvtaq_s64_f64(high));
                let distance = vandq_s32(vqabsq_s32(rounded), vreinterpretq_s32_u32(finite[axis]));
                farthest = vmaxq_s32(farthest, distance);
                let q = vbsl_s16(valid, vmovn_s32(rounded), vdup_n_s16(INVALID));
                vst1_s16(steps[axis][1 + index..5 + index].as_mut_ptr(), q);
            }
            index += 4;
        }
        vmaxvq_s32(farthest) <= MAX_STEPS
    }
}

/// Loads three adjacent coordinates of four points.
///
/// # Safety
///
/// `data` must hold 16 bytes at 0, 1, 2 and 3 times `point_step`.
#[inline(always)]
unsafe fn load_positions(data: &[u8], point_step: usize) -> [float32x4_t; 3] {
    let load = |lane: usize| vreinterpretq_f32_u8(vld1q_u8(data.as_ptr().add(lane * point_step)));
    let (a, b, c, d) = (load(0), load(1), load(2), load(3));
    let xz_ab = vreinterpretq_f64_f32(vtrn1q_f32(a, b));
    let xz_cd = vreinterpretq_f64_f32(vtrn1q_f32(c, d));
    let y_ab = vreinterpretq_f64_f32(vtrn2q_f32(a, b));
    let y_cd = vreinterpretq_f64_f32(vtrn2q_f32(c, d));
    [
        vreinterpretq_f32_f64(vtrn1q_f64(xz_ab, xz_cd)),
        vreinterpretq_f32_f64(vtrn1q_f64(y_ab, y_cd)),
        vreinterpretq_f32_f64(vtrn2q_f64(xz_ab, xz_cd)),
    ]
}

/// Writes the codes of the differences between consecutive steps, one for each
/// byte of `low` and `high`.
fn write_differences(steps: &Steps, low: &mut [u8], high: &mut [u8]) {
    let length = low.len();
    assert!(length <= BLOCK && high.len() == length);
    let vectors = length / 16;
    for vector in 0..vectors {
        let at = vector * 16;
        // SAFETY: `at + 16 <= length`, so the loads end at `steps[length]` at
        // most and the stores within `low` and `high`.
        unsafe {
            let code = |at: usize| {
                let previous = vld1q_s16(steps.as_ptr().add(at));
                let d = vsubq_s16(vld1q_s16(steps.as_ptr().add(at + 1)), previous);
                vreinterpretq_u8_s16(veorq_s16(vshlq_n_s16::<1>(d), vshrq_n_s16::<15>(d)))
            };
            let (first, second) = (code(at), code(at + 8));
            vst1q_u8(low.as_mut_ptr().add(at), vuzp1q_u8(first, second));
            vst1q_u8(high.as_mut_ptr().add(at), vuzp2q_u8(first, second));
        }
    }
    for at in vectors * 16..length {
        [low[at], high[at]] = difference_code(steps[at + 1], steps[at]);
    }
}

/// Writes the planes of one window for `length` points from `offset` on, which
/// are the points from `start` on in the body.
fn write_window(
    points: &Points,
    window: &Window,
    offset: usize,
    start: usize,
    length: usize,
    body: &mut [u8],
) {
    let step = points.point_step;
    let mut index = 0;
    while index + 16 <= length {
        let first = offset + index * step + window.offset;
        let Some(data) = points.data.get(first..first + 15 * step + 16) else {
            break;
        };
        // SAFETY: `data` holds 16 bytes at each multiple of `step` up to 15.
        let columns = unsafe {
            let mut rows = [vdupq_n_u8(0); 16];
            for (row, bytes) in rows.iter_mut().enumerate() {
                *bytes = vld1q_u8(data.as_ptr().add(row * step));
            }
            transpose(rows)
        };
        for (byte, plane) in &window.planes {
            let at = plane * points.count + start + index;
            // SAFETY: The slice has the 16 bytes that are written.
            unsafe { vst1q_u8(body[at..at + 16].as_mut_ptr(), columns[*byte]) };
        }
        index += 16;
    }
    for index in index..length {
        let point = offset + index * step + window.offset;
        for (byte, plane) in &window.planes {
            body[plane * points.count + start + index] = points.data[point + byte];
        }
    }
}

/// Transposes 16 rows of 16 bytes.
#[inline(always)]
unsafe fn transpose(mut rows: [uint8x16_t; 16]) -> [uint8x16_t; 16] {
    for _ in 0..4 {
        let mut next = rows;
        for i in 0..8 {
            next[2 * i] = vzip1q_u8(rows[i], rows[i + 8]);
            next[2 * i + 1] = vzip2q_u8(rows[i], rows[i + 8]);
        }
        rows = next;
    }
    rows
}
