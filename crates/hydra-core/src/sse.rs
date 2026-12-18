//! Zero-copy usage scanning — response side, SSE / non-streaming JSON (pure).
//!
//! Implemented by the SSE lane (T5.9–T5.19) via TDD.
//!
//! ## Contract
//! [`UsageScanner::scan_chunk`] consumes one response chunk and returns a
//! [`ScanResult`]; [`UsageScanner::finalize`] yields the accumulated
//! [`Usage`] (if any).
//!
//! ## Purity / time-injection
//! Pure byte→state computation; no I/O, no time. Each chunk is scanned with
//! `memchr` for `"usage"` (zero-alloc, ~10 GB/s). On a hit, only the usage
//! object(s) in the `data:` payload — or in the non-stream JSON body — are
//! deserialised. Cross-chunk boundaries are handled by a bounded tail buffer
//! (see [`MAX_TAIL_BYTES`] / [`MAX_KEYLESS_TAIL`]). Schema dispatch is driven by
//! [`crate::model::ProviderKind`] (OpenAI / Anthropic / generic).
//! `data: [DONE]` terminates the stream.
//!
//! ## Usage candidates
//! A payload may echo the whole request, so every brace-matched object following
//! a `"usage"` key is offered to the active schema. An object carrying none of
//! the recognised fields is a heterogeneous decoy and is ignored. For
//! OpenAI/Generic, gate 2 rejects a thinner later candidate (a lower count of
//! present non-zero fields than the best accepted candidate); Anthropic stays
//! per-field last-wins because its usage fields are cumulative.

use std::borrow::Cow;

use memchr::{memchr, memmem};
use serde::Deserialize;

use crate::model::{ProviderKind, Usage};

/// Upper bound on the cross-chunk continuation buffer.
///
/// The tail holds at most one incomplete event/usage object. 64 KiB is far
/// above any provider's usage envelope and keeps the common (aligned-chunk)
/// path zero-allocation; a larger echo that does not fit is dropped rather than
/// retained and re-scanned on every read. This is deliberately smaller than the
/// request-body hard cap (32 MiB): a residual band for enormous echoed events
/// is accepted to keep memory/CPU bounded.
const MAX_TAIL_BYTES: usize = 64 * 1024;

/// Continuation window kept when the buffer holds no complete `"usage"` key:
/// a keyword can only straddle the boundary by `key_len - 1 = 6` bytes, so 64
/// leaves ample slack while keeping non-JSON bodies at O(1) memory.
const MAX_KEYLESS_TAIL: usize = 64;

/// The outcome of scanning a single response chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanResult {
    /// No `"usage"` and no terminator seen — the common, zero-cost case.
    Skip,
    /// A usage payload was located and accumulated.
    Found,
    /// The `data: [DONE]` stream terminator was observed; scanning stops.
    Done,
}

/// Pure, incremental usage scanner for SSE / non-streaming JSON responses.
///
/// Holds a bounded tail buffer (continuation across chunk boundaries), the
/// accumulated [`Usage`], the [`ProviderKind`] that drives schema
/// normalisation, and the Anthropic component values used to derive the
/// official total input.
pub struct UsageScanner {
    provider: ProviderKind,
    tail: Vec<u8>,
    usage: Usage,
    seen_any: bool,
    /// Highest plausibility score accepted so far (OpenAI/Generic gate 2).
    /// Monotone across the whole response, so a thinner late decoy cannot steal
    /// or zero-out an accepted value (including across chunks/events).
    best_score: u8,
    /// Anthropic per-field last-wins inputs, kept so `tokens_in` can be the
    /// official total input: uncached input + cache read + cache creation
    /// (audit H8). `Usage` has no separate cache-creation field.
    anthropic_input_tokens: Option<u64>,
    anthropic_cache_read: Option<u64>,
    anthropic_cache_creation: Option<u64>,
}

