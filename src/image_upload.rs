//! Optional image upload. Only the final, normal DCZ request may call a model.
use super::*;
use std::collections::HashSet;
use tokio::task::JoinSet;

const CHUNK: usize = 128 << 10;
const HEADER: &str = "x-magpie-images";
struct Parts {
    blocks: Vec<Bytes>,
    list: Vec<u8>,
    ranges: Vec<std::ops::Range<usize>>,
    size: usize,
    sum: [u8; 32],
}

fn extract(raw: &[u8]) -> Option<Parts> {
    // serde_json may preserve insertion order or sort object keys.
    let text = std::str::from_utf8(raw).ok()?;
    let mut blocks = vec![];
    let mut list = vec![];
    let mut ranges = vec![];
    let mut digest = Sha256::new();
    let mut size = 0;
    for object in text.split("\"source\":{").skip(1) {
        let Some((fields, _)) = object.split_once('}') else {
            continue;
        };
        let Some((left, rest)) = fields.split_once("\"data\":\"") else {
            continue;
        };
        let Some((value, right)) = rest.split_once('"') else {
            continue;
        };
        if left.len() + right.len() > 160
            || ![left, right]
                .iter()
                .any(|s| s.contains("\"type\":\"base64\""))
            || ![left, right]
                .iter()
                .any(|s| s.contains("\"media_type\":\"image/"))
        {
            continue;
        }
        let data = value.as_bytes();
        if data.len() < 65536 {
            continue;
        }
        for piece in data.chunks(CHUNK) {
            if blocks.len() >= 512 {
                return None;
            }
            let b = STANDARD.decode(piece).ok()?;
            list.extend_from_slice(&Sha256::digest(&b));
            blocks.push(Bytes::from(b));
        }
        let offset = data.as_ptr() as usize - raw.as_ptr() as usize;
        ranges.push(offset..offset + data.len());
        digest.update(data);
        size += data.len();
    }
    if size < 256 << 10 || ranges.len() > 128 {
        return None;
    }
    Some(Parts {
        sum: digest.finalize().into(),
        blocks,
        list,
        ranges,
        size,
    })
}

// Image offsets are known. Emit exact copy frames without rebuilding two Gear indices.
fn image_delta(raw: &[u8], parts: &Parts) -> io::Result<Vec<u8>> {
    let mut out = Vec::from(MAGIC);
    out.extend_from_slice(&parts.sum);
    let (mut pos, mut distance) = (0, parts.size);
    for range in &parts.ranges {
        if range.start > pos {
            out.extend(zstd::bulk::compress(&raw[pos..range.start], 3)?);
        }
        copy_frame(&mut out, distance, range.len(), parts.size);
        distance -= range.len();
        pos = range.end;
    }
    if pos < raw.len() {
        out.extend(zstd::bulk::compress(&raw[pos..], 3)?);
    }
    Ok(out)
}

