# Design and checks

## Permission and privacy checks in 0.9.1

The standard executable includes privacy filtering. Run `python check_privacy.py`
on Windows with `HARNESS_EXE` set to the release executable. It uses a disposable
project and a loopback mock gateway. It verifies the ACP catalogue, primary
project boundary, one-time approvals, explicit full access, child environment,
tool output filtering and upgrade of ambiguous legacy grants. Desktop calls use
an invalid key and never operate the desktop.

The database upgrade is transactional. Both legacy variants stored
`full-access` for different levels, so version 2 converts existing rows to
`workspace-access` once. An explicit full grant saved afterwards survives restarts.

Build with Rust 1.100.1 using `cargo build --locked --release`. The Windows GNU target needs a matching C compiler for bundled SQLite and zstd. For an already provisioned Linux cross-build use `cargo build --locked --target x86_64-pc-windows-gnu --release` with MinGW on PATH. On Windows run `cargo test --release --locked` and `cargo test --release --locked bench::upload -- --ignored --nocapture --test-threads=1`. The test-only allocator counts Rust allocation calls and bytes requested, including reallocations, not internal C allocations, peak RSS or network time.

Use Python 3.12 for the optional integration test. `python check.py` starts an isolated loopback server, sends ACP messages to a real executable, and checks permissions, cancellation, interrupted turns, history, note isolation, checkpoints and dictionary fallback. Override HARNESS_EXE with an absolute executable path. `python check.py --live` is opt-in, needs MAGPIE_BASE_URL and MAGPIE_KEY_FILE and consumes quota on two short answers including synthetic padding. Do not use a production workspace as a test profile. A separate local Rust probe was built against Arco 1.1.15 to check its actual adapter. No Arco dependency is needed to build the plugin.

## Why these choices

Run `python check.py --steering` with the same isolated harness to test follow-ups during
streaming, tool admission, images, local commands, cancellation and history replay.
Arco holds queued messages. A second ACP prompt on the active session joins the turn
before the next model call. The original prompt stays open throughout. If the turn ends
before a follow-up is consumed, only that prompt's response carries the
`arco.dev/unread` flag. The ACP client can then identify the corresponding local echo.
An interrupted text fragment is saved in a separate replay-only table. The test
restarts the process after cancellation both before and after a tool batch. It
checks that the fragment appears exactly once on repeated loads and stays out
of follow-up and checkpoint requests. A separate warning carries
`arco.dev/stopReason` so clients can preserve the interruption on replay.

Run `python check.py --history-edit` to exercise checkpoint and whole-session
forks, stale rollback, file preview and restore, isolated side questions and
switching inference while a request is in flight. It also verifies the
sessionless model-effort catalogue, directory grants, context estimates and
quota reports. File snapshots cover the primary workspace's native edit tools.
A rewind revalidates the files at apply time. Kettu can put back a staged rewind
before the corresponding conversation rollback commits.

Run `python check.py --cache-prefix` to check the model-visible prefix across a tool follow-up, the compression threshold, dictionary miss and restart. A transport dictionary reduces bytes sent. The separate prompt cache is measured from gateway input usage as total cache reads divided by total reads, writes and uncached input. Compare cold starts separately with matched workloads.

Run `python check.py --dcz-resume` for signed PNG tool results, dictionary recovery across restarts, the 24-hour cutoff and explicit rejection versus ambiguous failures. Run `python check_uploads.py` with libzstd (system installation or Git for Windows) for independent decoding, rollback, 529 acknowledgment, encoding negotiation and both image upload modes.

The gateway advertises `X-Magpie-Upload: zstd` on model discovery or a response. Until then full uploads use gzip. Once advertised, the client compresses full bodies once with Zstd level 3. A Zstd 415 disables it. Only a 415 with `X-Magpie-Encoding-Miss: 1` allows one gzip retry. An exact digest acknowledgment on a 529 retains the dictionary for a later request without replaying the failed call.

New large plain RGB(A) PNG prompt attachments are losslessly re-encoded before storage only if this saves at least 5%. File reads, screenshots, metadata-bearing images and animations retain their existing representation. The optional `/v1/magpie/image-cache` endpoint accepts missing 96 KiB chunks. A prepare response advertising `X-Magpie-Image-Batch: 8` enables `batch-v1` with up to eight repetitions of a four-byte big-endian length followed by chunk bytes. The digest covers the entire framed body. Older endpoints use `put-v1`. Only the final verified prepare response can select the image dictionary. Side-channel failure preserves the original model packet.

Run `python check.py --discovery` for an isolated catalogue, quota and cache check. Only an explicit MAGPIE_MODELS override suppresses discovery on a cold start with a configured key.

Run `python check.py --recovery` for interrupted file edits, durable restart and replay, newline preservation and closing a live session. A new tool batch is journaled before dispatch. Each result is persisted separately until the batch is committed. An interrupted batch is context for the next prompt and cannot trigger an automatic retry.

Run `python check_protocols.py` for local Chat Completions and Responses round trips with synthetic SSE, tool calls, endpoint selection and truncated responses. All protocols share the SDK transport and compression cache. Only Messages restores a dictionary from a saved transcript across processes. Chat Completions requests usage and allows up to 500 ms for a final usage chunk. Missing counts leave previously known context usage intact.

