//! Convert at the wire boundary. The ACP transcript remains protocol independent.
use crate::wire::Reply;
use anthropic::streaming::ServerSentEvents;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::collections::BTreeMap;

// Keep the input array last and open, just like Messages. Follow-up calls
// can append only the new tool pair without parsing the entire transcript.
pub fn encode(path: &str, raw: &[u8]) -> Result<Vec<u8>> {
    let responses = path == "/v1/responses";
    let mut src: V = serde_json::from_slice(raw)?;
    let mut req = json!({"model":src["model"].take(),"stream":true});
    let mut messages = Vec::new();
    if responses {
        req["store"] = json!(false);
    } else {
        req["stream_options"] = json!({"include_usage":true});
    }
    if let Some(system) = src["system"].as_str() {
        if responses {
            req["instructions"] = json!(system);
        } else {
            messages.push(json!({"role":"system","content":system}));
        }
    }
    req[if responses {
        "max_output_tokens"
    } else {
        "max_completion_tokens"
    }] = src["max_tokens"].take();
    if let Some(level) = src["output_config"]["effort"].as_str() {
        if responses {
            req["reasoning"] = json!({"effort":level});
        } else {
            req["reasoning_effort"] = json!(level);
        }
    }
    if let Some(tools) = src["tools"].as_array_mut() {
        let tools:Vec<_>=tools.iter_mut().map(|t|{
            let f=json!({"name":t["name"].take(),"description":t["description"].take(),"parameters":t["input_schema"].take()});
            if responses {let mut tool=f;tool["type"]=json!("function");tool["strict"]=json!(false);tool}
            else {json!({"type":"function","function":f})}
        }).collect();
        req["tools"] = V::Array(tools);
    }
    convert(
        responses,
        src["messages"].as_array_mut().context("Missing messages")?,
        &mut messages,
    )?;
    ensure!(!messages.is_empty(), "Empty converted messages");
    let mut buf = serde_json::to_vec(&req)?;
    buf.pop();
    buf.extend_from_slice(if responses {
        b",\"input\":"
    } else {
        b",\"messages\":"
    });
    serde_json::to_writer(&mut buf, &messages)?;
    buf.pop();
    Ok(buf)
}

pub fn tool_tail(path: &str, pair: &[V]) -> Result<Vec<u8>> {
    let mut messages = Vec::new();
    convert(path == "/v1/responses", &mut pair.to_vec(), &mut messages)?;
    let mut out = serde_json::to_vec(&messages)?;
    ensure!(out.len() > 2, "Empty tool batch");
    out[0] = b',';
    out.pop();
    Ok(out)
}

fn image_content(responses: bool, block: &V) -> Result<V> {
    let url = crate::images::data_url(block)?;
    Ok(if responses {
        json!({"type":"input_image","image_url":url,"detail":"auto"})
    } else {
        json!({"type":"image_url","image_url":{"url":url}})
    })
}

