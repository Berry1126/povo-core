//! Povo AI (`aistore-api.circles.life/v1/povo/aistore`) protocol client and
//! streaming parser, integrated into [`PovoClient`].

use std::io::Read;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::client::{random_request_id, PovoClient, State};
use crate::error::PovoError;
use crate::jwt;

pub const POVO_AI_DEFAULT_BASE_URL: &str = "https://aistore-api.circles.life/v1/povo/aistore";
pub const POVO_AI_DEFAULT_ORIGIN: &str = "https://aistore.circles.life";
pub const POVO_AI_DEFAULT_REFERER: &str = "https://aistore.circles.life/ai-chatbox?tenant=povo";
const POVO_AI_WEB_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Mobile Safari/537.36";

#[derive(Debug, Clone, uniffi::Record)]
pub struct PovoAiChatRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub context_id: Option<String>,
    pub feature_id: Option<String>,
    pub search_web: bool,
    pub deep_research: bool,
    pub conversation_type: Option<String>,
    pub request_type: Option<String>,
    /// When `true`, send `"files": [], "file_name": []` so the backend runs
    /// ephemerally without saving the turn to `history-preview`. When `false`,
    /// omit those fields (matching `main.da6a0117.js`) so the backend issues
    /// `context_id` / `message_id` and persists conversation history.
    pub ephemeral: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PovoAiChunk {
    pub delta: String,
    pub text: String,
    pub done: bool,
    pub context_id: Option<String>,
    pub message_id: Option<String>,
    pub status_code: Option<i32>,
    pub status_message: Option<String>,
    pub image_url: Option<String>,
    pub deep_research_in_progress: bool,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PovoAiCompletion {
    pub text: String,
    pub context_id: Option<String>,
    pub message_id: Option<String>,
    pub status_code: Option<i32>,
    pub status_message: Option<String>,
    pub image_url: Option<String>,
    pub request_id: String,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

#[derive(Clone)]
struct AiSnapshot {
    agent: ureq::Agent,
    base_url: String,
    origin: String,
    referer: String,
    language: String,
    app_version: String,
    auth_token: Option<String>,
    refresh_token: Option<String>,
    session_cookie: Option<String>,
    refresh_cookie: Option<String>,
    meta_cookie: Option<String>,
    auto_refresh: bool,
}

struct RecoveredStream {
    content: String,
    context_id: Option<String>,
    message_id: Option<String>,
    image_url: Option<String>,
}

pub enum AiBody<'a> {
    None,
    Json(Value),
    Multipart {
        boundary: String,
        bytes: Vec<u8>,
        _marker: std::marker::PhantomData<&'a ()>,
    },
}

fn format_user_time_jst() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let jst = (secs + 9 * 3600) % 86400;
    let hour24 = (jst / 3600) as u32;
    let minute = ((jst % 3600) / 60) as u32;
    let second = (jst % 60) as u32;
    let (ampm, hour12) = match hour24 {
        0 => ("AM", 12),
        1..=11 => ("AM", hour24),
        12 => ("PM", 12),
        _ => ("PM", hour24 - 12),
    };
    format!("{hour12:02}:{minute:02}:{second:02} {ampm} Asia/Tokyo")
}

fn sanitize_json_fragment(fragment: &str) -> String {
    let mut out = String::with_capacity(fragment.len());
    let mut prev = '\0';
    for ch in fragment.chars() {
        if ch == '\n' && prev != '\\' {
            out.push_str("\\n");
            prev = ch;
            continue;
        }
        if !ch.is_control() {
            out.push(ch);
        }
        prev = ch;
    }
    out
}

/// Extract balanced top-level JSON objects from a streaming text buffer.
/// Returns `(parsed_objects, consumed_byte_offset, has_open_object)`.
pub fn extract_json_objects(buf: &str) -> (Vec<Value>, usize, bool) {
    let mut objs = Vec::new();
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut start: Option<usize> = None;
    let mut consumed: usize = 0;

    for (idx, ch) in buf.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start {
                        let frag = &buf[s..idx + ch.len_utf8()];
                        let sanitized = sanitize_json_fragment(frag);
                        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&sanitized) {
                            objs.push(Value::Object(map));
                            consumed = idx + ch.len_utf8();
                        }
                        start = None;
                    }
                }
            }
            _ => {}
        }
    }

    (objs, consumed, depth > 0)
}

/// Incremental parser ported from `aistore.circles.life`'s `eq` stream parser.
#[derive(Default)]
pub struct AiStreamParser {
    buf: String,
    pub text: String,
    pub context_id: Option<String>,
    pub message_id: Option<String>,
    pub status_code: Option<i32>,
    pub status_message: Option<String>,
    pub image_url: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub error_code: Option<i32>,
    pub error_message: Option<String>,
    pub completed: bool,
}