impl UsageScanner {
    /// Create a scanner bound to a provider's usage schema family.
    pub fn new(provider: ProviderKind) -> Self {
        Self {
            provider,
            tail: Vec::new(),
            usage: Usage::default(),
            seen_any: false,
            best_score: 0,
            anthropic_input_tokens: None,
            anthropic_cache_read: None,
            anthropic_cache_creation: None,
        }
    }

    /// Scan one response chunk.
    ///
    /// Pure byte→state transition. Allocates only when a `data:` line is split
    /// across a chunk boundary (the common newline-terminated path is
    /// zero-allocation). Never panics on malformed input.
    pub fn scan_chunk(&mut self, chunk: &[u8]) -> ScanResult {
        // Combine any pending tail with the new chunk. `Vec::new()` does not
        // allocate, so the common (tail-empty) path stays zero-allocation.
        let combined: Vec<u8> = if self.tail.is_empty() {
            Vec::new()
        } else {
            let mut buf = std::mem::take(&mut self.tail);
            buf.extend_from_slice(chunk);
            buf
        };
        let buf: &[u8] = if combined.is_empty() {
            chunk
        } else {
            &combined
        };

        let has_usage = memmem::find(buf, b"\"usage\"").is_some();
        // M9: only a complete, line-start `data: [DONE]` line terminates. A
        // `[DONE]` in a response string/JSON value is ordinary content.
        let has_done = has_complete_done_line(buf);

        if has_usage {
            // Absorb EVERY usage-bearing payload in the chunk, in forward
            // stream order. Multiple usage objects may coalesce into one TCP
            // chunk (e.g. Anthropic `message_start` + `message_delta` arriving
            // together); parsing only the first would silently drop the rest.
            let absorbed_any = self.absorb_buffer(buf);
            // Buffer any incomplete trailing usage object for cross-chunk
            // reassembly. `buffer_incomplete_tail` leaves already-complete
            // objects alone, so this never double-counts.
            self.buffer_incomplete_tail(buf);
            return if absorbed_any {
                if has_done {
                    ScanResult::Done
                } else {
                    ScanResult::Found
                }
            } else if has_done {
                ScanResult::Done
            } else {
                ScanResult::Skip
            };
        }

        if has_done {
            return ScanResult::Done;
        }

        self.buffer_incomplete_tail(buf);
        ScanResult::Skip
    }

    /// Consume the scanner and return the final accumulated usage, if any was
    /// observed. Fields are the neutral [`Usage`] names (tokens_in /
    /// cache_hit_tokens / tokens_out); there is deliberately no
    /// derived `total_tokens`.
    ///
    /// The residual pointer is flushed through the same `absorb_buffer` helper
    /// used by [`UsageScanner::scan_chunk`] — a defensive (and idempotent)
    /// completion for "the tail still holds parseable bytes and no further
    /// chunk arrives" (fix-plan §3 C10).
    pub fn finalize(mut self) -> Option<Usage> {
        if !self.tail.is_empty() {
            let tail = std::mem::take(&mut self.tail);
            let _ = self.absorb_buffer(&tail);
        }
        if !self.seen_any {
            return None;
        }
        Some(self.usage)
    }

    /// Absorb every usage-bearing payload in `buf`, in forward stream order.
    ///
    /// For SSE-framed responses, iterates ALL `data:` lines that contain a
    /// `"usage"` key and offers each candidate object within the line. For
    /// non-streaming JSON (no `data:` framing), offers the candidates of the
    /// raw buffer. Returns `true` when at least one object was absorbed.
    fn absorb_buffer(&mut self, buf: &[u8]) -> bool {
        let mut absorbed = false;

        // M9: assemble each SSE event's `data:` lines (joined by `\n`, per the
        // SSE spec) and scan the event payload. This handles both repeated
        // `data:` events and pretty-printed JSON split across multiple `data:`
        // lines; only line-start `data:` is treated as framing (a `data:` inside
        // a JSON string is ordinary content).
        for payload in sse_event_payloads(buf) {
            let payload = payload.as_ref();
            if memmem::find(payload, b"\"usage\"").is_some() {
                for candidate in usage_object_candidates(payload) {
                    if self.absorb(candidate) {
                        absorbed = true;
                    }
                }
            }
        }
        if !absorbed {
            // Fallback for non-SSE JSON and for pretty-printed JSON whose raw
            // newlines are not `data:`-prefixed. The brace matcher tolerates the
            // surrounding `data:`/event text because it starts at the object
            // value of the `"usage"` key and tracks only braces/strings.
            for candidate in usage_object_candidates(buf) {
                if self.absorb(candidate) {
                    absorbed = true;
                }
            }
        }
        absorbed
    }

