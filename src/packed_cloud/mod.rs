// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! The packed form of a `sensor_msgs/msg/PointCloud2`: a smaller message that
//! also compresses better.
//!
//! A packed message is little-endian and holds a header and a body.
//!
//! | Size | Header |
//! |---|---|
//! | 4 | `PCPK` |
//! | 1 | Version, 1 |
//! | 1 | Body encoding: 0, or 1 for a compressed body |
//! | 2 | Size of the header |
//! | 4 + 4 | Seconds and nanoseconds of the cloud's stamp |
//! | 4 | Number of points |
//! | 4 | Size of a position step in micrometres |
//! | 2 + n | Length of the frame name, and the name |
//! | 1 | Number of fields other than `x`, `y` and `z` |
//! | 3 + n each | Datatype, count and name length of a field, and the name |
//!
//! The body holds the low bytes and then the high bytes of every `x`, the same
//! for `y` and `z`, and then each field one byte of its value at a time. A
//! position is a whole number of steps, stored as the difference from the point
//! before with the sign in the lowest bit. An invalid point is -32768 steps on
//! all three axes.
//!
//! A compressed body is one raw deflate stream of that body. The header is
//! never compressed.

use edgefirst_schemas::builtin_interfaces::Time;
use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use miniz_oxide::deflate::core::{compress as deflate, CompressorOxide, TDEFLFlush, TDEFLStatus};
use miniz_oxide::DataFormat;

#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod tests;

const MAGIC: [u8; 4] = *b"PCPK";
const VERSION: u8 = 1;
const BODY_PLAIN: u8 = 0;
const BODY_DEFLATED: u8 = 1;
/// The least room the compressor is given to write to.
const DEFLATE_ROOM: usize = 4096;
/// Size of the header up to the frame name.
const FIXED_HEADER: usize = 26;
const FLOAT32: u8 = 7;
/// Size in bytes of each `PointField` datatype, by its code.
const DATATYPE_SIZES: [usize; 9] = [0, 1, 1, 2, 2, 4, 4, 4, 8];
/// The most fields other than `x`, `y` and `z`.
const MAX_OTHER_FIELDS: usize = u8::MAX as usize;
const FINEST_STEP_UM: u32 = 2000;
/// The most steps a coordinate can be from zero.
const MAX_STEPS: i32 = i16::MAX as i32;
/// The number of steps that marks an invalid point.
const INVALID: i16 = i16::MIN;

/// Packs a CDR-encoded `PointCloud2`, with SIMD instructions where the target
/// has them.
///
/// Returns `None` for a message that isn't a valid cloud or that the packed
/// form can't hold, and if there is no memory for the result. The body of the
/// result is at most the size of the cloud's data and 6 bytes for each point.
pub fn pack(cdr: &[u8]) -> Option<Vec<u8>> {
    #[cfg(target_arch = "aarch64")]
    return pack_with(cdr, neon::write_body);
    #[cfg(not(target_arch = "aarch64"))]
    pack_scalar(cdr)
}

/// Does the same as [`pack`], one value at a time.
pub fn pack_scalar(cdr: &[u8]) -> Option<Vec<u8>> {
    pack_with(cdr, write_body)
}

/// Compresses the body of a message that [`pack`] returned, with a deflate
/// `level` from 1, the fastest, to 9.
///
/// Returns `None` if there is no memory for the result, and for a message that
/// isn't packed or whose body is compressed already. Aborts like any other
/// allocation if there is none for the compressor itself.
pub fn compress(message: &[u8], level: u8) -> Option<Vec<u8>> {
    if !message.starts_with(&[MAGIC.as_slice(), &[VERSION, BODY_PLAIN]].concat()) {
        return None;
    }
    let header = u16::from_le_bytes(message.get(6..8)?.try_into().ok()?);
    let (header, mut body) = message.split_at_checked(header.into())?;
    if header.len() <= FIXED_HEADER {
        return None;
    }
    let mut output = Vec::new();
    output.try_reserve(header.len() + body.len() / 4).ok()?;
    output.extend(header);
    output[5] = BODY_DEFLATED;

    let mut compressor = Box::<CompressorOxide>::default();
    compressor.set_format_and_level(DataFormat::Raw, level);
    let mut written = output.len();
    loop {
        output.try_reserve(DEFLATE_ROOM).ok()?;
        output.resize(output.capacity(), 0);
        let room = &mut output[written..];
        let (status, taken, given) = deflate(&mut compressor, body, room, TDEFLFlush::Finish);
        written += given;
        output.truncate(written);
        body = &body[taken..];
        match status {
            TDEFLStatus::Done => return Some(output),
            TDEFLStatus::Okay => {}
            _ => return None,
        }
    }
}