pub async fn prepare(
    packet: &mut Packed,
    raw: Bytes,
    http: &reqwest::Client,
    url: String,
    key: (&'static str, HeaderValue),
    session: &str,
) -> Option<()> {
    let parts = tokio::task::spawn_blocking(move || extract(&raw))
        .await
        .ok()??;
    let mut headers = http::HeaderMap::new();
    headers.insert(key.0, key.1);
    headers.insert(
        "x-magpie-dict-session",
        HeaderValue::from_str(session).ok()?,
    );
    headers.insert(
        "user-agent",
        HeaderValue::from_static("magpie/arco-harness"),
    );
    let probe = http
        .post(&url)
        .headers(headers.clone())
        .header(HEADER, "prepare-v1")
        .timeout(Duration::from_secs(12))
        .body(parts.list.clone());
    let mut sent = 0;
    for attempt in 0..=1 {
        let mut res = probe.try_clone()?.send().await.ok()?;
        if res.headers().get(HEADER)? != "v1" {
            return None;
        }
        if res.status() == 204
            && res.headers().get("x-magpie-kept-body") == Some(&field(&parts.sum))
        {
            let next = packet.next.as_ref()?;
            let data = next.body.clone();
            let sum = parts.sum;
            let bytes = tokio::task::spawn_blocking(move || image_delta(&data, &parts))
                .await
                .ok()?
                .ok()?;
            if bytes.len() >= packet.bytes.len() {
                return None;
            }
            if std::env::var_os("MAGPIE_TIMINGS").is_some() {
                eprintln!(
                    "magpie image_upload={} dcz={} original={}",
                    sent,
                    bytes.len(),
                    packet.bytes.len()
                );
            }
            packet.bytes = bytes;
            packet.base = Some(sum);
            packet.previous = Some(field(&sum));
            packet.replaced = None;
            return Some(());
        }
        if res.status() != 200 || attempt != 0 {
            return None;
        }
        let batch = match res.headers().get("x-magpie-image-batch") {
            Some(v) if v == "8" => 8,
            _ => 1,
        };
        let mut missing = Vec::new();
        while let Some(buf) = res.chunk().await.ok()? {
            if missing.len() + buf.len() > parts.blocks.len() {
                return None;
            }
            missing.extend_from_slice(&buf);
        }
        if missing.len() != parts.blocks.len() || missing.iter().any(|&x| x > 1) {
            return None;
        }
        let mut jobs = JoinSet::new();
        let mut unique = HashSet::new();
        let needed: Vec<_> = parts
            .blocks
            .iter()
            .zip(parts.list.chunks_exact(32))
            .zip(missing)
            .filter_map(|((b, sum), absent)| {
                (absent == 1 && unique.insert(sum)).then_some((b, sum))
            })
            .collect();
        let cost: usize = needed.iter().map(|(b, _)| b.len()).sum();
        if packet.previous.is_some() && cost >= packet.bytes.len() {
            return None;
        }
        for group in needed.chunks(batch) {
            if jobs.len() >= 3 {
                jobs.join_next().await?.ok()??;
            }
            let (kind, body, hash) = if let [(b, sum)] = group {
                ("put-v1", (*b).clone(), field((*sum).try_into().ok()?))
            } else {
                let mut buf = Vec::with_capacity(group.iter().map(|(b, _)| b.len() + 4).sum());
                for (b, _) in group {
                    buf.extend_from_slice(&(b.len() as u32).to_be_bytes());
                    buf.extend_from_slice(b);
                }
                let hash = field(&Sha256::digest(&buf).into());
                ("batch-v1", Bytes::from(buf), hash)
            };
            sent += body.len();
            let req = http
                .post(&url)
                .headers(headers.clone())
                .header(HEADER, kind)
                .header("x-magpie-body-digest", hash)
                .timeout(Duration::from_secs(40))
                .body(body);
            jobs.spawn(async move {
                for _ in 0..2 {
                    match req.try_clone()?.send().await {
                        Ok(r) if r.status() == 204 && r.headers().get(HEADER)? == "v1" => {
                            return Some(());
                        }
                        Ok(r) if r.status().is_client_error() && r.status() != 408 => break,
                        _ => {}
                    }
                }
                None
            });
        }
        while let Some(job) = jobs.join_next().await {
            job.ok()??;
        }
    }
    None
}

#[tokio::test]
async fn chunk_restore() {
    let data = {
        let b: Vec<u8> = (0..400000u32).flat_map(|v| v.to_le_bytes()).collect();
        let image = serde_json::json!({"type":"image","source":{"type":"base64","data":STANDARD.encode(b),"media_type":"image/png"}});
        Bytes::from(serde_json::json!({"messages":[image.clone(),image]}).to_string())
    };
    let p = extract(&data).unwrap();
    let encoded = p
        .blocks
        .iter()
        .map(|b| STANDARD.encode(b))
        .collect::<String>();
    assert_eq!(Sha256::digest(encoded.as_bytes())[..], p.sum);
    let d = image_delta(&data, &p).unwrap();
    let mut out = Vec::new();
    use std::io::Read;
    zstd::stream::read::Decoder::with_dictionary(&d[40..], encoded.as_bytes())
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out.len(), data.len());
    assert!(out == data);
    assert!(d.len() < data.len() / 10);
}
