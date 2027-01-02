// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use edgefirst_schemas::builtin_interfaces::Time;

macro_rules! fixture {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!("../../tests/fixtures/packed/", $name, ".cdr")) as &[u8],
            include_bytes!(concat!("../../tests/fixtures/packed/", $name, ".packed")) as &[u8],
        )
    };
}

macro_rules! deflated {
    ($name:literal) => {
        (
            $name,
            include_bytes!(concat!("../../tests/fixtures/packed/", $name, ".packed")) as &[u8],
            include_bytes!(concat!(
                "../../tests/fixtures/packed/",
                $name,
                ".deflated.packed"
            )) as &[u8],
        )
    };
}

const FIXTURES: [(&str, &[u8], &[u8]); 12] = [
    fixture!("example"),
    fixture!("empty"),
    fixture!("xyz-only"),
    fixture!("fusion-lidar"),
    fixture!("fusion-lidar-plain"),
    fixture!("fusion-model"),
    fixture!("clusters"),
    fixture!("nan"),
    fixture!("far"),
    fixture!("range-edge"),
    fixture!("padded"),
    fixture!("big-endian"),
];

const FLOAT32: u8 = 7;
const SIZES: [usize; 9] = [0, 1, 1, 2, 2, 4, 4, 4, 8];

const DEFLATED: [(&str, &[u8], &[u8]); 6] = [
    deflated!("example"),
    deflated!("empty"),
    deflated!("fusion-lidar"),
    deflated!("nan"),
    deflated!("far"),
    deflated!("big-endian"),
];

/// Returns the message with a plain body that `message`, one with a compressed
/// body, stands for. Returns `None` if the stream does not end with the message
/// or does not give a body of `length` bytes.
fn inflated(message: &[u8], length: usize) -> Option<Vec<u8>> {
    use miniz_oxide::inflate::core::{decompress, inflate_flags, DecompressorOxide};
    use miniz_oxide::inflate::TINFLStatus;

    assert_eq!((message[4], message[5]), (VERSION, BODY_DEFLATED));
    let (header, body) = message.split_at(header_length(message));
    let mut output = [header, &vec![0; length]].concat();
    output[5] = BODY_PLAIN;
    let (status, taken, given) = decompress(
        &mut DecompressorOxide::new(),
        body,
        &mut output[header.len()..],
        0,
        inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    let complete = (TINFLStatus::Done, body.len(), length) == (status, taken, given);
    complete.then_some(output)
}

fn header_length(message: &[u8]) -> usize {
    u16::from_le_bytes([message[6], message[7]]).into()
}

/// A small deterministic random number generator.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn coordinate(&mut self, reach: f32) -> f32 {
        match self.below(40) {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => (self.below(1000) as f32 - 500.0) / 8.0,
            4 => -0.0,
            _ => (self.next() as i32 as f32 / i32::MAX as f32) * reach,
        }
    }
}

struct Cloud {
    fields: Vec<(String, u32, u8, u32)>,
    height: u32,
    width: u32,
    point_step: u32,
    row_step: u32,
    big_endian: bool,
    data: Vec<u8>,
    frame: String,
}

impl Cloud {
    /// Returns a dense little-endian cloud with only positions.
    fn of(points: &[[f32; 3]]) -> Self {
        let axis = |name: &str, offset| (name.to_string(), offset, FLOAT32, 1);
        Self {
            fields: vec![axis("x", 0), axis("y", 4), axis("z", 8)],
            height: 1,
            width: points.len() as u32,
            point_step: 12,
            row_step: 12 * points.len() as u32,
            big_endian: false,
            data: points
                .iter()
                .flatten()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            frame: "lidar".to_string(),
        }
    }

