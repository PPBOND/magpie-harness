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
    let p = Packed::pack(b.clone(), "s".into(), Cache::default(), false).unwrap();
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
    } else if p.encoding() == "zstd" {
        out = zstd::bulk::decompress(&p.bytes, want.len()).unwrap();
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

#[test]
fn exact_branch_beats_short_head_and_miss_reuses_index() {
    let a = body(6 * MIB, 17);
    let cache = Cache::default();
    save(&cache, a.clone());
    save(&cache, a.slice(..MIN));
    let packed = Packed::pack(a.clone(), "s".into(), cache, false).unwrap();
    verify(&packed, &a, &a);
    assert!(packed.bytes.len() < 1024);
    let next = packed.next.as_ref().unwrap();
    let anchor = next.anchors().values().next().unwrap() as *const u32;
    let retry = packed.fallback(&a).unwrap();
    verify(&retry, &[], &a);
    assert_eq!(
        anchor,
        retry.next.unwrap().anchors().values().next().unwrap() as *const u32
    );
}

#[test]
fn replace_append_only_after_ack() {
    let cache = Cache::default();
    let mut raw = body(512 * 1024, 91).to_vec();
    raw.extend_from_slice(b"]}");
    save(&cache, Bytes::copy_from_slice(&raw));
    for _ in 0..6 {
        let old = raw.clone();
        raw.truncate(raw.len() - 2);
        raw.extend_from_slice(b",{\"role\":\"user\"}]}");
        let p = Packed::pack(
            Bytes::copy_from_slice(&raw),
            "s".into(),
            cache.clone(),
            false,
        )
        .unwrap();
        verify(&p, &old, &raw);
        assert_eq!(cache.lock().unwrap().0[0].body.as_ref(), old.as_slice());
        let mut h = http::HeaderMap::new();
        h.insert("x-magpie-kept-body", field(&Sha256::digest(&raw).into()));
        p.confirm(&h, &cache);
        assert_eq!(cache.lock().unwrap().0.len(), 1);
    }
}

fn png_history() -> (Bytes, Bytes) {
    use image::ImageEncoder;
    use serde_json::json;
    let mut calls = vec![json!({"type":"thinking","thinking":"inspect","signature":"signed-A"})];
    let mut results = Vec::new();
    for i in 1..=4 {
        let pixels = body(800 * 768 * 3, i);
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixels, 800, 768, image::ExtendedColorType::Rgb8)
            .unwrap();
        let image = crate::images::read_file(&mut png.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(image["source"]["data"], STANDARD.encode(&png));
        let id = format!("read-{i}");
        calls.push(json!({"type":"tool_use","id":id,"name":"read_file",
                          "input":{"path":format!("{i}.png")}}));
        results.push(json!({"type":"tool_result","tool_use_id":id,
                            "is_error":false,"content":[image]}));
    }
    let mut req = json!({"messages":[
        {"role":"user","content":"inspect"},
        {"role":"assistant","content":calls},
        {"role":"user","content":results}
    ]});
    let old = serde_json::to_vec(&req).unwrap();
    req["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":[{"type":"text","text":"seen"}]}),
        json!({"role":"user","content":[{"type":"text","text":"continue"}]}),
    ]);
    (old.into(), serde_json::to_vec(&req).unwrap().into())
}

