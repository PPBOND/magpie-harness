//! One immutable gateway configuration per process. Never retry an accepted prompt.
use crate::delta::{Cache, Packed};
use anthropic::{
    Client,
    streaming::EventStream,
    transport::{Body, HttpClient, TransportError, client_fn},
};
use anyhow::{Context, Result, ensure};
use http::Request;
use serde_json::{Value as V, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub struct Gateway {
    pub endpoint: String,
    pub path: &'static str,
    pub key: String,
    pub(crate) http: reqwest::Client,
    pub(crate) zstd: std::sync::Arc<AtomicBool>,
    unsupported: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}
impl Gateway {
    pub fn new(endpoint: String, key: String) -> Result<Self> {
        let u = url::Url::parse(&endpoint)?;
        let path = match std::env::var("MAGPIE_PROTOCOL")
            .as_deref()
            .unwrap_or("auto")
        {
            "auto" => match u.path().trim_end_matches('/') {
                "/v1/chat/completions" => "/v1/chat/completions",
                "/v1/responses" => "/v1/responses",
                _ => "/v1/messages",
            },
            "anthropic-messages" => "/v1/messages",
            "openai-completions" => "/v1/chat/completions",
            "openai-responses" => "/v1/responses",
            _ => anyhow::bail!("Invalid MAGPIE_PROTOCOL"),
        };
        ensure!(
            u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
                && matches!(
                    u.path().trim_end_matches('/'),
                    "" | "/v1" | "/v1/messages" | "/v1/chat/completions" | "/v1/responses"
                ),
            "Expected a gateway origin or a supported API endpoint without credentials or query"
        );
        ensure!(
            u.scheme() == "https"
                || (u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "[::1]"))),
            "Gateway requires HTTPS"
        );
        let http = reqwest::Client::builder()
            .tls_backend_native()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            endpoint: u.origin().ascii_serialization(),
            path,
            key,
            http,
            zstd: Default::default(),
            unsupported: Default::default(),
        })
    }
    pub fn client(
        &self,
        id: &str,
        cache: Cache,
        store: Option<std::sync::Arc<std::sync::Mutex<crate::store::Store>>>,
    ) -> Result<Client> {
        ensure!(
            !self.key.is_empty(),
            "Set MAGPIE_KEY_FILE or MAGPIE_API_KEY and restart the harness"
        );
        let scope = Uuid::parse_str(id)?.simple().to_string();
        let sid = id.to_owned();
        let messages = self.path == "/v1/messages";
        let unsupported = self.unsupported.clone();
        let zstd = self.zstd.clone();
        let http = self.http.clone();
        let transport = client_fn(move |mut req, options| async move {
            // The gateway attributes usage before decoding the body. The client's
            // identity must not change when a conversation crosses the DCZ threshold.
            let headers = req.headers_mut();
            headers.insert(
                http::header::USER_AGENT,
                http::HeaderValue::from_static("magpie/arco-harness"),
            );
            headers.insert(
                "x-magpie-agent",
                http::HeaderValue::from_static("arco-magpie"),
            );
            let Some(raw) = req.body().as_bytes().filter(|b| b.len() >= 16384).cloned() else {
                let res = HttpClient::send(&http, req, options).await?;
                observe_upload(&zstd, res.status(), res.headers());
                return Ok(res);
            };
            let (parts, _) = req.into_parts();
            let mut retry: Option<Packed> = None;
            loop {
                let started = std::time::Instant::now();
                let (data, dict, id) = (raw.clone(), cache.clone(), scope.clone());
                let fallback = retry.take();
                let first = fallback.is_none();
                let use_zstd = zstd.load(Ordering::Relaxed);
                let disabled = unsupported
                    .lock()
                    .unwrap()
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(60));
                let hint = if messages
                    && !disabled
                    && first
                    && Packed::eligible(data.len())
                    && let Some(db) = &store
                    && { dict.lock().unwrap().latest(&id).is_none() }
                {
                    db.lock()
                        .unwrap()
                        .hint(&sid)
                        .map_err(|_| TransportError::other("could not read upload hint"))?
                } else {
                    None
                };
                let mut packet = tokio::task::spawn_blocking(move || {
                    if disabled {
                        Packed::plain_gzip(&data)
                    } else if let Some(packet) = fallback {
                        packet.fallback(&data)
                    } else if let Some((n, sum)) = hint {
                        Packed::resume(data, id, n, sum, use_zstd)
                    } else {
                        Packed::pack(data, id, dict, use_zstd)
                    }
                })
                .await
                .map_err(|_| TransportError::other("compression task stopped"))?
                .map_err(|_| TransportError::other("compression failed"))?;
                if packet.base.is_none()
                    && let (Some(db), Some((_, sum))) = (&store, hint)
                {
                    db.lock().unwrap().retire_hint(&sid, &sum);
                }
                let encode_us = started.elapsed().as_micros();
                if messages
                    && !disabled
                    && first
                    && packet.bytes.len() >= 256 << 10
                    && Packed::eligible(raw.len())
                    && let Some(key) = ["authorization", "x-api-key"]
                        .into_iter()
                        .find_map(|name| parts.headers.get(name).cloned().map(|v| (name, v)))
                    && let (Some(scheme), Some(host)) =
                        (parts.uri.scheme_str(), parts.uri.authority())
                {
                    crate::delta::image_upload::prepare(
                        &mut packet,
                        raw.clone(),
                        &http,
                        format!("{scheme}://{host}/v1/magpie/image-cache"),
                        key,
                        &scope,
                    )
                    .await;
                }
                let sent = packet.bytes.len();
                let mut upload = Request::from_parts(
                    parts.clone(),
                    Body::from(std::mem::take(&mut packet.bytes)),
                );
                packet.headers(upload.headers_mut());
                let res = HttpClient::send(&http, upload, options.clone()).await?;
                observe_upload(&zstd, res.status(), res.headers());
                if std::env::var_os("MAGPIE_TIMINGS").is_some() {
                    eprintln!(
                        "magpie upload={} raw={} sent={} encode_us={} status={} dictionary_ack={}",
                        packet.encoding(),
                        raw.len(),
                        sent,
                        encode_us,
                        res.status().as_u16(),
                        res.headers().contains_key("x-magpie-kept-body")
                    );
                }
                // A proxy can also return 415 after routing. Only replay a proven decode rejection.
                if packet.encoding() == "zstd"
                    && res.status() == 415
                    && res
                        .headers()
                        .get("x-magpie-encoding-miss")
                        .is_some_and(|v| v == "1")
                {
                    retry = Some(packet);
                    continue;
                }
                if packet.previous.is_some()
                    && ((res.status() == 400
                        && res
                            .headers()
                            .get("x-magpie-dictionary-miss")
                            .is_some_and(|v| v == "1"))
                        || res.status() == 415)
                {
                    cache.lock().unwrap().forget(&scope);
                    if res.status() == 415 {
                        *unsupported.lock().unwrap() = Some(std::time::Instant::now());
                    }
                    if let (Some(db), Some(sum)) = (&store, packet.base) {
                        db.lock().unwrap().retire_hint(&sid, &sum);
                    }
                    retry = Some(packet);
                    continue;
                }
                if res.status().is_success() || res.status() == 529 {
                    packet.confirm(res.headers(), &cache)
                }
                return Ok(res);
            }
        });
        Client::builder()
            .base_url(&self.endpoint)
            .api_key(&self.key)
            .http_client(transport)
            .max_retries(0)
            .read_timeout(Duration::from_secs(600))
            .build()
            .map_err(|_| anyhow::anyhow!("Invalid gateway client configuration"))
    }
}