    /// Offer one brace-matched candidate object to the active provider schema.
    /// Returns `true` when the candidate was accepted (fix-plan §3 C4/C5).
    fn absorb(&mut self, json: &[u8]) -> bool {
        match self.provider {
            ProviderKind::OpenAi | ProviderKind::Generic => self.absorb_openai(json),
            ProviderKind::Anthropic => self.absorb_anthropic(json),
        }
    }

    /// OpenAI / Generic normalisation: two plausibility gates + per-field write.
    fn absorb_openai(&mut self, json: &[u8]) -> bool {
        let Ok(u) = serde_json::from_slice::<OpenAiUsageFields>(json) else {
            return false;
        };
        // Gate 1 — is this a usage object at all? A heterogeneous decoy
        // (e.g. an echoed JSON-Schema fragment) carries none of these keys.
        let has_key = u.prompt_tokens.is_some()
            || u.input_tokens.is_some()
            || u.completion_tokens.is_some()
            || u.output_tokens.is_some()
            || u.prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .is_some()
            || u.input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .is_some()
            || u.cached_tokens.is_some()
            || u.cache_read_input_tokens.is_some();
        if !has_key {
            return false;
        }
        let tokens_in = u.prompt_tokens.or(u.input_tokens);
        let tokens_out = u.completion_tokens.or(u.output_tokens);
        let cached = u
            .prompt_tokens_details
            .and_then(|d| d.cached_tokens)
            .or_else(|| u.input_tokens_details.and_then(|d| d.cached_tokens))
            .or(u.cached_tokens)
            .or(u.cache_read_input_tokens);
        // Gate 2 — plausibility score: present AND non-zero values only. A
        // zero-valued decoy cannot raise the bar for the real object, and a
        // thinner later decoy cannot steal an accepted value. The score is
        // monotone across the whole request (including later chunks/events).
        let score = [tokens_in, tokens_out, cached]
            .iter()
            .filter(|v| matches!(v, Some(n) if *n != 0))
            .count() as u8;
        if score < self.best_score {
            return false;
        }
        self.best_score = self.best_score.max(score);
        // Per-field last-wins `Some` (with zero suppression): a later accepted
        // object updates what it carries and leaves omitted/zero fields alone.
        write_field(&mut self.usage.tokens_in, tokens_in);
        write_field(&mut self.usage.tokens_out, tokens_out);
        write_field(&mut self.usage.cache_hit_tokens, cached);
        self.seen_any = true;
        true
    }