impl AiStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn merge_content(&mut self, content: &str, replace_previous: bool, has_meta: bool) -> String {
        if content.is_empty() {
            return String::new();
        }
        if replace_previous {
            if !self.text.is_empty() && content.starts_with(&self.text) {
                let delta = content[self.text.len()..].to_string();
                self.text = content.to_string();
                return delta;
            }
            self.text = content.to_string();
            return content.to_string();
        }
        if has_meta && !self.text.is_empty() && content.starts_with(&self.text) {
            let delta = content[self.text.len()..].to_string();
            self.text = content.to_string();
            return delta;
        }
        self.text.push_str(content);
        content.to_string()
    }

    fn make_chunk(&self, delta: String, done: bool, deep_research_in_progress: bool) -> PovoAiChunk {
        PovoAiChunk {
            delta,
            text: self.text.clone(),
            done,
            context_id: self.context_id.clone(),
            message_id: self.message_id.clone(),
            status_code: self.status_code,
            status_message: self.status_message.clone(),
            image_url: self.image_url.clone(),
            deep_research_in_progress,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
        }
    }

    fn capture_usage(&mut self, data: &serde_json::Map<String, Value>) {
        if let Some(arr) = data.get("usage_breakdown").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(obj) = item.as_object() else { continue };
                let is_completion = obj
                    .get("call_type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s == "completion");
                if !is_completion {
                    continue;
                }
                let inp = obj.get("input_token").and_then(|v| v.as_i64());
                let outp = obj.get("output_token").and_then(|v| v.as_i64());
                let tot = obj.get("total_token").and_then(|v| v.as_i64());
                if tot.unwrap_or(0) > 0 || inp.unwrap_or(0) > 0 || outp.unwrap_or(0) > 0 {
                    self.prompt_tokens = inp;
                    self.completion_tokens = outp;
                    self.total_tokens = tot.or_else(|| Some(inp.unwrap_or(0) + outp.unwrap_or(0)));
                    return;
                }
            }
        }
        if let Some(tok) = data.get("token_uses").and_then(|v| v.as_object()) {
            let inp = tok.get("input_token").and_then(|v| v.as_i64());
            let outp = tok.get("output_token").and_then(|v| v.as_i64());
            let tot = tok.get("total_token").and_then(|v| v.as_i64());
            if tot.unwrap_or(0) > 0 || inp.unwrap_or(0) > 0 || outp.unwrap_or(0) > 0 {
                self.prompt_tokens = inp;
                self.completion_tokens = outp;
                self.total_tokens = tot.or_else(|| Some(inp.unwrap_or(0) + outp.unwrap_or(0)));
            }
        }
    }

    fn capture_error(
        &mut self,
        obj: &Value,
        data: Option<&serde_json::Map<String, Value>>,
    ) {
        let err_obj = obj
            .get("error")
            .and_then(|v| v.as_object())
            .or_else(|| data.and_then(|d| d.get("error")).and_then(|v| v.as_object()));
        if let Some(eo) = err_obj {
            if let Some(c) = eo
                .get("code")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
            {
                self.error_code = Some(c);
            }
            if let Some(m) = eo.get("message").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                self.error_message = Some(m.to_string());
            }
        } else if let Some(s) = obj
            .get("error")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            self.error_message = Some(s.to_string());
        }
        if self.status_code.unwrap_or(200) >= 400 && self.error_code.is_none() {
            self.error_code = self.status_code;
        }
    }

    pub fn feed(&mut self, piece: &str) -> Vec<PovoAiChunk> {
        if piece.is_empty() {
            return Vec::new();
        }
        let mut deep_marker = false;
        let cleaned;
        let chunk_str = if piece.contains("data: deep_research_in_progress") {
            deep_marker = true;
            cleaned = piece.replace("data: deep_research_in_progress", "");
            cleaned.as_str()
        } else {
            piece
        };

        self.buf.push_str(chunk_str);
        if deep_marker && chunk_str.trim().is_empty() {
            return vec![self.make_chunk(String::new(), false, true)];
        }

        let (objs, consumed, pending) = extract_json_objects(&self.buf);
        if !objs.is_empty() {
            self.buf.drain(..consumed);
            let mut out = Vec::with_capacity(objs.len());
            for obj in objs {
                let data = obj.get("data").and_then(|v| v.as_object());
                let resp = data
                    .and_then(|d| d.get("response"))
                    .and_then(|v| v.as_object());
                let status = data
                    .and_then(|d| d.get("status"))
                    .and_then(|v| v.as_object());

                let ctx = resp
                    .and_then(|r| r.get("context_id"))
                    .or_else(|| data.and_then(|d| d.get("context_id")))
                    .or_else(|| obj.get("context_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(c) = ctx {
                    self.context_id = Some(c.to_string());
                }

                let msg_id = resp
                    .and_then(|r| r.get("message_id"))
                    .or_else(|| data.and_then(|d| d.get("message_id")))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(m) = msg_id {
                    self.message_id = Some(m.to_string());
                }

                let img = resp
                    .and_then(|r| {
                        r.get("image_url")
                            .or_else(|| r.get("llm__gen_url"))
                            .or_else(|| r.get("image_lib_url"))
                    })
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(u) = img {
                    self.image_url = Some(u.to_string());
                }

                if let Some(s_msg) = status.and_then(|s| s.get("message")).and_then(|v| v.as_str())
                {
                    self.status_message = Some(s_msg.to_string());
                }
                if let Some(s_code) = status
                    .and_then(|s| s.get("code"))
                    .and_then(|v| v.as_i64())
                    .and_then(|v| i32::try_from(v).ok())
                {
                    self.status_code = Some(s_code);
                }

                if let Some(d) = data {
                    self.capture_usage(d);
                }
                self.capture_error(&obj, data);

                let s_low = self
                    .status_message
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let is_completed = s_low.starts_with("request completed") || s_low == "success";
                if is_completed {
                    self.completed = true;
                }
                let has_meta = ctx.is_some() || msg_id.is_some() || is_completed;

                let content = data
                    .and_then(|d| d.get("content"))
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        resp.and_then(|r| r.get("content"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("");
                let replace_prev = data
                    .and_then(|d| d.get("replace_previous"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let delta = self.merge_content(content, replace_prev, has_meta);
                out.push(self.make_chunk(delta, is_completed, deep_marker));
            }
            return out;
        }

        let trimmed = self.buf.trim_start();
        if pending || trimmed.starts_with('{') {
            if deep_marker {
                return vec![self.make_chunk(String::new(), false, true)];
            }
            return Vec::new();
        }

        let text_piece = std::mem::take(&mut self.buf);
        if text_piece.is_empty() {
            return Vec::new();
        }
        self.text.push_str(&text_piece);
        vec![self.make_chunk(text_piece, false, deep_marker)]
    }

    pub fn finalize(mut self, request_id: String) -> PovoAiCompletion {
        if !self.buf.trim().is_empty() && !self.buf.trim_start().starts_with('{') {
            self.text.push_str(&self.buf);
        }
        PovoAiCompletion {
            text: self.text,
            context_id: self.context_id,
            message_id: self.message_id,
            status_code: self.status_code,
            status_message: self.status_message,
            image_url: self.image_url,
            request_id,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
        }
    }
}

fn is_missing_auth_body(status: u16, body: &str) -> bool {
    if status != 401 && status != 403 {
        return false;
    }
    let low = body.to_ascii_lowercase();
    low.contains("missing_auth") || low.contains("missing auth")
}

fn jwt_is_expired(token: &str, leeway_secs: i64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let exp = jwt::claim_i64(token, "exp").or_else(|| jwt::claim_i64(token, "expiry_time"));
    match exp {
        Some(ts) => ts <= now + leeway_secs,
        None => false,
    }
}

fn token_needs_refresh(token: &str) -> bool {
    jwt_is_expired(token, 30)
}

fn unwrap_data(value: Value) -> Value {
    match value {
        Value::Object(mut map) => map.remove("data").unwrap_or(Value::Object(map)),
        other => other,
    }
}

fn build_multipart_body(
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    content_type: &str,
    file_bytes: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----PovoAiBoundary{}", random_request_id().replace('-', ""));
    let mut out = Vec::with_capacity(file_bytes.len() + 512);
    for (k, v) in fields {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    }
    let safe_name = filename.replace(['"', '\r', '\n'], "_");
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{file_field}\"; filename=\"{safe_name}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(file_bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, out)
}

impl PovoClient {
    /// Clone this client's configuration and AI endpoint settings with a new
    /// per-request `auth_token` (used by the local HTTP proxy).
    pub fn clone_for_token(&self, auth_token: String) -> Arc<Self> {
        let s = self.lock_state();
        Arc::new(Self {
            state: std::sync::Mutex::new(State {
                agent: s.agent.clone(),
                ai_agent: s.ai_agent.clone(),
                device_id: s.device_id.clone(),
                app_version: s.app_version.clone(),
                auth_token: Some(auth_token),
                sin: s.sin.clone(),
                user_type: s.user_type.clone(),
                user_agent: s.user_agent.clone(),
                extra_headers: s.extra_headers.clone(),
                ai_base_url: s.ai_base_url.clone(),
                ai_origin: s.ai_origin.clone(),
                ai_referer: s.ai_referer.clone(),
                ai_language: s.ai_language.clone(),
                ai_refresh_token: None,
                ai_session_cookie: None,
                ai_refresh_cookie: None,
                ai_meta_cookie: None,
                ai_auto_refresh: false,
                ai_recovery_base_delay_ms: s.ai_recovery_base_delay_ms,
            }),
        })
    }

    pub fn set_ai_recovery_delay_ms(&self, delay_ms: u64) {
        self.lock_state().ai_recovery_base_delay_ms = delay_ms;
    }

    pub fn ai_refresh_token(&self) -> Option<String> {
        self.lock_state().ai_refresh_token.clone()
    }

    pub fn set_ai_refresh_token(&self, token: Option<String>) {
        self.lock_state().ai_refresh_token = token;
    }

    pub fn ai_session_cookie(&self) -> Option<String> {
        self.lock_state().ai_session_cookie.clone()
    }

    pub fn ai_refresh_cookie(&self) -> Option<String> {
        self.lock_state().ai_refresh_cookie.clone()
    }

    pub fn ai_meta_cookie(&self) -> Option<String> {
        self.lock_state().ai_meta_cookie.clone()
    }

    pub fn set_ai_cookies(
        &self,
        session: Option<String>,
        refresh: Option<String>,
        meta: Option<String>,
    ) {
        let norm = |opt: Option<String>| {
            opt.map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut s = self.lock_state();
        s.ai_session_cookie = norm(session);
        s.ai_refresh_cookie = norm(refresh);
        s.ai_meta_cookie = norm(meta);
    }

    pub fn set_ai_auto_refresh(&self, enabled: bool) {
        self.lock_state().ai_auto_refresh = enabled;
    }

    pub fn ai_set_endpoint(&self, base_url: String, origin: String, referer: String) {
        let mut s = self.lock_state();
        s.ai_base_url = base_url.trim_end_matches('/').to_string();
        s.ai_origin = origin.trim_end_matches('/').to_string();
        s.ai_referer = referer;
    }

    fn ai_snapshot(&self) -> AiSnapshot {
        let s = self.lock_state();
        AiSnapshot {
            agent: s.ai_agent.clone(),
            base_url: s.ai_base_url.clone(),
            origin: s.ai_origin.clone(),
            referer: s.ai_referer.clone(),
            language: s.ai_language.clone(),
            app_version: s.app_version.clone(),
            auth_token: s.auth_token.clone(),
            refresh_token: s.ai_refresh_token.clone(),
            session_cookie: s.ai_session_cookie.clone(),
            refresh_cookie: s.ai_refresh_cookie.clone(),
            meta_cookie: s.ai_meta_cookie.clone(),
            auto_refresh: s.ai_auto_refresh,
        }
    }

    fn ai_ensure_token(&self, force_refresh: bool) -> Result<String, PovoError> {
        let snap = self.ai_snapshot();
        match snap.auth_token {
            Some(token) => {
                if snap.auto_refresh && (force_refresh || token_needs_refresh(&token)) {
                    match self.refresh_token() {
                        Ok(renewed) => return Ok(renewed.auth_token),
                        Err(e) if force_refresh => return Err(e),
                        Err(_) => {
                            if snap.refresh_cookie.is_some() && token_needs_refresh(&token) {
                                // Omit expired x-auth so the 30-day aistore refresh cookie authenticates.
                                return Ok(String::new());
                            }
                        }
                    }
                }
                Ok(token)
            }
            None => {
                if snap.refresh_cookie.is_some() || snap.session_cookie.is_some() {
                    Ok(String::new())
                } else {
                    Err(PovoError::Unauthenticated)
                }
            }
        }
    }

    fn ai_capture_response_auth(&self, resp: &ureq::Response) {
        let refresh_hdr = resp
            .header("x-refresh-token")
            .or_else(|| resp.header("X-Refresh-Token"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut parsed_cookies: Vec<(String, String)> = Vec::new();
        for raw in resp.all("set-cookie") {
            let pair = raw.split(';').next().unwrap_or("");
            if let Some((name, val)) = pair.split_once('=') {
                let n = name.trim();
                let v = val.trim();
                if !v.is_empty() {
                    parsed_cookies.push((n.to_string(), v.to_string()));
                }
            }
        }

        if refresh_hdr.is_none() && parsed_cookies.is_empty() {
            return;
        }
        let mut s = self.lock_state();
        if let Some(rt) = refresh_hdr {
            s.ai_refresh_token = Some(rt);
        }
        for (name, val) in parsed_cookies {
            if name.eq_ignore_ascii_case("session") {
                s.ai_session_cookie = Some(val);
            } else if name.eq_ignore_ascii_case("refresh") {
                s.ai_refresh_cookie = Some(val);
            } else if name.eq_ignore_ascii_case("meta") {
                s.ai_meta_cookie = Some(val);
            }
        }
    }

    fn ai_request_raw(
        &self,
        method: &str,
        path: &str,
        body: AiBody<'_>,
        request_id: Option<&str>,
    ) -> Result<(ureq::Response, String), PovoError> {
        let req_id = request_id
            .map(str::to_string)
            .unwrap_or_else(random_request_id);
        let token = self.ai_ensure_token(false)?;
        let snap = self.ai_snapshot();
        let rel = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let url = format!("{}{}", snap.base_url, rel);

        let first = ai_send_once(&snap, method, &url, &req_id, &token, false, &body);
        match first {
            Ok(resp) => {
                self.ai_capture_response_auth(&resp);
                Ok((resp, req_id))
            }
            Err(boxed) => match *boxed {
                ureq::Error::Status(status, resp) => {
                    self.ai_capture_response_auth(&resp);
                    let err_body = resp.into_string().unwrap_or_default();
                    let snap_after = self.ai_snapshot();

                    if is_missing_auth_body(status, &err_body) && snap_after.refresh_token.is_some()
                    {
                        match ai_send_once(
                            &snap_after,
                            method,
                            &url,
                            &req_id,
                            &token,
                            true,
                            &body,
                        ) {
                            Ok(r2) => {
                                self.ai_capture_response_auth(&r2);
                                return Ok((r2, req_id));
                            }
                            Err(e2) => return Err(PovoError::from(*e2)),
                        }
                    }
                    if status == 401 || status == 403 {
                        if let Some(rc) = snap_after.refresh_cookie.as_deref() {
                            if !jwt_is_expired(rc, 15)
                                && (snap_after.session_cookie.is_some() || !token.is_empty())
                            {
                                {
                                    let mut s = self.lock_state();
                                    s.ai_session_cookie = None;
                                    s.ai_meta_cookie = None;
                                }
                                let snap_retry = self.ai_snapshot();
                                match ai_send_once(
                                    &snap_retry,
                                    method,
                                    &url,
                                    &req_id,
                                    "",
                                    false,
                                    &body,
                                ) {
                                    Ok(r2) => {
                                        self.ai_capture_response_auth(&r2);
                                        return Ok((r2, req_id));
                                    }
                                    Err(e2) => return Err(PovoError::from(*e2)),
                                }
                            }
                        }
                        if snap_after.auto_refresh && snap_after.auth_token.is_some() {
                            if let Ok(renewed) = self.ai_ensure_token(true) {
                                {
                                    let mut s = self.lock_state();
                                    s.ai_session_cookie = None;
                                    s.ai_meta_cookie = None;
                                }
                                let snap_retry = self.ai_snapshot();
                                match ai_send_once(
                                    &snap_retry,
                                    method,
                                    &url,
                                    &req_id,
                                    &renewed,
                                    false,
                                    &body,
                                ) {
                                    Ok(r2) => {
                                        self.ai_capture_response_auth(&r2);
                                        return Ok((r2, req_id));
                                    }
                                    Err(e2) => return Err(PovoError::from(*e2)),
                                }
                            }
                        }
                    }
                    Err(PovoError::from_status_body(status, err_body))
                }
                other => Err(PovoError::from(other)),
            },
        }
    }

    fn ai_request_json(
        &self,
        method: &str,
        path: &str,
        body: AiBody<'_>,
        unwrap: bool,
    ) -> Result<String, PovoError> {
        let (resp, _) = self.ai_request_raw(method, path, body, None)?;
        let text = resp.into_string()?;
        if text.trim().is_empty() {
            return Ok("{}".to_string());
        }
        let val: Value = serde_json::from_str(&text)?;
        let out = if unwrap { unwrap_data(val) } else { val };
        Ok(out.to_string())
    }

    pub(crate) fn ai_landing_impl(&self, refresh_session: bool) -> Result<String, PovoError> {
        let path = if refresh_session {
            "/chatbox/landing?refreshSession=true"
        } else {
            "/chatbox/landing"
        };
        self.ai_request_json("GET", path, AiBody::None, true)
    }

    pub(crate) fn ai_eligibility_impl(
        &self,
        available_balance: Option<i64>,
        user_status: Option<i64>,
    ) -> Result<String, PovoError> {
        let mut map = serde_json::Map::new();
        if let Some(v) = available_balance {
            map.insert("availableBalance".to_string(), json!(v));
        }
        if let Some(v) = user_status {
            map.insert("userStatus".to_string(), json!(v));
        }
        self.ai_request_json("POST", "/user/eligibility", AiBody::Json(Value::Object(map)), true)
    }

    pub(crate) fn ai_accept_terms_impl(&self, version: &str) -> Result<String, PovoError> {
        let path = format!(
            "/user/ai-chatbox/save-accept-terms?version={}",
            crate::client::urlencode(version)
        );
        self.ai_request_json("GET", &path, AiBody::None, true)
    }

    pub(crate) fn ai_active_features_impl(&self) -> Result<String, PovoError> {
        self.ai_request_json("GET", "/chatbot/feature/active", AiBody::None, true)
    }

    pub(crate) fn ai_single_feature_impl(&self, feature_id: &str) -> Result<String, PovoError> {
        let path = format!(
            "/chatbot/single-feature?feature_id={}",
            crate::client::urlencode(feature_id)
        );
        self.ai_request_json("GET", &path, AiBody::None, true)
    }

    pub(crate) fn ai_history_preview_impl(&self) -> Result<String, PovoError> {
        self.ai_request_json("GET", "/chatbox/history-preview", AiBody::None, true)
    }

    pub(crate) fn ai_context_fetch_impl(&self, context_id: &str) -> Result<String, PovoError> {
        self.ai_request_json(
            "POST",
            "/chatbox/context-fetch",
            AiBody::Json(json!({ "context_id": context_id })),
            true,
        )
    }

    pub(crate) fn ai_stream_recovery_impl(
        &self,
        x_request_id: &str,
        context_id: Option<&str>,
    ) -> Result<String, PovoError> {
        let mut map = serde_json::Map::new();
        map.insert("x_request_id".to_string(), json!(x_request_id));
        if let Some(c) = context_id.filter(|s| !s.is_empty()) {
            map.insert("context_id".to_string(), json!(c));
        }
        self.ai_request_json(
            "POST",
            "/chatbox/stream-recovery",
            AiBody::Json(Value::Object(map)),
            true,
        )
    }

    pub(crate) fn ai_rename_conversation_impl(
        &self,
        context_id: &str,
        title: &str,
    ) -> Result<String, PovoError> {
        let trimmed: String = title.trim().chars().take(100).collect();
        self.ai_request_json(
            "POST",
            "/chatbox/rename-conversation",
            AiBody::Json(json!({ "context_id": context_id, "title": trimmed })),
            false,
        )
    }

    pub(crate) fn ai_pin_conversation_impl(
        &self,
        context_id: &str,
        is_pinned: bool,
    ) -> Result<String, PovoError> {
        self.ai_request_json(
            "POST",
            "/chatbox/pin-conversation",
            AiBody::Json(json!({ "context_id": context_id, "is_pinned": is_pinned })),
            false,
        )
    }

    pub(crate) fn ai_delete_conversation_impl(&self, context_id: &str) -> Result<String, PovoError> {
        self.ai_request_json(
            "POST",
            "/chatbox/delete-conversation",
            AiBody::Json(json!({ "context_id": context_id })),
            false,
        )
    }

    pub(crate) fn ai_tts_impl(
        &self,
        context_id: &str,
        message_id: &str,
        text: &str,
        voice: Option<&str>,
        model: Option<&str>,
    ) -> Result<String, PovoError> {
        self.ai_request_json(
            "POST",
            "/chatbox/tts",
            AiBody::Json(json!({
                "context_id": context_id,
                "message_id": message_id,
                "text": text,
                "voice": voice.unwrap_or("alloy"),
                "model": model.unwrap_or("gpt-4o-mini-tts"),
            })),
            true,
        )
    }

    pub(crate) fn ai_user_generated_images_impl(&self) -> Result<String, PovoError> {
        self.ai_request_json("GET", "/chatbot/user-generated-images", AiBody::None, true)
    }

    pub(crate) fn ai_message_feedback_impl(
        &self,
        message_id: &str,
        feedback_value: &str,
    ) -> Result<String, PovoError> {
        let val: Value = serde_json::from_str(feedback_value)
            .unwrap_or_else(|_| Value::String(feedback_value.to_string()));
        let path = format!(
            "/chatbot/message-feedback/{}",
            crate::client::urlencode(message_id)
        );
        self.ai_request_json(
            "PATCH",
            &path,
            AiBody::Json(json!({ "feedbackValue": val })),
            false,
        )
    }

    pub(crate) fn ai_message_feedback_detail_impl(
        &self,
        message_id: &str,
        reasons: &[String],
        comment: &str,
    ) -> Result<String, PovoError> {
        let path = format!(
            "/chatbot/message-feedback-detail/{}",
            crate::client::urlencode(message_id)
        );
        self.ai_request_json(
            "PATCH",
            &path,
            AiBody::Json(json!({ "reasons": reasons, "comment": comment })),
            false,
        )
    }

    /// Resolve the default model ID from `/chatbox/landing` if the caller
    /// omitted `model`.
    fn ai_resolve_default_model(&self) -> String {
        let Ok(raw) = self.ai_landing_impl(false) else {
            return String::new();
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return String::new();
        };
        let Some(Value::Array(models)) = map.get("supported_ai_models") else {
            return String::new();
        };
        for m in models {
            if let Value::Object(obj) = m {
                let is_def = obj
                    .get("is_default")
                    .or_else(|| obj.get("default"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_def {
                    if let Some(id) = obj
                        .get("model_id")
                        .or_else(|| obj.get("id"))
                        .or_else(|| obj.get("name"))
                        .and_then(|v| v.as_str())
                    {
                        return id.to_string();
                    }
                }
            }
        }
        for m in models {
            match m {
                Value::Object(obj) => {
                    if let Some(id) = obj
                        .get("model_id")
                        .or_else(|| obj.get("id"))
                        .or_else(|| obj.get("name"))
                        .and_then(|v| v.as_str())
                    {
                        return id.to_string();
                    }
                }
                Value::String(s) if !s.is_empty() => return s.clone(),
                _ => {}
            }
        }
        String::new()
    }

    /// Send a chat prompt to `POST /chatbot/completions` and invoke `on_chunk`
    /// incrementally as chunks arrive.
    pub fn ai_chat_stream<F>(
        &self,
        req: PovoAiChatRequest,
        mut on_chunk: F,
    ) -> Result<PovoAiCompletion, PovoError>
    where
        F: FnMut(&PovoAiChunk),
    {
        let model = match req.model.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => self.ai_resolve_default_model(),
        };
        let request_type = req
            .request_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("text");
        let conversation_type = if request_type == "image" {
            "image"
        } else {
            req.conversation_type
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("text")
        };

        let mut body_map = serde_json::Map::new();
        body_map.insert("user_prompt".to_string(), json!(req.prompt.trim()));
        body_map.insert(
            "feature_id".to_string(),
            json!(req
                .feature_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("ai_apps_chatbox")),
        );
        if req.ephemeral {
            body_map.insert("files".to_string(), json!([]));
            body_map.insert("file_name".to_string(), json!([]));
        }
        body_map.insert("embedding_ids".to_string(), json!([]));
        body_map.insert("search_web".to_string(), json!(req.search_web));
        body_map.insert(
            "context_id".to_string(),
            json!(req.context_id.as_deref().unwrap_or("")),
        );
        body_map.insert("ai_model".to_string(), json!(model));
        body_map.insert("request_type".to_string(), json!(request_type));
        body_map.insert("conversation_type".to_string(), json!(conversation_type));
        body_map.insert("deep_research".to_string(), json!(req.deep_research));
        body_map.insert("user_time".to_string(), json!(format_user_time_jst()));
        let body = Value::Object(body_map);

        let (resp, req_id) =
            self.ai_request_raw("POST", "/chatbot/completions", AiBody::Json(body), None)?;
        let mut reader = resp.into_reader();
        let mut parser = AiStreamParser::new();
        let mut raw_buf = [0_u8; 1024];
        let mut pending_utf8 = Vec::<u8>::new();
        let mut read_err: Option<std::io::Error> = None;

        loop {
            let n = match reader.read(&mut raw_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            };
            pending_utf8.extend_from_slice(&raw_buf[..n]);
            loop {
                match std::str::from_utf8(&pending_utf8) {
                    Ok(valid) => {
                        for chunk in parser.feed(valid) {
                            on_chunk(&chunk);
                        }
                        pending_utf8.clear();
                        break;
                    }
                    Err(e) => {
                        let up_to = e.valid_up_to();
                        if up_to > 0 {
                            let valid = std::str::from_utf8(&pending_utf8[..up_to]).unwrap_or("");
                            for chunk in parser.feed(valid) {
                                on_chunk(&chunk);
                            }
                            pending_utf8.drain(..up_to);
                        }
                        if let Some(err_len) = e.error_len() {
                            // Skip invalid byte sequence so parsing never stalls.
                            pending_utf8.drain(..err_len);
                        } else {
                            // Incomplete multi-byte UTF-8 character at chunk boundary.
                            break;
                        }
                    }
                }
            }
        }
        if !pending_utf8.is_empty() {
            let tail = String::from_utf8_lossy(&pending_utf8);
            for chunk in parser.feed(&tail) {
                on_chunk(&chunk);
            }
        }

        if !parser.completed
            && !req.ephemeral
            && parser.error_message.is_none()
            && parser.status_code.unwrap_or(200) < 400
            && (read_err.is_some() || parser.text.is_empty())
        {
            let ctx_hint = parser.context_id.as_deref().or(req.context_id.as_deref());
            if let Some(rec) = self.ai_poll_stream_recovery(&req_id, ctx_hint) {
                if let Some(c) = rec.context_id {
                    parser.context_id = Some(c);
                }
                if let Some(m) = rec.message_id {
                    parser.message_id = Some(m);
                }
                if let Some(u) = rec.image_url {
                    parser.image_url = Some(u);
                }
                parser.status_code = Some(200);
                parser.status_message = Some("Request completed (recovered)".to_string());
                parser.completed = true;
                let delta = parser.merge_content(&rec.content, true, true);
                let chunk = parser.make_chunk(delta, true, false);
                on_chunk(&chunk);
                return Ok(parser.finalize(req_id));
            }
        }

        if let Some(io_err) = read_err {
            return Err(PovoError::from(io_err));
        }

        if parser.text.is_empty()
            && (parser.error_message.is_some() || parser.status_code.unwrap_or(200) >= 400)
        {
            let status = u16::try_from(
                parser
                    .error_code
                    .or(parser.status_code)
                    .unwrap_or(500)
                    .max(100),
            )
            .unwrap_or(500);
            let server_message = parser
                .error_message
                .or(parser.status_message)
                .unwrap_or_else(|| "Povo AI stream error".to_string());
            return Err(PovoError::Api {
                status,
                server_message,
                code: parser.error_code.map(i64::from),
                title: None,
                detail: None,
                block_until_epoch_millis: None,
            });
        }
        Ok(parser.finalize(req_id))
    }

    fn ai_poll_stream_recovery(
        &self,
        req_id: &str,
        context_id: Option<&str>,
    ) -> Option<RecoveredStream> {
        let base_ms = self.lock_state().ai_recovery_base_delay_ms;
        for attempt in 0..6_u32 {
            if attempt > 0 && base_ms > 0 {
                let shift = (attempt - 1).min(3);
                let wait_ms = base_ms.saturating_mul(1_u64 << shift).min(15_000);
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            }
            let Ok(raw) = self.ai_stream_recovery_impl(req_id, context_id) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let recovered_ctx = val
                .get("context_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let entry = val.get("history_entry").and_then(Value::as_object);
            let msg_id = entry
                .and_then(|e| e.get("_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let resp = entry.and_then(|e| e.get("response")).and_then(Value::as_object);
            let content = resp
                .and_then(|r| r.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let image_url = resp
                .and_then(|r| r.get("result_file"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|item| match item {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Object(o) => o
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    _ => None,
                });
            if !content.trim().is_empty() || image_url.is_some() {
                return Some(RecoveredStream {
                    content,
                    context_id: recovered_ctx,
                    message_id: msg_id,
                    image_url,
                });
            }
        }
        None
    }

    pub fn ai_upload_media_json(
        &self,
        file_bytes: &[u8],
        filename: &str,
        content_type: &str,
        context_id: &str,
        embedding_ids: &[String],
    ) -> Result<String, PovoError> {
        let emb_json = if embedding_ids.is_empty() {
            None
        } else {
            Some(serde_json::to_string(embedding_ids)?)
        };
        let mut fields = vec![("context_id", context_id)];
        if let Some(ref ej) = emb_json {
            fields.push(("embedding_ids", ej.as_str()));
        }
        let (boundary, bytes) =
            build_multipart_body(&fields, "files", filename, content_type, file_bytes);
        self.ai_request_json(
            "POST",
            "/chatbox/upload-media",
            AiBody::Multipart {
                boundary,
                bytes,
                _marker: std::marker::PhantomData,
            },
            true,
        )
    }

    pub fn ai_stt_json(
        &self,
        audio_bytes: &[u8],
        filename: &str,
        content_type: &str,
    ) -> Result<String, PovoError> {
        let (boundary, bytes) = build_multipart_body(&[], "file", filename, content_type, audio_bytes);
        self.ai_request_json(
            "POST",
            "/chatbox/stt",
            AiBody::Multipart {
                boundary,
                bytes,
                _marker: std::marker::PhantomData,
            },
            true,
        )
    }
}

fn ai_send_once(
    snap: &AiSnapshot,
    method: &str,
    url: &str,
    request_id: &str,
    token: &str,
    use_refresh_hdr: bool,
    body: &AiBody<'_>,
) -> Result<ureq::Response, Box<ureq::Error>> {
    let has_valid_refresh = snap
        .refresh_cookie
        .as_deref()
        .is_some_and(|r| !r.is_empty() && !jwt_is_expired(r, 15));
    let mut cookie_parts = Vec::with_capacity(5);
    if !token.is_empty() && (!has_valid_refresh || !jwt_is_expired(token, 15)) {
        cookie_parts.push(format!("x-auth={token}"));
    }
    cookie_parts.push(format!("x-app-version={}", snap.app_version));
    if let Some(s) = &snap.session_cookie {
        if !s.is_empty() && !jwt_is_expired(s, 15) {
            cookie_parts.push(format!("session={s}"));
        }
    }
    if let Some(r) = &snap.refresh_cookie {
        if !r.is_empty() && !jwt_is_expired(r, 15) {
            cookie_parts.push(format!("refresh={r}"));
        }
    }
    if let Some(m) = &snap.meta_cookie {
        if !m.is_empty() && !jwt_is_expired(m, 15) {
            cookie_parts.push(format!("meta={m}"));
        }
    }
    let cookie = cookie_parts.join("; ");
    let mut req = snap
        .agent
        .request(method, url)
        .set("X-Request-Id", request_id)
        .set("X-App-Language", &snap.language)
        .set("Origin", &snap.origin)
        .set("Referer", &snap.referer)
        .set("User-Agent", POVO_AI_WEB_USER_AGENT)
        .set("Cookie", &cookie);
    if use_refresh_hdr {
        if let Some(rt) = &snap.refresh_token {
            req = req.set("refresh", rt);
        }
    }
    match body {
        AiBody::None => req.call().map_err(Box::new),
        AiBody::Json(val) => req.send_json(val.clone()).map_err(Box::new),
        AiBody::Multipart {
            boundary, bytes, ..
        } => req
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(bytes)
            .map_err(Box::new),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn stream_parser_handles_split_and_concatenated_json() {
        let mut parser = AiStreamParser::new();
        let p1 = json!({ "data": { "content": "Hello ", "response": { "context_id": "ctx-1" } } })
            .to_string();
        let p2 = json!({
            "data": {
                "content": "Hello world!",
                "response": { "context_id": "ctx-1", "message_id": "msg-1" },
                "status": { "code": 200, "message": "Request completed" }
            }
        })
        .to_string();
        let combined = format!("{p1}{p2}");
        let mut chunks = Vec::new();
        chunks.extend(parser.feed(&combined[..15]));
        chunks.extend(parser.feed(&combined[15..p1.len() + 8]));
        chunks.extend(parser.feed(&combined[p1.len() + 8..]));

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].delta, "Hello ");
        assert_eq!(chunks[1].delta, "world!");
        assert!(chunks[1].done);

        let done = parser.finalize("req-1".to_string());
        assert_eq!(done.text, "Hello world!");
        assert_eq!(done.context_id.as_deref(), Some("ctx-1"));
        assert_eq!(done.message_id.as_deref(), Some("msg-1"));
        assert_eq!(done.status_code, Some(200));
    }

    #[test]
    fn stream_parser_handles_deep_research_replace_previous_and_plaintext() {
        let mut p = AiStreamParser::new();
        let c1 = p.feed("data: deep_research_in_progress");
        assert_eq!(c1.len(), 1);
        assert!(c1[0].deep_research_in_progress);

        let _ = p.feed(&json!({ "data": { "content": "draft" } }).to_string());
        let c3 = p.feed(
            &json!({
                "data": {
                    "content": "final",
                    "replace_previous": true,
                    "response": { "image_url": "https://cdn.example.invalid/a.png" }
                }
            })
            .to_string(),
        );
        assert_eq!(c3[0].text, "final");
        assert_eq!(
            c3[0].image_url.as_deref(),
            Some("https://cdn.example.invalid/a.png")
        );

        let mut plain = AiStreamParser::new();
        assert_eq!(plain.feed("abc")[0].delta, "abc");
        assert_eq!(plain.feed("def")[0].delta, "def");
        assert_eq!(plain.finalize("r".to_string()).text, "abcdef");
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 2048];
        loop {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(hdr_end) = text.find("\r\n\r\n") {
                let cl = text[..hdr_end]
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= hdr_end + 4 + cl {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    #[test]
    fn stream_parser_handles_replace_previous_cumulative_usage_and_errors() {
        let mut p = AiStreamParser::new();
        let c1 = p.feed(&json!({ "data": { "content": "Hello ", "replace_previous": true } }).to_string());
        assert_eq!(c1[0].delta, "Hello ");
        let c2 = p.feed(&json!({ "data": { "content": "Hello world", "replace_previous": true } }).to_string());
        assert_eq!(c2[0].delta, "world");
        assert_eq!(c2[0].text, "Hello world");

        let c3 = p.feed(
            &json!({
                "data": {
                    "content": "",
                    "token_uses": { "input_token": 500, "output_token": 40, "total_token": 540 },
                    "usage_breakdown": [
                        { "call_type": "tool_detection", "model": "gpt-4.1-mini", "input_token": 350, "output_token": 10, "total_token": 360 },
                        { "call_type": "completion", "model": "gpt-5", "input_token": 150, "output_token": 30, "total_token": 180 }
                    ],
                    "status": { "code": 200, "message": "Request completed" }
                }
            })
            .to_string(),
        );
        assert_eq!(c3[0].prompt_tokens, Some(150));
        assert_eq!(c3[0].completion_tokens, Some(30));
        assert_eq!(c3[0].total_tokens, Some(180));

        // Zeroed usage_breakdown completion (e.g. gpt-5.5-pro) falls back to token_uses.
        let mut p_pro = AiStreamParser::new();
        let pro_chunks = p_pro.feed(
            &json!({
                "data": {
                    "content": "Ans",
                    "token_uses": { "input_token": 392, "output_token": 59, "total_token": 451 },
                    "usage_breakdown": [
                        { "call_type": "tool_detection", "model": "gpt-4.1-mini", "input_token": 392, "output_token": 59, "total_token": 451 },
                        { "call_type": "completion", "model": "gpt-5.5-pro", "input_token": 0, "output_token": 0, "total_token": 0 }
                    ],
                    "status": { "code": 200, "message": "Request completed" }
                }
            })
            .to_string(),
        );
        assert_eq!(pro_chunks[0].prompt_tokens, Some(392));
        assert_eq!(pro_chunks[0].completion_tokens, Some(59));
        assert_eq!(pro_chunks[0].total_tokens, Some(451));

        // Stream-embedded error extraction.
        let mut p_err = AiStreamParser::new();
        let _ = p_err.feed(
            r#"{"type":"status","message":"processing"}{"data":{"status":{"code":500,"message":"Request failed"}},"error":{"code":500,"message":"Could not get response from OpenAI"}}"#,
        );
        assert_eq!(p_err.error_code, Some(500));
        assert_eq!(
            p_err.error_message.as_deref(),
            Some("Could not get response from OpenAI")
        );
    }

    #[test]
    fn ai_client_sends_cookies_retries_missing_auth_and_streams_chat() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = std::thread::spawn(move || {
            let mut captured = Vec::new();
            // 1) GET /chatbox/landing -> returns x-refresh-token
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":{"supported_ai_models":[{"model_id":"gpt-4o","is_default":true}]}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nx-refresh-token: rf-999\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 2) GET /chatbox/history-preview -> 403 missing_auth
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"error":"missing_auth"}"#;
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 3) Retry GET /chatbox/history-preview with refresh: rf-999
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":[{"_id":"ctx-1","title":"Hello"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 4) POST /chatbot/completions (ephemeral: false -> omits files/file_name)
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let c1 = r#"{"data":{"content":"Hi ","response":{"context_id":"c-7"}}}"#;
                let c2 = r#"{"data":{"content":"Hi JP","response":{"context_id":"c-7","message_id":"m-7"},"usage_breakdown":[{"call_type":"completion","model":"gpt-4o","input_token":12,"output_token":5,"total_token":17}],"status":{"code":200,"message":"Request completed"}}}"#;
                let body = format!("{c1}{c2}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 5) POST /chatbot/completions (ephemeral: true -> includes files: [], file_name: [])
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":{"content":"Ephemeral","status":{"code":200,"message":"Request completed"}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 6) POST /chatbot/completions -> stream-embedded 500 error
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"type":"status","message":"processing"}{"data":{"status":{"code":500,"message":"Request failed"}},"error":{"code":500,"message":"Could not get response from OpenAI"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });

        let c = PovoClient::new("dev-1".to_string(), "1.72.0-JP".to_string());
        c.set_auth_token("jwt-test".to_string());
        c.set_ai_auto_refresh(false);
        c.ai_set_endpoint(
            format!("http://{addr}/v1/povo/aistore"),
            "https://aistore.circles.life".to_string(),
            "https://aistore.circles.life/ai-chatbox?tenant=povo".to_string(),
        );

        let landing = c.ai_landing_json(false).unwrap();
        assert!(landing.contains("gpt-4o"), "{landing}");
        assert_eq!(c.ai_refresh_token().as_deref(), Some("rf-999"));

        let hist = c.ai_history_preview_json().unwrap();
        assert!(hist.contains("ctx-1"), "{hist}");

        let mut deltas = Vec::new();
        let done = c
            .ai_chat_stream(
                PovoAiChatRequest {
                    prompt: "こんにちは".to_string(),
                    model: Some("gpt-4o".to_string()),
                    context_id: None,
                    feature_id: None,
                    search_web: false,
                    deep_research: false,
                    conversation_type: None,
                    request_type: None,
                    ephemeral: false,
                },
                |chunk| {
                    if !chunk.delta.is_empty() {
                        deltas.push(chunk.delta.clone());
                    }
                },
            )
            .unwrap();
        assert_eq!(done.text, "Hi JP");
        assert_eq!(done.context_id.as_deref(), Some("c-7"));
        assert_eq!(done.prompt_tokens, Some(12));
        assert_eq!(done.completion_tokens, Some(5));
        assert_eq!(done.total_tokens, Some(17));
        assert_eq!(deltas, vec!["Hi ", "JP"]);

        let eph = c
            .ai_chat(PovoAiChatRequest {
                prompt: "一時チャット".to_string(),
                model: Some("gpt-4o".to_string()),
                context_id: None,
                feature_id: None,
                search_web: false,
                deep_research: false,
                conversation_type: None,
                request_type: None,
                ephemeral: true,
            })
            .unwrap();
        assert_eq!(eph.text, "Ephemeral");

        let err = c
            .ai_chat(PovoAiChatRequest {
                prompt: "エラー確認".to_string(),
                model: Some("gpt-4o".to_string()),
                context_id: None,
                feature_id: None,
                search_web: false,
                deep_research: false,
                conversation_type: None,
                request_type: None,
                ephemeral: false,
            })
            .unwrap_err();
        match err {
            PovoError::Api {
                status,
                server_message,
                ..
            } => {
                assert_eq!(status, 500);
                assert!(server_message.contains("OpenAI"), "{server_message}");
            }
            other => panic!("expected PovoError::Api, got {other:?}"),
        }

        let reqs = server_handle.join().unwrap();
        assert!(reqs[0].contains("x-auth=jwt-test"), "{}", reqs[0]);
        assert!(reqs[0].contains("x-app-version=1.72.0-JP"), "{}", reqs[0]);
        assert!(reqs[2].to_ascii_lowercase().contains("refresh: rf-999"), "{}", reqs[2]);
        assert!(reqs[3].contains("\"user_prompt\":\"こんにちは\""), "{}", reqs[3]);
        assert!(!reqs[3].contains("\"files\""), "ephemeral=false should omit files: {}", reqs[3]);
        assert!(reqs[4].contains("\"files\":[]"), "ephemeral=true should include files: {}", reqs[4]);
    }

    #[test]
    fn ai_client_captures_and_replays_set_cookie_without_x_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = std::thread::spawn(move || {
            let mut captured = Vec::new();
            // 1) GET /chatbox/landing -> sets session, refresh (30d), meta cookies
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":{"supported_ai_models":[]}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: session=sess-5m; Path=/\r\nSet-Cookie: refresh=ref-30d; Path=/\r\nSet-Cookie: meta=meta-1; Path=/\r\nSet-Cookie: x-auth=; Max-Age=0\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 2) GET /chatbox/history-preview after clear_auth_token() -> authenticates via refresh/session cookies
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":[{"_id":"ctx-cookie"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });

        let c = PovoClient::new("dev-2".to_string(), "1.72.0-JP".to_string());
        c.set_auth_token("jwt-initial".to_string());
        c.set_ai_auto_refresh(false);
        c.ai_set_endpoint(
            format!("http://{addr}/v1/povo/aistore"),
            "https://aistore.circles.life".to_string(),
            "https://aistore.circles.life/ai-chatbox?tenant=povo".to_string(),
        );

        let _ = c.ai_landing_json(true).unwrap();
        assert_eq!(c.ai_session_cookie().as_deref(), Some("sess-5m"));
        assert_eq!(c.ai_refresh_cookie().as_deref(), Some("ref-30d"));
        assert_eq!(c.ai_meta_cookie().as_deref(), Some("meta-1"));

        c.clear_auth_token();
        let hist = c.ai_history_preview_json().unwrap();
        assert!(hist.contains("ctx-cookie"), "{hist}");

        let reqs = server_handle.join().unwrap();
        assert!(!reqs[1].contains("x-auth="), "{}", reqs[1]);
        assert!(reqs[1].contains("session=sess-5m"), "{}", reqs[1]);
        assert!(reqs[1].contains("refresh=ref-30d"), "{}", reqs[1]);
        assert!(reqs[1].contains("meta=meta-1"), "{}", reqs[1]);
    }

    #[test]
    fn ai_client_recovers_interrupted_stream_via_stream_recovery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = std::thread::spawn(move || {
            let mut captured = Vec::new();
            // 1) POST /chatbot/completions: truncated chunked stream (no terminating 0\r\n\r\n)
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let chunk = r#"{"type":"status","message":"processing"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    chunk.len(),
                    chunk
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                // Drop connection immediately without 0\r\n\r\n to simulate ~60s idle drop.
            }
            // 2) First POST /chatbox/stream-recovery -> history_entry: null (still thinking)
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":{"context_id":"ctx-rec","history_entry":null}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            // 3) Second POST /chatbox/stream-recovery -> completed entry
            {
                let (mut s, _) = listener.accept().unwrap();
                captured.push(read_http_request(&mut s));
                let body = r#"{"data":{"context_id":"ctx-rec","history_entry":{"_id":"msg-rec","response":{"content":"Recovered answer","response_type":"text"}}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            captured
        });

        let c = PovoClient::new("dev-3".to_string(), "1.72.0-JP".to_string());
        c.set_auth_token("jwt-rec".to_string());
        c.set_ai_auto_refresh(false);
        c.set_ai_recovery_delay_ms(0);
        c.ai_set_endpoint(
            format!("http://{addr}/v1/povo/aistore"),
            "https://aistore.circles.life".to_string(),
            "https://aistore.circles.life/ai-chatbox?tenant=povo".to_string(),
        );

        let mut chunks = Vec::new();
        let res = c
            .ai_chat_stream(
                PovoAiChatRequest {
                    prompt: "重い思考プロンプト".to_string(),
                    model: Some("gpt-5.5-pro".to_string()),
                    context_id: None,
                    feature_id: None,
                    search_web: false,
                    deep_research: false,
                    conversation_type: None,
                    request_type: None,
                    ephemeral: false,
                },
                |ch| chunks.push(ch.clone()),
            )
            .unwrap();

        assert_eq!(res.text, "Recovered answer");
        assert_eq!(res.context_id.as_deref(), Some("ctx-rec"));
        assert_eq!(res.message_id.as_deref(), Some("msg-rec"));
        assert!(chunks.iter().any(|ch| ch.done && ch.text == "Recovered answer"));

        let reqs = server_handle.join().unwrap();
        assert!(reqs[1].contains("/chatbox/stream-recovery"), "{}", reqs[1]);
        assert!(reqs[1].contains("x_request_id"), "{}", reqs[1]);
    }

    #[test]
    fn ai_client_omits_expired_session_cookie_and_uses_refresh_cookie() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let req = read_http_request(&mut s);
            let body = r#"{"data":{"supported_ai_models":[]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
            req
        });

        // {"alg":"none"} . {"exp":1000} . sig  vs  {"exp":9999999999}
        let expired_jwt = "eyJhbGciOiJub25lIn0.eyJleHAiOjEwMDB9.sig".to_string();
        let valid_refresh = "eyJhbGciOiJub25lIn0.eyJleHAiOjk5OTk5OTk5OTl9.sig".to_string();

        let c = PovoClient::new("dev-4".to_string(), "1.72.0-JP".to_string());
        c.set_auth_token(expired_jwt.clone());
        c.set_ai_auto_refresh(false);
        c.set_ai_cookies(
            Some(expired_jwt.clone()),
            Some(valid_refresh.clone()),
            Some(expired_jwt),
        );
        c.ai_set_endpoint(
            format!("http://{addr}/v1/povo/aistore"),
            "https://aistore.circles.life".to_string(),
            "https://aistore.circles.life/ai-chatbox?tenant=povo".to_string(),
        );

        let _ = c.ai_landing_json(false).unwrap();
        let req = server_handle.join().unwrap();
        assert!(req.contains(&format!("refresh={valid_refresh}")), "{req}");
        assert!(!req.contains("session="), "expired session must be omitted: {req}");
        assert!(!req.contains("meta="), "expired meta must be omitted: {req}");
        assert!(!req.contains("x-auth="), "expired x-auth must be omitted: {req}");
    }
}