#[test]
fn resume_four_png_results_and_signed_history() {
    let (old, raw) = png_history();
    let sum = Sha256::digest(&old).into();
    let packet = Packed::resume(raw.clone(), "s".into(), old.len(), sum, false).unwrap();
    assert_eq!(packet.base, Some(sum));
    assert!(packet.bytes.len() < 4096);
    verify(&packet, &old, &raw);
    let mut h = http::HeaderMap::new();
    packet.headers(&mut h);
    assert_eq!(h["available-dictionary"], field(&sum));
    let digest = field(&Sha256::digest(&raw).into());
    assert_eq!(h["x-magpie-body-digest"], digest);
    assert!(packet.next.as_ref().unwrap().anchors.get().is_none());
    let cache = Cache::default();
    h.insert("x-magpie-kept-body", digest);
    packet.confirm(&h, &cache);
    let mut next = raw[..raw.len() - 2].to_vec();
    next.extend_from_slice(
        br#",{"role":"assistant","content":"ok"},{"role":"user","content":"again"}]}"#,
    );
    let next = Bytes::from(next);
    let warm = Packed::pack(next.clone(), "s".into(), cache.clone(), false).unwrap();
    assert!(warm.previous.is_some());
    verify(&warm, &raw, &next);
    assert!(cache.lock().unwrap().0[0].anchors.get().is_none());
    assert!(warm.next.as_ref().unwrap().anchors.get().is_none());

    // Reading an image again must match its earlier occurrence even though
    // those bytes also occur inside the already copied prefix.
    let mut request: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let messages = request["messages"].as_array_mut().unwrap();
    let mut call = messages[1]["content"][1].take();
    let mut result = messages[2]["content"][0].take();
    call["id"] = "read-again".into();
    result["tool_use_id"] = "read-again".into();
    let mut repeated = raw[..raw.len() - 2].to_vec();
    repeated.extend_from_slice(br#",{"role":"assistant","content":["#);
    serde_json::to_writer(&mut repeated, &call).unwrap();
    repeated.extend_from_slice(br#"]},{"role":"user","content":["#);
    serde_json::to_writer(&mut repeated, &result).unwrap();
    repeated.extend_from_slice(b"]}]}");
    let repeated = Bytes::from(repeated);
    let p = Packed::pack(repeated.clone(), "s".into(), cache, false).unwrap();
    assert!(p.bytes.len() < 4096);
    verify(&p, &raw, &repeated);
    let cold = Packed::resume(repeated.clone(), "s".into(), old.len(), sum, false).unwrap();
    assert!(cold.bytes.len() < 4096);
    verify(&cold, &old, &repeated);
}

#[test]
fn resume_rejects_changed_history_and_bad_lengths() {
    let mut old = body(MIN, 93).to_vec();
    old.extend_from_slice(b"]}");
    let sum = Sha256::digest(&old).into();
    let mut raw = old[..MIN].to_vec();
    raw.extend_from_slice(b",{}]}");
    for pos in [0, MIN - 1, MIN] {
        let mut changed = raw.clone();
        changed[pos] ^= 1;
        let p = Packed::resume(changed.clone().into(), "s".into(), old.len(), sum, false).unwrap();
        assert!(p.base.is_none());
        verify(&p, &[], &changed);
        assert_eq!(p.next.unwrap().sum[..], Sha256::digest(&changed)[..]);
    }
    for n in [0, 1, MIN - 1, old.len() - 1, raw.len(), usize::MAX] {
        let p = Packed::resume(raw.clone().into(), "s".into(), n, sum, false).unwrap();
        assert!(p.base.is_none());
        verify(&p, &[], &raw);
    }
}

#[test]
fn pool_keeps_five_large_sessions_under_512_mib() {
    let mut pool = Pool::default();
    let body = Bytes::from(vec![0; MAX]);
    for i in 0..6 {
        pool.keep(
            Dict {
                scope: i.to_string(),
                body: body.clone(),
                sum: [i; 32],
                prefix: Sha256::new(),
                at: Instant::now(),
                anchors: OnceLock::new(),
            },
            None,
        );
    }
    assert_eq!(pool.0.len(), 5);
    assert!(pool.latest("0").is_none());
    assert!(pool.latest("1").is_some());
}

#[test]
fn large_history_uses_zstd_then_dcz() {
    let pool = Cache::default();
    let mut raw = vec![b'x'; 56 * MIB];
    raw.extend_from_slice(b"]}");
    let old = Bytes::from(raw);
    let packet = Packed::pack(old.clone(), "s".into(), pool.clone(), true).unwrap();
    assert_eq!(packet.encoding(), "zstd");
    verify(&packet, &[], &old);
    let mut headers = http::HeaderMap::new();
    let sum = Sha256::digest(&old).into();
    headers.insert("x-magpie-kept-body", field(&sum));
    packet.confirm(&headers, &pool);
    let mut raw = old[..old.len() - 2].to_vec();
    raw.extend_from_slice(b",{}]}");
    let raw = Bytes::from(raw);
    for p in [
        Packed::pack(raw.clone(), "s".into(), pool, true).unwrap(),
        Packed::resume(raw.clone(), "s".into(), old.len(), sum, true).unwrap(),
    ] {
        assert_eq!(p.encoding(), "dcz");
        assert!(p.bytes.len() < 8192);
        verify(&p, &old, &raw);
    }
    assert!(!Packed::eligible(MAX + 1));
}