    /// Anthropic normalisation: per-field last-wins `Some`, then recompute the
    /// neutral `tokens_in` as the official TOTAL input:
    /// input_tokens (uncached) + cache_read + cache_creation. `cache_hit_tokens`
    /// remains the cache-read subset. Cross-family field fallbacks are accepted
    /// because the schema is chosen by the request path while field names come
    /// from whichever upstream answered.
    fn absorb_anthropic(&mut self, json: &[u8]) -> bool {
        let Ok(u) = serde_json::from_slice::<AnthropicUsageFields>(json) else {
            return false;
        };
        let has_key = u.input_tokens.is_some()
            || u.prompt_tokens.is_some()
            || u.output_tokens.is_some()
            || u.completion_tokens.is_some()
            || u.cache_read_input_tokens.is_some()
            || u.cache_creation_input_tokens.is_some()
            || u.cached_tokens.is_some();
        if !has_key {
            return false;
        }
        if let Some(v) = u.input_tokens.or(u.prompt_tokens) {
            self.anthropic_input_tokens = Some(v);
        }
        if let Some(v) = u.cache_read_input_tokens.or(u.cached_tokens) {
            self.anthropic_cache_read = Some(v);
            self.usage.cache_hit_tokens = Some(v);
        }
        if let Some(v) = u.cache_creation_input_tokens {
            self.anthropic_cache_creation = Some(v);
        }
        if self.anthropic_input_tokens.is_some()
            || self.anthropic_cache_read.is_some()
            || self.anthropic_cache_creation.is_some()
        {
            let total = self
                .anthropic_input_tokens
                .unwrap_or(0)
                .saturating_add(self.anthropic_cache_read.unwrap_or(0))
                .saturating_add(self.anthropic_cache_creation.unwrap_or(0));
            self.usage.tokens_in = Some(total);
        }
        if let Some(v) = u.output_tokens.or(u.completion_tokens) {
            self.usage.tokens_out = Some(v);
        }
        self.seen_any = true;
        true
    }

    /// Carry an incomplete trailing usage object into the next chunk
    /// (fix-plan §3 C1: one bounded rule, `data:` is a start marker only).
    ///
    /// 1. Early return: an empty buffer or a newline-terminated one cannot end
    ///    mid-object.
    /// 2. `k` = **last** `"usage"` key. If its object is complete, stop (the
    ///    object was already absorbed) but still keep the small trailing
    ///    window, so a *new* key split right after it is not lost. Replaying
    ///    that window is idempotent (same bytes, same order, monotone
    ///    retained bytes are absolute, so re-absorbing is idempotent).
    /// 3. Otherwise continue from the nearest `data:` **before** `k` (keeps the
    ///    SSE frame header), else from `k`; with no key at all, from the last
    ///    `data:` or the trailing window.
    fn buffer_incomplete_tail(&mut self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        let last_key = memmem::rfind(buf, b"\"usage\"");
        // M9: decide by whether the LAST usage object is complete, not by a
        // trailing newline. Pretty-printed JSON has newlines inside the object;
        // the old `ends_with("\n")` early return dropped the continuation.
        if let Some(k) = last_key {
            if brace_match_from(buf, k).is_none() {
                // Layered retention: prefer the line-start `data:` before the
                // key when the whole event fits the cap (preserves pretty
                // multi-line SSE framing); when a huge echoed prefix pushed the
                // event over the cap, retain only from the `"usage"` key and
                // re-frame the continuation as SSE data lines. That keeps the
                // small usage object while discarding the >64 KiB echo.
                if let Some(start) = rfind_data_line(buf, k)
                    .filter(|start| buf.len().saturating_sub(*start) <= MAX_TAIL_BYTES)
                {
                    self.push_tail(buf.get(start..).unwrap_or_default());
                } else {
                    let frag = usage_continuation_fragment(buf, k);
                    self.push_tail(&frag);
                }
                return;
            }
        }
        // Nothing incomplete. A newline-terminated buffer cannot split a new
        // key/frame; non-newline buffers keep only the small key-straddle
        // window (replaying it is idempotent).
        if buf.ends_with(b"\n") {
            return;
        }
        let from = buf.len().saturating_sub(MAX_KEYLESS_TAIL);
        self.push_tail(buf.get(from..).unwrap_or_default());
    }