/// Returns the stamp of a packed message, or `None` for any other message.
pub fn stamp(message: &[u8]) -> Option<Time> {
    if !message.starts_with(&MAGIC) {
        return None;
    }
    Some(Time {
        sec: i32::from_le_bytes(message.get(8..12)?.try_into().ok()?),
        nanosec: u32::from_le_bytes(message.get(12..16)?.try_into().ok()?),
    })
}

/// Packs a cloud, with `write_body` filling in the body and returning the size
/// of a step.
fn pack_with(
    cdr: &[u8],
    write_body: impl Fn(&Points, &mut [u8]) -> Option<u32>,
) -> Option<Vec<u8>> {
    let cloud = PointCloud2::from_cdr(cdr).ok()?;
    if cloud.fields_len() as usize > 3 + MAX_OTHER_FIELDS {
        return None;
    }
    let fields = cloud.fields();
    let points = Points::of(&cloud, &fields)?;
    let mut message = header(&cloud, &fields, points.count)?;
    let body = message.len();
    let length = points.count.checked_mul(6 + points.planes.len())?;
    message.try_reserve_exact(length).ok()?;
    message.resize(body.checked_add(length)?, 0);
    let step_um = write_body(&points, &mut message[body..])?;
    message[20..24].copy_from_slice(&step_um.to_le_bytes());
    Some(message)
}

fn is_axis(field: &PointFieldView) -> bool {
    matches!(field.name, "x" | "y" | "z")
}

/// Returns the header of a packed message, with 0 as the size of a step.
fn header(
    cloud: &PointCloud2<&[u8]>,
    fields: &[PointFieldView],
    point_count: usize,
) -> Option<Vec<u8>> {
    let frame = cloud.frame_id().as_bytes();
    let others = || fields.iter().filter(|field| !is_axis(field));
    let entries: usize = others().map(|field| 3 + field.name.len()).sum();
    let length = u16::try_from(FIXED_HEADER + frame.len() + 1 + entries).ok()?;

    let stamp = cloud.stamp();
    let mut header = Vec::new();
    header.try_reserve_exact(length.into()).ok()?;
    header.extend(MAGIC);
    header.extend([VERSION, BODY_PLAIN]);
    header.extend(length.to_le_bytes());
    header.extend(stamp.sec.to_le_bytes());
    header.extend(stamp.nanosec.to_le_bytes());
    header.extend(u32::try_from(point_count).ok()?.to_le_bytes());
    header.extend(0u32.to_le_bytes());
    header.extend(u16::try_from(frame.len()).ok()?.to_le_bytes());
    header.extend(frame);
    header.push(u8::try_from(others().count()).ok()?);
    for field in others() {
        let name = field.name.as_bytes();
        header.push(field.datatype);
        header.push(u8::try_from(field.count).ok()?);
        header.push(u8::try_from(name.len()).ok()?);
        header.extend(name);
    }
    Some(header)
}

/// Where the values of a cloud's points are. Every offset lies within a point,
/// and every point within `data`.
struct Points<'a> {
    data: &'a [u8],
    count: usize,
    /// Number of points that follow each other without a gap.
    row: usize,
    row_step: usize,
    point_step: usize,
    big_endian: bool,
    /// Offsets of `x`, `y` and `z` in a point.
    axes: [usize; 3],
    /// Offset in a point of the byte each plane after the positions holds. There
    /// are at most `point_step`, and none for a cloud without points.
    planes: Vec<usize>,
}

