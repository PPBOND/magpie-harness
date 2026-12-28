//! RFC 9842 request dictionaries. Match selection and copy frames adapted from
//! yetone/magpie internal/gateway/remote_dict.go (MIT, see THIRD-PARTY.txt).
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::HeaderValue;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    time::{Duration, Instant},
};

const SPAN: usize = 48;
const MIB: usize = 1 << 20;
const MIN: usize = 16 << 10;
const MAX: usize = 48 * MIB;
const BUDGET: usize = 128 * MIB;
const MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0, 0, 0];
type Anchors = HashMap<u64, u32>;
pub struct Dict {
    scope: String,
    body: Bytes,
    sum: [u8; 32],
    prefix: Sha256,
    at: Instant,
    anchors: Anchors,
}
#[derive(Default)]
pub struct Pool(VecDeque<std::sync::Arc<Dict>>);
impl Pool {
    pub fn latest(&self, scope: &str) -> Option<(usize, [u8; 32], Instant)> {
        self.0
            .iter()
            .find(|d| d.scope == scope && d.at.elapsed() < Duration::from_secs(3600))
            .map(|d| (d.body.len(), d.sum, d.at))
    }
    pub fn forget(&mut self, key: &str) {
        self.0.retain(|d| d.scope != key)
    }
    pub fn expire(&mut self) {
        self.0
            .retain(|d| d.at.elapsed() < Duration::from_secs(3600))
    }
    fn keep(&mut self, d: Dict, superseded: Option<[u8; 32]>) {
        self.expire();
        let mut old = 0;
        self.0.retain(|e| {
            if e.scope != d.scope {
                return true;
            }
            if e.sum == d.sum || Some(e.sum) == superseded {
                return false;
            }
            old += 1;
            old < 4
        });
        self.0.push_front(std::sync::Arc::new(d));
        let mut size = 0;
        self.0.retain(|e| {
            size += e.body.len() + e.anchors.capacity() * 24;
            size <= BUDGET
        });
    }
}
pub type Cache = std::sync::Arc<std::sync::Mutex<Pool>>;

fn confirmation_time(now: Instant, age: u64) -> Option<Instant> {
    now.checked_sub(Duration::from_secs(age))
}