    /// Append a continuation fragment, honouring [`MAX_TAIL_BYTES`].
    ///
    /// `push_tail` is only ever called from `buffer_incomplete_tail`, right
    /// after `scan_chunk` took the previous tail into `buf` — hence the
    /// emptiness invariant and the single bound on the fragment.
    fn push_tail(&mut self, frag: &[u8]) {
        debug_assert!(
            self.tail.is_empty(),
            "push_tail must run after scan_chunk took the tail"
        );
        if self.tail.len() + frag.len() > MAX_TAIL_BYTES {
            self.tail.clear();
            return;
        }
        self.tail.extend_from_slice(frag);
    }
}

/// Find `data:` only at the start of a line (M9): a `data:` inside a JSON string
/// or response text is not SSE framing.
fn rfind_data_line(buf: &[u8], before: usize) -> Option<usize> {
    let mut end = before.min(buf.len());
    while let Some(rel) = memmem::rfind(&buf[..end], b"data:") {
        if rel == 0 || buf[rel - 1] == b'\n' {
            return Some(rel);
        }
        end = rel;
    }
    None
}

/// Re-frame the suffix starting at the last `"usage"` key as synthetic SSE
/// `data:` lines. Used only when the event's original `data:` line is farther
/// back than `MAX_TAIL_BYTES` (a huge echoed prefix); keeping the small usage
/// suffix bounded is what lets the 64 KiB cap survive a >64 KiB event. Non-SSE
/// JSON is still valid JSON inside the synthetic payload, and pretty multi-line
/// SSE has its continuation `data:` prefixes stripped and re-added exactly once.
fn usage_continuation_fragment(buf: &[u8], key_pos: usize) -> Vec<u8> {
    let rest = buf.get(key_pos..).unwrap_or_default();
    // Does the remainder contain SSE-framed continuation lines (every line
    // carrying its own `data:` prefix)? If not, this is raw pretty JSON / a
    // single-line object, so keep it raw and let the non-SSE fallback parse it.
    // Re-framing raw newlines into synthetic `data:` lines would leave those
    // prefixes in the raw fallback buffer and make the continuation invalid JSON.
    let first_end = memchr(b'\n', rest).map_or(rest.len(), |rel| rel + 1);
    let has_framed_tail = rest.get(first_end..).is_some_and(|tail| {
        tail.split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .any(|line| line.strip_prefix(b"data:").is_some())
    });
    if !has_framed_tail {
        return rest.to_vec();
    }
    let mut out = Vec::with_capacity(rest.len() + 16);
    let mut pos = key_pos;
    let mut first = true;
    while pos < buf.len() {
        let line_end = memchr(b'\n', &buf[pos..])
            .map(|r| pos + r)
            .unwrap_or(buf.len());
        let mut line = buf.get(pos..line_end).unwrap_or_default();
        if !first {
            if let Some(rest) = line.strip_prefix(b"data:") {
                line = rest.strip_prefix(b" ").unwrap_or(rest);
            }
        }
        out.extend_from_slice(b"data: ");
        out.extend_from_slice(line);
        if line_end < buf.len() {
            out.push(b'\n');
            pos = line_end + 1;
        } else {
            pos = buf.len();
        }
        first = false;
    }
    out
}

/// True iff `buf` contains a **complete** (newline-terminated) SSE line whose
/// data payload is exactly `[DONE]`. A `[DONE]` substring in response content
/// or a partial `data: [DONE` at a chunk boundary is not a terminator (M9).
fn has_complete_done_line(buf: &[u8]) -> bool {
    let mut pos = 0;
    while pos < buf.len() {
        let Some(rel) = memchr(b'\n', &buf[pos..]) else {
            return false;
        };
        let line_end = pos + rel;
        let line = buf.get(pos..line_end).unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"data:") {
            let payload = rest.strip_prefix(b" ").unwrap_or(rest);
            if payload.trim_ascii() == b"[DONE]" {
                return true;
            }
        }
        pos = line_end + 1;
    }
    false
}