pub(crate) fn observe_upload(
    enabled: &AtomicBool,
    status: http::StatusCode,
    headers: &http::HeaderMap,
) {
    if status == 415 {
        enabled.store(false, Ordering::Relaxed);
    } else if headers.get("x-magpie-upload").is_some_and(|v| v == "zstd") {
        enabled.store(true, Ordering::Relaxed);
    }
}

pub struct Reply {
    pub blocks: Vec<V>,
    pub reason: String,
    pub tokens: u64,
    pub usage: V,
    pub output_tokens: Option<u64>,
    pub output_speed: Option<V>,
}

pub fn output_speed(tokens: u64, elapsed: Duration, basis: &str) -> Option<V> {
    let micros = u64::try_from(elapsed.as_micros()).ok()?;
    (tokens > 0 && micros > 0)
        .then(|| json!({"tokens":tokens,"elapsedMicros":micros,"basis":basis}))
}
pub async fn stream(
    client: &Client,
    path: &str,
    body: bytes::Bytes,
    mut delta: impl FnMut(&str) -> Result<()>,
) -> Result<Reply> {
    let response: anthropic::ApiResponse<EventStream<V>> = client
        .post(path)
        .body("application/json", body)
        .raw()
        .await
        .map_err(|e| {
            let status = e
                .status()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "transport or TLS failure".into());
            let message = e
                .downcast_ref::<anthropic::error::ApiError>()
                .and_then(|api| api.message())
                .unwrap_or("")
                .to_ascii_lowercase();
            let hint = if message.contains("too long")
                || message.contains("context length")
                || message.contains("context window")
            {
                " Prompt is too long. Try /compact or reduce the input."
            } else if message.contains("thinking") || message.contains("signature") {
                " The gateway rejected a reasoning block."
            } else if message.contains("rate limit") || status.starts_with("429") {
                " The gateway rate limit was reached."
            } else if status.starts_with("529") || status.starts_with("503") {
                " The upstream service is temporarily unavailable."
            } else {
                ""
            };
            anyhow::anyhow!("Magpie {status}.{hint} No automatic resend.")
        })?;
    if path != "/v1/messages" {
        return crate::openai::receive(path, response.into_events(), delta).await;
    }
    let mut events = response
        .parse()
        .await
        .map_err(|_| anyhow::anyhow!("Invalid Messages event stream"))?;
    let mut blocks = Vec::new();
    let mut open = None;
    let mut args = String::new();
    let mut reason = None;
    let mut tokens = 0;
    let mut usage = V::Null;
    let mut started = false;
    let mut output_start = None;
    let mut output_end = None;
    let mut output_tokens = None;
    let mut output_valid = true;
    while let Some(mut e) = events
        .try_next()
        .await
        .map_err(|_| anyhow::anyhow!("Magpie stream failed; incomplete response excluded"))?
    {
        let index = e["index"].as_u64().map(|x| x as usize);
        match e["type"].as_str().unwrap_or_default() {
            "message_start" => {
                ensure!(!started, "Duplicate message start");
                started = true;
                let u = &e["message"]["usage"];
                output_start = u["output_tokens"]
                    .as_u64()
                    .map(|tokens| (tokens, Instant::now()));
                if std::env::var_os("MAGPIE_TIMINGS").is_some() {
                    eprintln!(
                        "magpie cache_read={} cache_write={}",
                        u["cache_read_input_tokens"].as_u64().unwrap_or(0),
                        u["cache_creation_input_tokens"].as_u64().unwrap_or(0)
                    );
                }
                tokens = [
                    "input_tokens",
                    "cache_read_input_tokens",
                    "cache_creation_input_tokens",
                ]
                .iter()
                .map(|k| u[*k].as_u64().unwrap_or(0))
                .sum::<u64>();
                usage = e["message"]["usage"].take();
            }
            "content_block_start" => {
                ensure!(
                    started && open.is_none() && index == Some(blocks.len()),
                    "Unexpected block order"
                );
                let b = e["content_block"].clone();
                ensure!(
                    matches!(
                        b["type"].as_str(),
                        Some("text" | "tool_use" | "thinking" | "redacted_thinking")
                    ),
                    "Unsupported model output"
                );
                if let Some(txt) = b["text"].as_str() {
                    delta(txt)?
                }
                args.clear();
                open = Some(b);
            }
            "content_block_delta" => {
                ensure!(index == Some(blocks.len()), "Unexpected delta index");
                let b = open.as_mut().context("No open block")?;
                let d = &e["delta"];
                match d["type"].as_str().unwrap_or_default() {
                    "text_delta" | "thinking_delta" | "signature_delta" => {
                        let key = match d["type"].as_str() {
                            Some("text_delta") => "text",
                            Some("signature_delta") => "signature",
                            _ => "thinking",
                        };
                        let s = d[key].as_str().context("Bad delta")?;
                        if key == "text" {
                            delta(s)?
                        }
                        if b[key].is_null() {
                            b[key] = V::String(String::new())
                        }
                        if let V::String(current) = &mut b[key] {
                            current.push_str(s)
                        }
                    }
                    "input_json_delta" => {
                        args.push_str(d["partial_json"].as_str().context("Bad tool arguments")?)
                    }
                    "citations_delta" => {}
                    _ => anyhow::bail!("Unknown response delta"),
                }
            }
            "content_block_stop" => {
                ensure!(index == Some(blocks.len()), "Unexpected block stop");
                let mut b = open.take().context("Missing block")?;
                if b["type"] == "tool_use" {
                    if !args.is_empty() {
                        b["input"] = serde_json::from_str(&args)?
                    }
                    ensure!(
                        b["input"].is_object() && b["id"].is_string() && b["name"].is_string(),
                        "Incomplete tool request"
                    );
                }
                blocks.push(b)
            }
            "message_delta" => {
                if let Some(v) = e["delta"]["stop_reason"].as_str() {
                    reason = Some(v.to_string())
                }
                if let Some(n) = e["usage"]["output_tokens"].as_u64() {
                    if started {
                        if let Some(previous) =
                            output_tokens.or(output_start.map(|(tokens, _)| tokens))
                        {
                            if n < previous {
                                output_valid = false;
                            } else if n > previous {
                                output_end = Some((n, Instant::now()));
                            }
                        }
                        output_tokens = Some(n);
                    }
                    tokens = tokens.saturating_add(n);
                    usage["output_tokens"] = V::from(n);
                }
            }
            "message_stop" => {
                blocks.retain(|b| {
                    b["type"] != "text" || b["text"].as_str().is_some_and(|v| !v.trim().is_empty())
                });
                ensure!(
                    started && open.is_none() && !blocks.is_empty(),
                    "Incomplete response"
                );
                return Ok(Reply {
                    usage,
                    blocks,
                    reason: reason.context("Missing stop reason")?,
                    tokens,
                    output_tokens: output_tokens.filter(|_| output_valid),
                    output_speed: output_start
                        .filter(|_| output_valid)
                        .zip(output_end)
                        .and_then(|((initial, started_at), (last, ended_at))| {
                            output_speed(last - initial, ended_at - started_at, "counterWindow")
                        }),
                });
            }
            "error" => anyhow::bail!("Magpie rejected the stream"),
            _ => {}
        }
    }
    anyhow::bail!("Stream ended before message_stop")
}