Run `python check.py --continuity` with a disposable profile to verify draft recovery after a failed summary, image retention, an oversized tool batch, a gateway dictionary miss and a crash during tool approval. Completed tool pairs are staged incrementally until the final answer is committed. Finish in-flight turns before switching versions. Older builds cannot reconstruct an unfinished multi-batch turn written by this build.

Confirmed strict appends supersede their previous snapshot. Divergent candidates remain eligible within the existing bounds. A rejected dictionary retires its matching saved hint. A 415 pauses dictionary uploads to that gateway for 60 seconds. Successful gzip fallback after an explicit miss can reuse the already computed index.

Run `python check_mcp.py` for session MCP servers over stdio and HTTP: approvals per mode, cancellation, a changed tool list, unavailable servers, hidden credentials and processes that end with the session, the harness or its crash. It also covers separate profiles.

Run `python check.py --permissions` to exercise the ACP mode selector, approvals, workspace boundary, cross-directory file tools, restart and downgrade against a temporary local workspace.

Run `python check.py --file-tools` for glob and regex search, ignore rules, write approvals, protected paths and batch edits. Run `python check.py --powershell` on Windows to exercise command grants, timeout and cancellation.

Run `python check.py --images` for image input, a file-tool image and ACP replay. `check_protocols.py` exercises images over Responses and Chat Completions, and `check_mcp.py` covers an image returned by an MCP server. Computer Use tests validate input sequences and image encoding without operating the user's desktop.

- [Pi sessions](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/sessions.md) and [Pi compaction](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/compaction.md) informed the retained recent turns and checkpoint boundary. Unlike editing a transcript, a checkpoint changes only the request projection. A failed or truncated checkpoint never replaces the old one.
- [Kettu's thread storage](https://github.com/KettuAI/Kettu/blob/v0.1.107/src/agent-host/threads/db.ts) uses indexed SQLite with WAL. We store one file per profile, keep the original successful turns and use a transactional FTS5 projection of visible text only. Trigram indexing improves Chinese substring search. Per-session OS locks exclude concurrent writers, including other plugin processes. A process crash leaves a pending turn that becomes interrupted on reopen. Tool status recorded before a write can remain uncertain after a crash. Never repeat a tool automatically.
- [Gauss](https://github.com/michael-berardi/gauss/blob/main/docs/guide.md) keeps requests small. Local tools are advertised alongside the session's MCP tools. The model runs in response to the user's prompt and stored history is retained.
- [Hermes](https://github.com/NousResearch/hermes-agent/blob/main/tools/memory_tool.py) distinguishes curated notes from session search. Notes here are explicit, bounded and scoped to a canonical working directory. Remembered notes are not permission grants. A different profile or working directory does not inherit them.
- [Magpie](https://github.com/yetone/magpie/blob/v0.1.7042/internal/gateway/remote_dict.go) is the wire reference. The Arco adapter speaks ACP v1 JSON-RPC over stdio and the [Anthropic Rust SDK](https://github.com/anthropics/anthropic-sdk-rust) sends streaming Messages requests over verified TLS. No private IPC dialect is required. The gateway must support gzip for large bodies. Only an explicit DCZ dictionary miss or unsupported encoding leads to a full retry. Transport ambiguity, rate limits and interrupted streams are returned to the caller.
- [FastCDC](https://www.usenix.org/conference/atc16/technical-sessions/presentation/xia) and [zstd](https://github.com/facebook/zstd/blob/dev/doc/zstd_manual.html) informed the matching trade-off. Matching uses content-dependent Gear anchors and full byte checks. We skip rescanning an identical prefix for Gear and SHA-256 when appending to the last dictionary. A common suffix avoids sorting anchors when an edit is small. This uses Magpie-compatible copy frames, not a new format.

## Bounds and measured results

Up to four acknowledged dictionaries per session under a shared 512 MiB estimated retained-data budget per process. Requests from 16 KiB to 96 MiB are eligible. The gateway must accept the same size to confirm larger dictionaries. Above 96 MiB the client sends a full compressed body. In-memory dictionaries and saved Messages hints expire 24 hours after acknowledgment. History stores a length, digest and timestamp for recovery. Rollback removes the disk hint but preserves byte-matched dictionaries in memory. Reopening reconstructs a candidate from the existing transcript only if the digest matches. A model, prompt, tool list or note change can invalidate it. The server can evict dictionaries earlier.

The two encoders were compared in one Windows environment, same release settings and input, one warmup and nine timed calls, each verified by decoding outside the timing loop. The baseline is the first Rust implementation with full anchor and digest calculation, not a benchmark of the upstream Go client. The initial 6 MiB append took 10005 µs median vs 906 µs after the change, both 761 wire bytes and 10 Rust allocations. Middle insertion took 11180 vs 10180 µs, both 763 bytes, 22 vs 10 allocations and 407888 vs 145808 Rust allocation bytes. These are synthetic inputs. The large improvement applies to stable prefixes, not arbitrary edits or end-to-end inference.

The SDK receives one immutable byte buffer. Older turns are appended from SQLite JSON without re-parsing image data. Sending a request and retaining its confirmed body share the same bytes by reference. A tool follow-up may copy the prior buffer once when still referenced. Candidate dictionaries remain alive via Arc during encoding, even if the cache evicts one. No cache lock is held over compression or network I/O. Acknowledgments are checked against the full request digest. Cached bodies are bounded independently of in-flight calls, SQLite and stream buffers.

The Windows ZIP is packaged with the cross-compiled program, its SHA-256 digest and notices. The source archive does not contain keys or user data. Source and app use no background service or Hindsight.