/// Flush one event's data lines into a payload (borrowed when there is a single
/// line, joined owned buffer for multi-line data).
fn flush_sse_event<'a>(lines: &mut Vec<&'a [u8]>, out: &mut Vec<Cow<'a, [u8]>>) {
    if lines.is_empty() {
        return;
    }
    if lines.len() == 1 {
        out.push(Cow::Borrowed(lines[0]));
    } else {
        let cap = lines.iter().map(|l| l.len()).sum::<usize>() + lines.len() - 1;
        let mut joined = Vec::with_capacity(cap);
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                joined.push(b'\n');
            }
            joined.extend_from_slice(line);
        }
        out.push(Cow::Owned(joined));
    }
    lines.clear();
}

/// Assemble SSE event data payloads from line-start `data:` lines. Consecutive
/// data lines in one event are joined with `\n` (SSE spec); blank lines end an
/// event. A trailing event without a blank line is still returned so a complete
/// usage object can be absorbed before the next chunk; replay via the tail is
/// idempotent.
///
/// The common single-line `data:` event is borrowed from `buf` (no copy); only
/// a multi-line event is joined into an owned buffer (M-2). This matters for
/// large echoed Responses events where the tail is capped at 64 KiB.
fn sse_event_payloads(buf: &[u8]) -> Vec<Cow<'_, [u8]>> {
    let mut out: Vec<Cow<'_, [u8]>> = Vec::new();
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let line_end = memchr(b'\n', &buf[pos..])
            .map(|r| pos + r)
            .unwrap_or(buf.len());
        let line = buf.get(pos..line_end).unwrap_or_default();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            flush_sse_event(&mut lines, &mut out);
        } else if let Some(rest) = line.strip_prefix(b"data:") {
            let payload = rest.strip_prefix(b" ").unwrap_or(rest);
            lines.push(payload);
        }
        if line_end == buf.len() {
            break;
        }
        pos = line_end + 1;
    }
    flush_sse_event(&mut lines, &mut out);
    out
}

/// Write one neutral field: a candidate's `Some(0)` never clobbers an existing
/// non-zero value (fix-plan §3 C5), and `None` never writes.
fn write_field(slot: &mut Option<u64>, value: Option<u64>) {
    match value {
        Some(0) if matches!(slot, Some(n) if *n != 0) => {}
        Some(n) => *slot = Some(n),
        None => {}
    }
}