// A confirmed earlier request is a prefix of this transcript plus the JSON terminator.
// A new model, changed notes or a new checkpoint invalidate this shortcut by digest.
pub fn recover(cache: &Cache, scope: &str, history: &[u8], hint: (usize, Vec<u8>, u64)) -> bool {
    let (n, sum, age) = hint;
    if !(MIN..=MAX).contains(&n) || n - 2 > history.len() || age >= 3600 {
        return false;
    }
    // A persisted hint can predate the current boot's monotonic clock.
    let Some(confirmed) = confirmation_time(Instant::now(), age) else {
        return false;
    };
    let mut data = Vec::with_capacity(n);
    data.extend_from_slice(&history[..n - 2]);
    data.extend_from_slice(b"]}");
    let mut d = Dict::build(scope.into(), data.into(), None);
    if d.sum.as_slice() != sum {
        return false;
    }
    d.at = confirmed;
    cache.lock().unwrap().keep(d, None);
    true
}
#[cfg(test)]
#[path = "delta_tests.rs"]
mod tests;
fn field(sum: &[u8; 32]) -> HeaderValue {
    HeaderValue::from_str(&format!(":{}:", STANDARD.encode(sum))).expect("base64 digest")
}
const GEAR: [u64; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut x = (i as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        table[i] = x ^ (x >> 31);
        i += 1;
    }
    table
};
fn split(len: usize) -> usize {
    len.saturating_sub(4096) / 64 * 64
}
impl Dict {
    fn build(scope: String, body: Bytes, old: Option<&Dict>) -> Self {
        // Caller has compared the prefix byte for byte.
        let cut = split(body.len());
        let (start, mut prefix, mut a) = if let Some(d) = old {
            let start = split(d.body.len());
            let mut index = d.anchors.clone();
            index.retain(|_, i| (*i as usize) + SPAN <= start);
            (start, d.prefix.clone(), index)
        } else {
            (
                0,
                Sha256::new(),
                HashMap::with_capacity((body.len() / 960).min(65536)),
            )
        };
        prefix.update(&body[start..cut]);
        let sum = prefix.clone().chain_update(&body[cut..]).finalize().into();
        // A 64-bit Gear hash depends only on the previous 64 bytes.
        let resume = start.saturating_sub(SPAN - 1);
        let begin = resume.saturating_sub(64);
        let mut h = 0u64;
        for (off, &v) in body[begin..].iter().enumerate() {
            let i = begin + off;
            h = (h << 1).wrapping_add(GEAR[v as usize]);
            if h & 1023 == 0 && i >= resume && i + SPAN <= body.len() {
                if a.len() >= 65536 {
                    break;
                }
                a.entry(h).or_insert(i as u32);
            }
        }
        Self {
            scope,
            body,
            sum,
            prefix,
            at: Instant::now(),
            anchors: a,
        }
    }
}
fn same(a: &[u8], b: &[u8]) -> usize {
    let mut i = 0;
    let n = a.len().min(b.len());
    while i + 1024 <= n && a[i..i + 1024] == b[i..i + 1024] {
        i += 1024
    }
    while i < n && a[i] == b[i] {
        i += 1
    }
    i
}
// A run is at least 1024 bytes. Balance the last two blocks so neither is shorter.
fn copy_frame(out: &mut Vec<u8>, dist: usize, mut n: usize, dict_len: usize) {
    let window = (8 * MIB).max(dict_len + dict_len / 4).next_power_of_two();
    out.extend_from_slice(&[
        0x28,
        0xb5,
        0x2f,
        0xfd,
        0,
        ((window.ilog2() - 10) << 3) as u8,
    ]);
    let off = (dist + 3) as u64;
    let ob = off.ilog2();
    while n > 0 {
        let mut count = n.min(128 << 10);
        if n > count && n - count < 1024 {
            count -= 1024
        }
        n -= count;
        let mb = (count - 3).ilog2();
        let bits = (count - 3 - (1 << mb)) as u64 | ((off - (1 << ob)) << mb) | (1u64 << (mb + ob));
        let nb = (ob + mb + 1).div_ceil(8) as usize;
        let hdr = (((6 + nb) as u32) << 3) | 4 | u32::from(n == 0);
        out.extend_from_slice(&hdr.to_le_bytes()[..3]);
        out.extend_from_slice(&[0, 1, 0x54, 0, ob as u8, (36 + mb) as u8]);
        out.extend_from_slice(&bits.to_le_bytes()[..nb]);
    }
}
fn delta(next: &Dict, base: &Dict, shared: usize) -> io::Result<Vec<u8>> {
    let b = &next.body;
    let d = &base.body;
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&base.sum);
    let mut pos = shared;
    if pos >= 1024 {
        copy_frame(&mut out, d.len(), pos, d.len())
    } else {
        pos = 0
    }
    if pos == b.len() {
        return Ok(out);
    }
    let mut suffix = 0;
    let limit = b.len().min(d.len()) - pos;
    while suffix + 1024 <= limit
        && b[b.len() - suffix - 1024..b.len() - suffix]
            == d[d.len() - suffix - 1024..d.len() - suffix]
    {
        suffix += 1024
    }
    while suffix < limit && b[b.len() - suffix - 1] == d[d.len() - suffix - 1] {
        suffix += 1
    }
    if suffix < 1024 {
        suffix = 0
    }
    let end_of_middle = b.len() - suffix;
    let small = end_of_middle - pos < 8192;
    let mut matches: Vec<_> = if small {
        Vec::new()
    } else {
        next.anchors
            .iter()
            .filter_map(|(key, &i)| {
                (i as usize >= pos && (i as usize) + SPAN <= end_of_middle)
                    .then(|| base.anchors.get(key).map(|&j| (i as usize, j as usize)))
                    .flatten()
            })
            .collect()
    };
    matches.sort_unstable();
    let mut runs = 0;
    let mut encoder = None;
    let mut gap = |out: &mut Vec<u8>, s: &[u8]| -> io::Result<()> {
        if s.is_empty() {
            return Ok(());
        }
        if encoder.is_none() {
            encoder = Some(zstd::bulk::Compressor::with_dictionary(
                3,
                &d[d.len().saturating_sub(if small { 16384 } else { MIB })..],
            )?)
        }
        out.extend(encoder.as_mut().unwrap().compress(s)?);
        Ok(())
    };
    for (mut i, mut j) in matches {
        if i < pos || b[i..i + SPAN] != d[j..j + SPAN] {
            continue;
        }
        let end = i + SPAN + same(&b[i + SPAN..end_of_middle], &d[j + SPAN..]);
        while i > pos && j > 0 && b[i - 1] == d[j - 1] {
            i -= 1;
            j -= 1
        }
        if end - i < 1024 {
            continue;
        }
        gap(&mut out, &b[pos..i])?;
        copy_frame(&mut out, d.len() - j, end - i, d.len());
        pos = end;
        runs += 1;
        if runs == 256 {
            break;
        }
    }
    gap(&mut out, &b[pos..end_of_middle])?;
    if suffix > 0 {
        copy_frame(&mut out, suffix, suffix, d.len())
    }
    Ok(out)
}