    fn cdr(&self) -> Vec<u8> {
        let fields: Vec<_> = self
            .fields
            .iter()
            .map(|(name, offset, datatype, count)| PointFieldView {
                name,
                offset: *offset,
                datatype: *datatype,
                count: *count,
            })
            .collect();
        PointCloud2::builder()
            .stamp(Time {
                sec: -7,
                nanosec: 999_999_999,
            })
            .frame_id(self.frame.as_str())
            .height(self.height)
            .width(self.width)
            .fields(&fields)
            .is_bigendian(self.big_endian)
            .point_step(self.point_step)
            .row_step(self.row_step)
            .data(&self.data)
            .is_dense(false)
            .build()
            .unwrap()
            .into_cdr()
    }
}

/// Returns a cloud with a random layout, size, byte order and content.
fn random_cloud(random: &mut Random) -> Cloud {
    let mut names = vec!["x", "y", "z"];
    names.extend(["a", "bb", "ccc", "dddd", "e"].iter().take(random.below(6)));
    if random.below(2) == 0 {
        for i in (1..names.len()).rev() {
            names.swap(i, random.below(i + 1));
        }
    }
    let padding = if random.below(2) == 0 { 4 } else { 1 };
    let mut offset = random.below(padding);
    let mut fields = Vec::new();
    for name in names {
        let (datatype, count) = match name {
            "x" | "y" | "z" => (FLOAT32, 1),
            _ => (1 + random.below(8) as u8, 1 + random.below(3) as u32),
        };
        fields.push((name.to_string(), offset as u32, datatype, count));
        offset += SIZES[datatype as usize] * count as usize + random.below(padding);
    }
    let height = 1 + random.below(3);
    let width = random.below(700);
    let row_step = width * offset + random.below(padding);
    let mut data: Vec<u8> = (0..height * row_step)
        .map(|_| random.next() as u8)
        .collect();
    let big_endian = random.below(3) == 0;
    let reach = [1.0, 60.0, 65.6, 500.0][random.below(4)];
    for row in 0..height {
        for column in 0..width {
            for (_, axis, _, _) in fields.iter().filter(|f| ["x", "y", "z"].contains(&&*f.0)) {
                let value = random.coordinate(reach);
                let at = row * row_step + column * offset + *axis as usize;
                data[at..at + 4].copy_from_slice(&if big_endian {
                    value.to_be_bytes()
                } else {
                    value.to_le_bytes()
                });
            }
        }
    }
    Cloud {
        fields,
        height: height as u32,
        width: width as u32,
        point_step: offset as u32,
        row_step: row_step as u32,
        big_endian,
        data,
        frame: "map".to_string(),
    }
}

fn u32_at(message: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(message[at..at + 4].try_into().unwrap())
}

/// Returns the coordinates of a packed message, NaN for an invalid point.
fn positions(message: &[u8]) -> Vec<[f32; 3]> {
    let body = &message[u16::from_le_bytes([message[6], message[7]]) as usize..];
    let count = u32_at(message, 16) as usize;
    let step = f64::from(u32_at(message, 20)) / 1e6;
    let mut points = vec![[0.0; 3]; count];
    for axis in 0..3 {
        let planes = &body[2 * axis * count..];
        let mut q = 0i16;
        for (i, point) in points.iter_mut().enumerate() {
            let c = u16::from_le_bytes([planes[i], planes[count + i]]);
            q = q.wrapping_add((c >> 1) as i16 ^ -((c & 1) as i16));
            point[axis] = if q == i16::MIN {
                f32::NAN
            } else {
                (f64::from(q) * step) as f32
            };
        }
    }
    points
}

#[test]
fn every_fixture_packs_to_its_expected_bytes() {
    for (name, cdr, packed) in FIXTURES {
        assert!(
            pack_scalar(cdr).as_deref() == Some(packed),
            "{name}, scalar"
        );
        assert!(pack(cdr).as_deref() == Some(packed), "{name}");
    }
}

#[test]
#[cfg_attr(not(target_arch = "aarch64"), ignore = "only aarch64 has two versions")]
fn both_versions_agree_on_random_clouds() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for i in 0..600 {
        let cdr = random_cloud(&mut random).cdr();
        let expected = pack_scalar(&cdr).expect("a random cloud can be packed");
        assert!(pack(&cdr).unwrap() == expected, "cloud {i}");
    }
}