/// Advance `idx` past any ASCII whitespace, clamped to `buf.len()`.
fn skip_ws(buf: &[u8], mut idx: usize) -> usize {
    while idx < buf.len() && buf[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

/// Every brace-matched object following a `"usage"` key, in forward order.
///
/// A payload may echo the request (Responses) and therefore carry several
/// `"usage"` keys; each is a *candidate* and the plausibility gates in
/// [`UsageScanner::absorb`] decide which one is authoritative. Returns borrowed
/// slices — the JSON content is never copied.
///
/// The scan advances **7 bytes past every matched key** (even when the object
/// fails to brace-match), so nested `"usage"` keys are also enumerated and the
/// loop can never stall.
fn usage_object_candidates(buf: &[u8]) -> Vec<&'_ [u8]> {
    const KEY: &[u8] = b"\"usage\"";
    let mut out = Vec::new();
    let mut from = 0;
    while from < buf.len() {
        let Some(rest) = buf.get(from..) else {
            break;
        };
        let Some(rel) = memmem::find(rest, KEY) else {
            break;
        };
        let key_pos = from + rel;
        if let Some(obj) = brace_match_from(buf, key_pos) {
            out.push(obj);
        }
        from = key_pos + KEY.len();
    }
    out
}

/// Brace-match the object value of the `"usage"` key at `key_pos`.
///
/// Handles quoted strings and escapes so braces inside string values are
/// ignored. Returns `None` when the value is absent, is not an object (e.g.
/// `null`) or the object is not yet complete in `buf`.
fn brace_match_from(buf: &[u8], key_pos: usize) -> Option<&[u8]> {
    let after_key = key_pos + b"\"usage\"".len();
    let rest = buf.get(after_key..)?;
    let colon_rel = memchr(b':', rest)?;
    let obj_start = skip_ws(buf, after_key + colon_rel + 1);
    if buf.get(obj_start) != Some(&b'{') {
        return None;
    }

    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = obj_start;
    while i < buf.len() {
        let byte = buf[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'{' {
            depth += 1;
        } else if byte == b'}' && depth > 0 {
            depth -= 1;
            if depth == 0 {
                return buf.get(obj_start..=i);
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Minimal deserialisation shapes (serde ignores unknown fields). Only the
// ~50-byte bare usage object is ever fed to these — never the full response.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct OpenAiUsageFields {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    /// Generic-provider fallback field name.
    input_tokens: Option<u64>,
    /// Generic-provider fallback field name.
    output_tokens: Option<u64>,
    /// OpenAI prompt-cache breakdown (`usage.prompt_tokens_details`).
    /// `#[serde(default)]` so its absence does not fail deserialisation.
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// OpenAI Responses prompt-cache breakdown
    /// (`usage.input_tokens_details.cached_tokens`).
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    /// Generic-provider fallback: a top-level `cached_tokens` (some
    /// OpenAI-compatible gateways surface it outside the details sub-object).
    #[serde(default)]
    cached_tokens: Option<u64>,
    /// The Anthropic spelling, accepted because the schema is chosen by the
    /// request path while field names come from whichever upstream answered.
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

/// OpenAI `usage.prompt_tokens_details` — currently only `cached_tokens` is
/// interesting. Unknown fields are ignored; a missing sub-object is tolerated
/// via the `Option` on the parent.
#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

/// OpenAI Responses `usage.input_tokens_details` — only `cached_tokens` is
/// meaningful for Hydra's neutral usage.
#[derive(Deserialize, Default)]
struct InputTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct AnthropicUsageFields {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    /// Anthropic prompt-cache read hits (mirrors OpenAI `cached_tokens`).
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    /// Anthropic prompt-cache writes (creation). Part of total input tokens but
    /// not a cache hit.
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    /// OpenAI-family fallback names, accepted for the same reason the OpenAI
    /// branch accepts the Anthropic spelling.
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC10③ (white box): the continuation buffer stays bounded even when the
    /// stream never yields a key, and is dropped once an unclosed object blows
    /// past the cap. White box because `tail` is private and C8 forbids
    /// widening the public surface for a test.
    #[test]
    fn tail_bounds_keyless_and_capped() {
        // (1) Keyless junk (no `data:`, no `"usage"`): only the small window
        // is ever retained, whatever the body size.
        let mut scanner = UsageScanner::new(ProviderKind::Generic);
        let block = vec![b'x'; 1024];
        for _ in 0..1024 {
            scanner.scan_chunk(&block);
            assert!(
                scanner.tail.len() <= MAX_KEYLESS_TAIL,
                "keyless tail grew to {}",
                scanner.tail.len()
            );
        }
        assert_eq!(scanner.finalize(), None);

        // (2) A framed object that never closes grows up to the cap, then the
        // cap trips and clears it — never unbounded. The loop bound follows the
        // constant so raising it cannot silently stop exercising the CAP.
        let mut scanner = UsageScanner::new(ProviderKind::Generic);
        scanner.scan_chunk(b"data: {\"usage\":{");
        let digits = vec![b'1'; 8 * 1024];
        let blocks = MAX_TAIL_BYTES / digits.len() + 2;
        let mut tripped = false;
        for _ in 0..blocks {
            scanner.scan_chunk(&digits);
            assert!(
                scanner.tail.len() <= MAX_TAIL_BYTES,
                "tail exceeded the cap: {}",
                scanner.tail.len()
            );
            tripped |= scanner.tail.is_empty();
        }
        assert!(tripped, "the cap must trip and clear the tail");
        assert_eq!(scanner.finalize(), None);
    }
}
