use super::*;
#[path = "bench.rs"]
mod bench;
use std::io::Read;
fn body(n: usize, mut seed: u64) -> Bytes {
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        v.push(
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/"[seed as usize & 63],
        )
    }
    v.into()
}
fn save(cache: &Cache, b: Bytes) {
    let p = Packed::pack(b.clone(), "s".into(), cache.clone(), true).unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert("x-magpie-kept-body", field(&Sha256::digest(&b).into()));
    p.confirm(&headers, cache);
}
fn verify(p: &Packed, dict: &[u8], want: &[u8]) {
    let mut out = vec![];
    if p.previous.is_some() {
        assert_eq!(&p.bytes[..8], &MAGIC);
        assert_eq!(&p.bytes[8..40], &Sha256::digest(dict)[..]);
        zstd::stream::read::Decoder::with_dictionary(&p.bytes[40..], dict)
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
    } else {
        flate2::read::GzDecoder::new(&p.bytes[..])
            .read_to_end(&mut out)
            .unwrap();
    }
    assert!(
        out == want,
        "round trip mismatch: {} vs {}",
        out.len(),
        want.len()
    );
}
#[test]
fn boundaries() {
    for n in [
        16384, 65539, 131071, 131072, 131073, 131074, 132095, 262145, 1048577,
    ] {
        let b = body(n, 35);
        let cache = Cache::default();
        save(&cache, b.clone());
        let p = Packed::pack(b.clone(), "s".into(), cache.clone(), false).unwrap();
        assert!(p.previous.is_some());
        verify(&p, &b, &b);
        let alt = Packed::pack(b.clone(), "other".into(), cache.clone(), false).unwrap();
        assert!(alt.previous.is_none());
    }
}
#[test]
fn compare_long_image_and_diverged_history() {
    let a = body(6 * MIB, 55);
    let b = body(6 * MIB, 77);
    let mut x = Vec::from(&b[..300]);
    x.extend(&a[0..3 * MIB]);
    x.extend(&b[200..290]);
    x.extend(&a[3 * MIB + 17..]);
    x.extend(b"next turn");
    let x = Bytes::from(x);
    let pool = Cache::default();
    save(&pool, a.clone());
    save(&pool, b.clone());
    let only = Cache::default();
    save(&only, b);
    let start = Instant::now();
    let old = Packed::pack(x.clone(), "s".into(), only, false).unwrap();
    let t = start.elapsed();
    let start = Instant::now();
    let new = Packed::pack(x.clone(), "s".into(), pool, false).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(new.previous, Some(field(&Sha256::digest(&a).into())));
    verify(&old, &[], &x);
    verify(&new, &a, &x);
    println!(
        "input={} last={} time={t:?} best={} time={elapsed:?}",
        x.len(),
        old.bytes.len(),
        new.bytes.len()
    );
    assert!(new.bytes.len() < old.bytes.len() / 100);
}