#[test]
#[cfg_attr(not(target_arch = "aarch64"), ignore = "only aarch64 has two versions")]
fn both_versions_agree_on_every_halfway_coordinate() {
    let halves: Vec<f32> = (-525..=525).map(|i| i as f32 / 8.0).collect();
    for scale in [1.0, 2.0, 64.0] {
        let near = halves.iter().flat_map(|v| {
            let v = v * scale;
            [
                v,
                f32::from_bits(v.to_bits() + 1),
                f32::from_bits(v.to_bits().max(1) - 1),
            ]
        });
        let points: Vec<[f32; 3]> = near.map(|v| [v, -v, v / 2.0]).collect();
        let cdr = Cloud::of(&points).cdr();
        assert!(pack(&cdr) == pack_scalar(&cdr), "scale {scale}");
    }
}

#[test]
fn a_halfway_coordinate_rounds_away_from_zero() {
    let packed = pack(&Cloud::of(&[[0.125, -0.125, 0.0]]).cdr()).unwrap();
    let decoded = positions(&packed)[0];
    assert_eq!(decoded, [0.126, -0.126, 0.0]);
}

#[test]
fn coordinates_come_back_within_half_a_step() {
    let mut random = Random(42);
    for reach in [0.5, 20.0, 65.0, 130.0, 10_000.0] {
        let points: Vec<[f32; 3]> = (0..3000)
            .map(|_| [0; 3].map(|_| random.coordinate(reach)))
            .collect();
        let packed = pack(&Cloud::of(&points).cdr()).unwrap();
        let half_step = f64::from(u32_at(&packed, 20)) / 2e6;
        for (point, decoded) in points.iter().zip(positions(&packed)) {
            let valid = point.iter().all(|v| v.is_finite());
            for (v, d) in point.iter().zip(decoded) {
                assert_eq!(valid, d.is_finite());
                let rounding = f64::from(v.abs()) * f64::from(f32::EPSILON);
                assert!(!valid || (f64::from(*v) - f64::from(d)).abs() <= half_step + rounding);
            }
        }
    }
}

#[test]
fn the_step_is_the_smallest_that_covers_the_cloud() {
    let step = |v| pack(&Cloud::of(&[[0.0, v, 1.0]]).cdr()).map(|m| u32_at(&m, 20));
    assert_eq!(step(65.534), Some(2000));
    assert_eq!(step(-65.534), Some(2000));
    assert_eq!(step(65.536), Some(4000));
    assert_eq!(step(-131.0), Some(4000));
    assert_eq!(step(131.1), Some(8000));
    assert_eq!(step(1.37e8), Some(2000 << 21));
    assert_eq!(step(1.38e8), None);
    assert_eq!(step(f32::MAX), None);
    assert_eq!(step(f32::INFINITY), Some(2000));
}

#[test]
fn a_finite_coordinate_of_an_invalid_point_counts_for_the_step() {
    let packed = pack(&Cloud::of(&[[f32::NAN, 100.0, 0.0]]).cdr()).unwrap();
    assert_eq!(u32_at(&packed, 20), 4000);
}

