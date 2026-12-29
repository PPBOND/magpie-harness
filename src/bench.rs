//! Compiled only for the isolated --ignored single-thread test.
use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
struct Meter;
#[global_allocator]
static A: Meter = Meter;
static COUNT: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);
// SAFETY: delegate the original pointer and layout to System verbatim. No allocation in counters.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.fetch_add(1, Relaxed);
        TOTAL.fetch_add(l.size(), Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        COUNT.fetch_add(1, Relaxed);
        TOTAL.fetch_add(n, Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}
#[test]
#[ignore = "serial microbenchmark"]
fn upload() {
    for (size, case) in [
        (6 * MIB, "append"),
        (6 * MIB, "insert"),
        (512 * 1024, "append"),
    ] {
        let b = body(size, 42);
        let pos = if case == "append" {
            size - 83
        } else {
            size / 3
        };
        let mut x = b[..pos].to_vec();
        x.extend_from_slice(b"new tool result: ok.\n".repeat(100).as_slice());
        x.extend_from_slice(&b[pos..]);
        let x = Bytes::from(x);
        let cache = Cache::default();
        save(&cache, b.clone());
        let mut samples = vec![];
        for trial in 0..10 {
            COUNT.store(0, Relaxed);
            TOTAL.store(0, Relaxed);
            let start = Instant::now();
            let packed = Packed::pack(x.clone(), "s".into(), cache.clone(), false).unwrap();
            let us = start.elapsed().as_micros();
            let vals = (
                us,
                packed.bytes.len(),
                COUNT.load(Relaxed),
                TOTAL.load(Relaxed),
            );
            verify(&packed, &b, &x);
            if trial > 0 {
                samples.push(vals)
            }
        }
        samples.sort_unstable();
        println!(
            "BENCH {case} {size} (median_us,wire_bytes,rust_allocs,rust_bytes) {:?}",
            samples[4]
        );
    }
}

#[test]
#[ignore = "serial microbenchmark"]
fn png_resume_cost() {
    let (old, raw) = png_history();
    let sum = Sha256::digest(&old).into();
    let cache = Cache::default();
    for resume in [false, true] {
        let mut samples = Vec::new();
        for trial in 0..10 {
            COUNT.store(0, Relaxed);
            TOTAL.store(0, Relaxed);
            let start = Instant::now();
            let p = if resume {
                Packed::resume(raw.clone(), "s".into(), old.len(), sum, false).unwrap()
            } else {
                // At 3h the old client indexed the entire request and sent gzip.
                let p = Packed::pack(raw.clone(), "s".into(), cache.clone(), false).unwrap();
                p.next.as_ref().unwrap().anchors();
                p
            };
            let sample = (
                start.elapsed().as_micros(),
                p.bytes.len(),
                COUNT.load(Relaxed),
                TOTAL.load(Relaxed),
            );
            verify(&p, &old, &raw);
            assert_eq!(p.previous.is_some(), resume);
            if trial > 0 {
                samples.push(sample);
            }
        }
        samples.sort_unstable();
        println!(
            "BENCH 3h PNG resume={resume} raw={} (median_us,wire_bytes,rust_allocs,rust_bytes) {:?}",
            raw.len(),
            samples[4]
        );
    }
}