impl<'a> Points<'a> {
    /// Returns `None` if the cloud contradicts itself, has no usable position,
    /// or has other fields that together are larger than a point.
    fn of(cloud: &'a PointCloud2<&[u8]>, fields: &[PointFieldView]) -> Option<Self> {
        let width = cloud.width() as usize;
        let height = cloud.height() as usize;
        let count = width.checked_mul(height)?;
        let point_step = cloud.point_step() as usize;
        let row_step = cloud.row_step() as usize;
        let data = cloud.data();
        let row_length = width.checked_mul(point_step)?;
        if count > 0 && (row_length > row_step || row_step.checked_mul(height)? > data.len()) {
            return None;
        }

        let big_endian = cloud.is_bigendian();
        let mut plane_count = 0;
        let mut planes = Vec::new();
        for field in fields {
            let size = *DATATYPE_SIZES.get(field.datatype as usize)?;
            let elements = usize::from(u8::try_from(field.count).ok()?);
            let offset = field.offset as usize;
            if size * elements == 0 || offset + size * elements > point_step {
                return None;
            }
            if is_axis(field) {
                continue;
            }
            plane_count += size * elements;
            if plane_count > point_step {
                return None;
            }
            if count == 0 {
                continue;
            }
            planes.try_reserve(size * elements).ok()?;
            for element in 0..elements {
                let value = offset + element * size;
                planes.extend(
                    (0..size).map(|byte| value + if big_endian { size - 1 - byte } else { byte }),
                );
            }
        }

        let gapless = row_length == row_step;
        Some(Self {
            data,
            count,
            row: if gapless { count } else { width },
            row_step,
            point_step,
            big_endian,
            axes: [
                axis_offset(fields, "x")?,
                axis_offset(fields, "y")?,
                axis_offset(fields, "z")?,
            ],
            planes,
        })
    }

    /// Returns the offset in `data` of a point.
    fn offset(&self, index: usize) -> usize {
        index / self.row * self.row_step + index % self.row * self.point_step
    }

    /// Returns the position of the point at `offset` in `data`.
    fn position(&self, offset: usize) -> [f32; 3] {
        self.axes.map(|axis| {
            let at = offset + axis;
            let bytes = [
                self.data[at],
                self.data[at + 1],
                self.data[at + 2],
                self.data[at + 3],
            ];
            if self.big_endian {
                f32::from_be_bytes(bytes)
            } else {
                f32::from_le_bytes(bytes)
            }
        })
    }

    /// Returns the smallest step that covers every finite coordinate, in
    /// micrometres.
    fn step_um(&self) -> Option<u32> {
        let farthest = (0..self.count)
            .flat_map(|index| self.position(self.offset(index)))
            .filter(|v| v.is_finite())
            .fold(0.0, |farthest: f32, v| farthest.max(v.abs()));
        let mut step_um = FINEST_STEP_UM;
        while steps(farthest, step_um) > f64::from(MAX_STEPS) {
            step_um = step_um.checked_mul(2)?;
        }
        Some(step_um)
    }
}

/// Returns the offset of the one `FLOAT32` field called `name`.
fn axis_offset(fields: &[PointFieldView], name: &str) -> Option<usize> {
    let mut named = fields.iter().filter(|field| field.name == name);
    let field = named.next()?;
    let usable = field.datatype == FLOAT32 && field.count == 1 && named.next().is_none();
    usable.then_some(field.offset as usize)
}

/// Returns a coordinate in steps, with halves rounded away from zero.
fn steps(v: f32, step_um: u32) -> f64 {
    (f64::from(v) / (f64::from(step_um) / 1e6)).round()
}

/// Returns the code of the difference between two numbers of steps.
fn difference_code(q: i16, previous: i16) -> [u8; 2] {
    let d = q.wrapping_sub(previous);
    ((d << 1) ^ (d >> 15)).to_le_bytes()
}

/// Fills in the body of a packed message and returns the size of a step.
fn write_body(points: &Points, body: &mut [u8]) -> Option<u32> {
    let step_um = points.step_um()?;
    let count = points.count;
    let mut previous = [0; 3];
    for index in 0..count {
        let offset = points.offset(index);
        let position = points.position(offset);
        let valid = position.iter().all(|v| v.is_finite());
        for axis in 0..3 {
            let q = if valid {
                steps(position[axis], step_um) as i16
            } else {
                INVALID
            };
            let [low, high] = difference_code(q, previous[axis]);
            body[2 * axis * count + index] = low;
            body[(2 * axis + 1) * count + index] = high;
            previous[axis] = q;
        }
        for (plane, byte) in points.planes.iter().enumerate() {
            body[(6 + plane) * count + index] = points.data[offset + byte];
        }
    }
    Some(step_um)
}