#[test]
fn a_cloud_the_format_cannot_hold_is_not_packed() {
    let points = [[1.0, 2.0, 3.0]; 4];
    let changed = |change: &dyn Fn(&mut Cloud)| {
        let mut cloud = Cloud::of(&points);
        change(&mut cloud);
        let cdr = cloud.cdr();
        assert_eq!(pack(&cdr), pack_scalar(&cdr));
        pack(&cdr)
    };
    let extra = |name: &str, count| (name.to_string(), 0, 2, count);
    assert!(changed(&|_| ()).is_some());
    assert!(changed(&|c| drop(c.fields.pop())).is_none(), "no z");
    assert!(changed(&|c| c.fields[1].2 = 8).is_none(), "y as FLOAT64");
    assert!(changed(&|c| c.fields[0].3 = 2).is_none(), "two x");
    assert!(
        changed(&|c| c.fields.push(extra("x", 1))).is_none(),
        "x twice"
    );
    assert!(
        changed(&|c| c.fields.push(extra("a", 0))).is_none(),
        "count 0"
    );
    assert!(
        changed(&|c| c.fields.push(extra("a", 12))).is_some(),
        "count 12"
    );
    assert!(
        changed(&|c| c.fields.push(extra("a", 256))).is_none(),
        "count 256"
    );
    assert!(
        changed(&|c| c.fields.push(extra(&"n".repeat(255), 1))).is_some(),
        "255 bytes"
    );
    assert!(
        changed(&|c| c.fields.push(extra(&"n".repeat(256), 1))).is_none(),
        "256 bytes"
    );
    let many = |n, name: &str| {
        changed(&|c| {
            c.fields.extend((0..n).map(|_| extra(name, 1)));
            c.point_step = 300;
            c.row_step = 1200;
            c.data = vec![0; 1200];
        })
    };
    assert!(many(255, "a").is_some(), "255 fields");
    assert!(many(256, "a").is_none(), "256 fields");
    assert!(many(50_000, "a").is_none(), "50000 fields");
    assert!(many(200, &"n".repeat(255)).is_some(), "header of 51 kB");
    assert!(
        many(255, &"n".repeat(255)).is_none(),
        "header over 65535 bytes"
    );
    assert!(
        changed(&|c| c.frame = "f".repeat(65_536)).is_none(),
        "frame name"
    );
}

#[test]
fn fields_may_overlap_up_to_the_size_of_a_point() {
    let packed = |counts: &[u32]| {
        let mut cloud = Cloud::of(&[[1.0, 2.0, 3.0]; 4]);
        for count in counts {
            cloud.fields.push(("a".to_string(), 0, 2, *count));
        }
        let cdr = cloud.cdr();
        assert_eq!(pack(&cdr), pack_scalar(&cdr));
        pack(&cdr)
    };
    let body = |fields: usize| FIXED_HEADER + "lidar".len() + 1 + fields * 4;
    let message = packed(&[6, 6]).unwrap();
    assert_eq!(message.len(), body(2) + 4 * (6 + 12));
    let planes = message[body(2)..].chunks(4).skip(6);
    let expected = 1f32.to_le_bytes().into_iter().chain(2f32.to_le_bytes());
    let expected: Vec<_> = expected.take(6).collect();
    let found: Vec<_> = planes.map(|plane| plane[0]).collect();
    assert_eq!(found, [&expected[..], &expected[..]].concat());
    assert!(packed(&[6, 7]).is_none());
    assert!(packed(&[12, 1]).is_none());
}

#[test]
fn a_coordinate_too_far_for_any_step_is_not_packed() {
    let farthest = |v| pack(&Cloud::of(&[[0.0, v, 0.0], [1.0, 2.0, 3.0]]).cdr());
    assert_eq!(u32_at(&farthest(1.3e8).unwrap(), 20), 4_194_304_000);
    for v in [1.4e8, f32::MAX, f32::MIN] {
        assert!(farthest(v).is_none());
        let cdr = Cloud::of(&[[0.0, v, 0.0]]).cdr();
        assert!(pack_scalar(&cdr).is_none());
    }
}