fn convert(responses: bool, input: &mut [V], messages: &mut Vec<V>) -> Result<()> {
    for msg in input {
        let role = msg["role"].take();
        if msg["content"].is_string() {
            messages.push(json!({"role":role,"content":msg["content"].take()}));
            continue;
        }
        let mut content = vec![];
        let mut calls = vec![];
        for b in msg["content"].as_array_mut().context("Missing content")? {
            match b["type"].as_str().unwrap_or("") {
                "text" => content.push(json!({"type":if !responses {"text"} else if role=="assistant" {"output_text"} else {"input_text"},"text":b["text"].take()})),
                "image" => content.push(image_content(responses, b)?),
                "tool_use" => {
                    let args=serde_json::to_string(&b["input"])?;
                    calls.push(if responses {json!({"type":"function_call","call_id":b["id"],"name":b["name"],"arguments":args})}
                        else {json!({"type":"function","id":b["id"],"function":{"name":b["name"],"arguments":args}})});
                }
                "tool_result" => {
                    let call = b["tool_use_id"].take();
                    let result = b["content"].take();
                    if responses {
                        let output = if let Some(parts) = result.as_array() {
                            V::Array(parts.iter().map(|part| {
                                if part["type"] == "image" { image_content(true, part) }
                                else { Ok(json!({"type":"input_text","text":part["text"]})) }
                            }).collect::<Result<_>>()?)
                        } else { result };
                        messages.push(json!({"type":"function_call_output","call_id":call,"output":output}));
                    } else {
                        let output = if let Some(parts) = result.as_array() {
                            let mut text = parts.iter().filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join("\n");
                            let mut pictures = parts.iter().filter(|part| part["type"] == "image").peekable();
                            if pictures.peek().is_some() {
                                // Chat tool messages take text. Send their images after the tool batch.
                                text.push_str("\n[Image in the following message]");
                                content.push(json!({"type":"text","text":format!("Image from tool call {call}")}));
                                for image in pictures { content.push(image_content(false, image)?); }
                            }
                            V::from(text)
                        } else { result };
                        messages.push(json!({"role":"tool","tool_call_id":call,"content":output}));
                    }
                }
                "thinking"|"redacted_thinking"=>(),
                _=>bail!("Unsupported content for OpenAI protocol"),
            }
        }
        if responses {
            if !content.is_empty() {
                if role == "assistant" {
                    let text = content
                        .iter()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<String>();
                    messages.push(json!({"role":role,"content":text}));
                } else {
                    messages.push(json!({"role":role,"content":content}));
                }
            }
            messages.extend(calls);
        } else if !content.is_empty() || !calls.is_empty() {
            let mut message = json!({"role":role});
            if !content.is_empty() {
                message["content"] = V::Array(content);
            }
            if !calls.is_empty() {
                message["tool_calls"] = V::Array(calls);
            }
            messages.push(message);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}

pub async fn receive(
    path: &str,
    mut events: ServerSentEvents,
    mut delta: impl FnMut(&str) -> Result<()>,
) -> Result<Reply> {
    let responses = path == "/v1/responses";
    let mut text = String::new();
    let mut calls = BTreeMap::<u64, Call>::new();
    let mut tokens = 0;
    let mut usage = V::Null;
    while let Some(event) = events
        .try_next()
        .await
        .map_err(|_| anyhow::anyhow!("Incomplete OpenAI stream"))?
    {
        let data = event.data().trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            break;
        }
        let e: V = serde_json::from_str(data).context("Invalid OpenAI event")?;
        ensure!(
            e.get("error").is_none_or(V::is_null),
            "Gateway rejected the request"
        );
        if responses {
            match e["type"].as_str().unwrap_or("") {
                "response.output_text.delta" | "response.refusal.delta" => {
                    let part = e["delta"].as_str().context("Invalid text delta")?;
                    delta(part)?;
                    text.push_str(part);
                    continue;
                }
                "response.completed" => {
                    let res = &e["response"];
                    ensure!(res["status"] == "completed", "Incomplete response");
                    tokens = res["usage"]["total_tokens"].as_u64().unwrap_or(0);
                    usage = res["usage"].clone();
                    for (i, item) in res["output"]
                        .as_array()
                        .context("Missing response output")?
                        .iter()
                        .enumerate()
                    {
                        if item["type"] == "function_call" {
                            calls.insert(
                                i as u64,
                                Call {
                                    id: item["call_id"].as_str().unwrap_or("").into(),
                                    name: item["name"].as_str().unwrap_or("").into(),
                                    args: item["arguments"].as_str().unwrap_or("").into(),
                                },
                            );
                        } else if item["type"] == "message" && text.is_empty() {
                            for part in item["content"].as_array().into_iter().flatten() {
                                if let Some(s) = part["text"].as_str() {
                                    delta(s)?;
                                    text.push_str(s);
                                }
                            }
                        }
                    }
                }
                "error" | "response.failed" | "response.incomplete" => {
                    bail!("Gateway did not complete the response")
                }
                _ => continue,
            }
        } else {
            let choice = &e["choices"][0];
            let d = &choice["delta"];
            if let Some(part) = d["content"].as_str() {
                delta(part)?;
                text.push_str(part);
            }
            for c in d["tool_calls"].as_array().into_iter().flatten() {
                let f = calls
                    .entry(c["index"].as_u64().context("Missing tool index")?)
                    .or_default();
                f.id.push_str(c["id"].as_str().unwrap_or(""));
                f.name
                    .push_str(c["function"]["name"].as_str().unwrap_or(""));
                f.args
                    .push_str(c["function"]["arguments"].as_str().unwrap_or(""));
            }
            if let Some(n) = e["usage"]["total_tokens"].as_u64() {
                usage = e["usage"].clone();
                tokens = n;
            }
            match choice["finish_reason"].as_str() {
                None => continue,
                Some("stop") if calls.is_empty() => (),
                Some("tool_calls") if !calls.is_empty() => (),
                _ => bail!("Incomplete or unsupported chat completion"),
            }
            // Usage often follows the final choice in a separate chunk. Its
            // absence must not discard a completed reply or delay tools indefinitely.
            if tokens == 0 {
                let tail = async {
                    while let Ok(Some(event)) = events.try_next().await {
                        let data = event.data().trim();
                        if data.is_empty() {
                            continue;
                        }
                        if data == "[DONE]" {
                            break;
                        }
                        let Ok(mut chunk) = serde_json::from_str::<V>(data) else {
                            break;
                        };
                        if chunk.get("error").is_some_and(|e| !e.is_null()) {
                            break;
                        }
                        if let Some(n) = chunk["usage"]["total_tokens"].as_u64() {
                            usage = chunk["usage"].take();
                            tokens = n;
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), tail).await;
            }
        }
        let mut blocks = vec![];
        if !text.is_empty() {
            blocks.push(json!({"type":"text","text":text}));
        }
        let reason = if calls.is_empty() {
            "end_turn"
        } else {
            "tool_use"
        };
        for c in calls.into_values() {
            let input: V = serde_json::from_str(&c.args)?;
            ensure!(
                !c.id.is_empty() && !c.name.is_empty() && input.is_object(),
                "Invalid tool call"
            );
            blocks.push(json!({"type":"tool_use","id":c.id,"name":c.name,"input":input}));
        }
        return Ok(Reply {
            output_tokens: usage[if responses {
                "output_tokens"
            } else {
                "completion_tokens"
            }]
            .as_u64(),
            usage,
            blocks,
            reason: reason.into(),
            tokens,
            output_speed: None,
        });
    }
    bail!("Gateway stream ended without completion")
}