pub struct Packed {
    pub bytes: Vec<u8>,
    pub previous: Option<HeaderValue>,
    next: Option<Dict>,
    replaced: Option<[u8; 32]>,
    pub base: Option<[u8; 32]>,
}
impl Packed {
    pub fn pack(raw: Bytes, scope: String, cache: Cache, full: bool) -> io::Result<Self> {
        let mut next = None;
        if (MIN..=MAX).contains(&raw.len()) {
            let candidates: Vec<_> = if full {
                Vec::new()
            } else {
                let mut pool = cache.lock().unwrap();
                pool.expire();
                pool.0
                    .iter()
                    .filter(|v| v.scope == scope)
                    .cloned()
                    .collect()
            };
            let head = candidates.first();
            let common = head.map_or(0, |d| same(&raw, &d.body));
            let reusable =
                head.filter(|d| raw.len() >= d.body.len() && common >= split(d.body.len()));
            let cur = Dict::build(scope, raw.clone(), reusable.map(|d| d.as_ref()));
            if !full {
                // A restored branch can exactly match a non-head entry even
                // when the head is a short prefix. Reuse the computed digest.
                let best = candidates
                    .iter()
                    .find(|d| d.body.len() == raw.len() && d.sum == cur.sum)
                    .or(reusable)
                    .or_else(|| {
                        candidates
                            .iter()
                            .rev()
                            .filter_map(|d| {
                                let score = cur
                                    .anchors
                                    .keys()
                                    .filter(|k| d.anchors.contains_key(*k))
                                    .count();
                                (score >= 4 || d.body.get(..1024) == raw.get(..1024))
                                    .then_some((score, d))
                            })
                            .max_by_key(|v| v.0)
                            .map(|v| v.1)
                    });
                if let Some(base) = best {
                    let equal = if head.is_some_and(|h| std::sync::Arc::ptr_eq(h, base)) {
                        common
                    } else {
                        same(&raw, &base.body)
                    };
                    let bytes = delta(&cur, base, equal)?;
                    if bytes.len() < raw.len() {
                        return Ok(Self {
                            bytes,
                            previous: Some(field(&base.sum)),
                            base: Some(base.sum),
                            replaced: (raw.len() > base.body.len()
                                && base.body.ends_with(b"]}")
                                && equal >= base.body.len() - 2
                                && raw[base.body.len() - 2] == b',')
                                .then_some(base.sum),
                            next: Some(cur),
                        });
                    }
                }
            }
            next = Some(cur)
        }
        Self::gzip(&raw, next)
    }
    fn gzip(raw: &[u8], next: Option<Dict>) -> io::Result<Self> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(raw)?;
        Ok(Self {
            bytes: gz.finish()?,
            previous: None,
            base: None,
            replaced: None,
            next,
        })
    }
    pub fn fallback(self, raw: &[u8]) -> io::Result<Self> {
        Self::gzip(raw, self.next)
    }
    pub fn plain_gzip(raw: &[u8]) -> io::Result<Self> {
        Self::gzip(raw, None)
    }
    pub fn headers(&self, h: &mut http::HeaderMap) {
        h.remove("content-length");
        h.insert(
            "content-encoding",
            HeaderValue::from_static(if self.previous.is_some() {
                "dcz"
            } else {
                "gzip"
            }),
        );
        if let Some(d) = &self.next {
            h.insert("x-magpie-keep-body", HeaderValue::from_static("dcz"));
            h.insert(
                "x-magpie-dict-session",
                HeaderValue::from_str(&d.scope).unwrap(),
            );
            if let Some(old) = &self.previous {
                h.insert("available-dictionary", old.clone());
                h.insert("x-magpie-body-digest", field(&d.sum));
            }
        }
    }
    pub fn confirm(self, h: &http::HeaderMap, cache: &Cache) {
        if let Some(mut d) = self.next
            && h.get("x-magpie-kept-body") == Some(&field(&d.sum))
        {
            d.at = Instant::now();
            cache.lock().unwrap().keep(d, self.replaced)
        }
    }
}