#[test]
fn a_cloud_that_contradicts_itself_is_not_packed() {
    let changed = |change: &dyn Fn(&mut Cloud)| {
        let mut cloud = Cloud::of(&[[1.0, 2.0, 3.0]; 40]);
        change(&mut cloud);
        let cdr = cloud.cdr();
        assert_eq!(pack(&cdr), pack_scalar(&cdr));
        pack(&cdr)
    };
    assert!(
        changed(&|c| c.data.truncate(479)).is_none(),
        "data too short"
    );
    assert!(changed(&|c| c.width = 41).is_none(), "too many points");
    assert!(
        changed(&|c| c.width = u32::MAX).is_none(),
        "far too many points"
    );
    assert!(changed(&|c| (c.width, c.height) = (u32::MAX, u32::MAX)).is_none());
    assert!(
        changed(&|c| c.row_step = 12).is_none(),
        "row shorter than its points"
    );
    assert!(
        changed(&|c| c.fields[2].1 = 9).is_none(),
        "z past the point"
    );
    assert!(
        changed(&|c| c.fields[2].1 = u32::MAX).is_none(),
        "z far past the point"
    );
    assert!(changed(&|c| c.point_step = 0).is_none(), "no point size");
    assert!(
        changed(&|c| c.fields.push(("a".into(), 0, 9, 1))).is_none(),
        "unknown type"
    );
    assert!(
        changed(&|c| (c.width, c.height) = (0, u32::MAX)).is_some(),
        "no columns"
    );
}

#[test]
fn bytes_that_are_not_a_cloud_are_not_packed() {
    let (_, cdr, _) = FIXTURES[3];
    for end in 0..cdr.len().min(400) {
        assert_eq!(pack(&cdr[..end]), None);
    }
    assert_eq!(pack(&[0xff; 64]), None);
}

#[test]
fn a_packed_message_tells_its_stamp() {
    let packed = pack(&Cloud::of(&[]).cdr()).unwrap();
    let stamp = stamp(&packed).unwrap();
    assert_eq!((stamp.sec, stamp.nanosec), (-7, 999_999_999));
    assert!(super::stamp(FIXTURES[0].1).is_none());
    assert!(super::stamp(b"PCPK").is_none());
}

#[test]
fn a_compressed_body_inflates_to_the_plain_one() {
    for (name, _, packed) in FIXTURES {
        for level in [1, 9] {
            let message = compress(packed, level).unwrap();
            let length = packed.len() - header_length(packed);
            assert!(
                inflated(&message, length).as_deref() == Some(packed),
                "{name}"
            );
        }
    }
}

#[test]
fn a_body_that_does_not_shrink_is_compressed_whole() {
    let mut random = Random(7);
    let header = FIXTURES[1].2;
    for length in [1, 4095, 4096, 300_000] {
        let noise = (0..length).map(|_| random.next() as u8);
        let packed: Vec<u8> = header.iter().copied().chain(noise).collect();
        let message = compress(&packed, 1).unwrap();
        assert!(inflated(&message, length) == Some(packed), "{length}");
    }
}

#[test]
fn only_a_packed_message_with_a_plain_body_is_compressed() {
    let (_, cdr, packed) = FIXTURES[3];
    let message = compress(packed, 1).unwrap();
    for other in [cdr, &message, &packed[..5], &packed[..7], &packed[..40]] {
        assert!(compress(other, 1).is_none());
    }
    for length in 0..=FIXED_HEADER as u16 {
        let mut short = packed.to_vec();
        short[6..8].copy_from_slice(&length.to_le_bytes());
        assert!(compress(&short, 1).is_none(), "{length}");
    }
}

#[test]
fn the_compressed_fixtures_stand_for_the_plain_ones() {
    for (name, packed, message) in DEFLATED {
        let length = packed.len() - header_length(packed);
        assert!(
            inflated(message, length).as_deref() == Some(packed),
            "{name}"
        );
    }
}

#[test]
fn the_damaged_compressed_fixtures_do_not_fit_their_header() {
    let packed = FIXTURES[3].2;
    let length = packed.len() - header_length(packed);
    for message in [
        &include_bytes!("../../tests/fixtures/packed/too-long.deflated.packed")[..],
        &include_bytes!("../../tests/fixtures/packed/short.deflated.packed")[..],
        &include_bytes!("../../tests/fixtures/packed/trailing.deflated.packed")[..],
    ] {
        assert_eq!(message[..5], packed[..5]);
        assert_eq!(
            message[6..header_length(packed)],
            packed[6..header_length(packed)]
        );
        assert!(inflated(message, length).is_none());
    }
}
