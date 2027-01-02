// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! How much memory packing a point cloud takes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use edgefirst_schemas::sensor_msgs::{PointCloud2, PointFieldView};
use edgefirst_websrv::packed_cloud::{pack, pack_scalar};

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// The system's allocator, adding up what each thread asks for.
struct Counting;

fn count(size: usize) {
    let _ = ALLOCATED.try_with(|total| total.set(total.get() + size));
}

// SAFETY: Every call goes to the system's allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        System.realloc(ptr, layout, size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Returns a cloud of `points` points of `point_step` bytes, with `others`
/// fields of `count` FLOAT64 values that all start at the same byte.
fn cloud(points: usize, point_step: usize, others: usize, count: u32) -> Vec<u8> {
    let field = |name, offset, datatype, count| PointFieldView {
        name,
        offset,
        datatype,
        count,
    };
    let mut fields = vec![
        field("x", 0, 7, 1),
        field("y", 4, 7, 1),
        field("z", 8, 7, 1),
    ];
    fields.extend((0..others).map(|_| field("a", 0, 8, count)));
    PointCloud2::builder()
        .frame_id("lidar")
        .height(1)
        .width(points as u32)
        .fields(&fields)
        .point_step(point_step as u32)
        .row_step((points * point_step) as u32)
        .data(&vec![0; points * point_step])
        .build()
        .unwrap()
        .into_cdr()
}

/// Packs `cdr` both ways and returns the most bytes one of them asked for, and
/// whether the cloud was packed, which must be the same for both.
fn allocated(cdr: &[u8]) -> (usize, bool) {
    let [(bytes, packed), (scalar_bytes, scalar_packed)] = [pack, pack_scalar].map(|pack| {
        let before = ALLOCATED.get();
        let packed = pack(cdr).is_some();
        (ALLOCATED.get() - before, packed)
    });
    assert_eq!(packed, scalar_packed);
    (bytes.max(scalar_bytes), packed)
}

#[test]
fn fields_that_overlap_too_much_take_little_memory() {
    let (bytes, packed) = allocated(&cloud(514, 2040, 255, 255));
    assert!(!packed);
    assert!(bytes < 200_000, "{bytes} bytes");
}

#[test]
fn a_long_list_of_fields_takes_no_memory() {
    let (bytes, packed) = allocated(&cloud(1, 2040, 50_000, 255));
    assert!(!packed);
    assert_eq!(bytes, 0);
}

#[test]
fn a_cloud_without_points_takes_little_memory() {
    let (bytes, packed) = allocated(&cloud(0, 255 * 255 * 8, 255, 255));
    assert!(packed);
    assert!(bytes < 100_000, "{bytes} bytes");
}

#[test]
fn a_packed_cloud_takes_little_more_than_its_data() {
    let cdr = cloud(20_000, 32, 1, 4);
    let (bytes, packed) = allocated(&cdr);
    assert!(packed);
    assert!(bytes < cdr.len() + 6 * 20_000 + 4096, "{bytes} bytes");
}
