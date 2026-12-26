//! Grok: the Grok Build CLI token, the billing request, grok.com reports
//! and their parse.

use super::grpc::{base64_decode, grpc_trailer_status, scan_proto, ProtoScan};
use super::*;

// ------------------------------------------------------------------- Grok

fn grok_token() -> Option<String> {
    if let Some(t) = env_nonempty("GROK_ACCESS_TOKEN") {
        return Some(t);
    }
    let dir = env_nonempty("GROK_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".grok")))?;
    let auth = read_json_file(&dir.join("auth.json"))?;
    token_from_auth_json(&auth)
}

/// The sign-in token inside Grok Build's `auth.json`.
///
/// The file maps a scope (an issuer URL, or `xai::api_key`) to one login
/// record whose `key` is the bearer token and whose `auth_mode` says how it
/// was obtained (checked against xai-org/grok-build, `xai-grok-login`). An
/// `api_key` record is a console.x.ai API key: it is not accepted by the CLI
/// billing endpoint, so sending it only produces a 401 that no re-login
/// fixes, and it is skipped. Of the remaining records the newest wins.
/// Older files that name the token `access_token` / `accessToken` still work.
fn token_from_auth_json(auth: &serde_json::Value) -> Option<String> {
    let mut best: Option<(&str, &str)> = None; // (create_time, key)
    if let Some(map) = auth.as_object() {
        for (scope, rec) in map {
            let Some(rec) = rec.as_object() else { continue };
            let mode = rec.get("auth_mode").and_then(|m| m.as_str());
            if scope == "xai::api_key" || mode == Some("api_key") {
                continue;
            }
            let Some(key) = rec
                .get("key")
                .and_then(|k| k.as_str())
                .filter(|k| !k.is_empty())
            else {
                continue;
            };
            let at = rec
                .get("create_time")
                .and_then(|t| t.as_str())
                .unwrap_or("");
            if best.map_or(true, |(b, _)| at > b) {
                best = Some((at, key));
            }
        }
    }
    best.map(|(_, k)| k.to_string())
        .or_else(|| find_string(auth, &["access_token", "accessToken"]).map(str::to_string))
}

/// What the row says when Grok answered, but in a shape this app cannot read.
/// The wording matters: it tells the user the app is behind, not the login.
const GROK_SHAPE_NOTE: &str =
    "Grok answered in a format this app doesn't recognise — its API has probably changed.";

pub fn fetch_grok() -> ServiceStatus {
    let base = ServiceStatus::new("grok", "Grok", State::NotConnected);
    let Some(token) = grok_token() else {
        return base.with_note("Sign in to Grok Build once (run `grok login`).");
    };
    let v = match http_get_json(
        "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
        &[
            ("Authorization", format!("Bearer {token}")),
            ("x-xai-token-auth", "xai-grok-cli".to_string()),
        ],
    ) {
        Ok(v) => v,
        Err(HttpError::Auth(_)) => {
            return ServiceStatus {
                state: State::Expired,
                ..base
            }
            .with_note("Login expired — run `grok login` again.")
        }
        Err(e) => {
            return ServiceStatus {
                state: State::Unavailable,
                ..base
            }
            .with_note(format!("Couldn't reach Grok ({}).", e.describe()))
        }
    };
    let windows = parse_grok(&v);
    if windows.is_empty() {
        // A 200 without usable credit data: the endpoint answered, but
        // not in a shape this app knows. That is not the same as "not logged
        // in", so it must not read as one.
        return ServiceStatus {
            state: State::Changed,
            ..base
        }
        .with_note(GROK_SHAPE_NOTE);
    }
    ServiceStatus {
        state: State::Connected,
        windows,
        ..base
    }
}

// Grok Build's legacy billing response uses Cent objects. Proto3 encodes
// a zero amount as {}, and may omit the used amount entirely.
fn grok_cents(value: &serde_json::Value) -> Option<f64> {
    let amount = match value.as_object() {
        Some(obj) if obj.is_empty() => return Some(0.0),
        Some(obj) => obj.get("val")?,
        None => value,
    };
    as_f64(Some(amount)).filter(|n| n.is_finite() && *n >= 0.0)
}

fn parse_grok(v: &serde_json::Value) -> Vec<UsageWindow> {
    let field = |key: &str| {
        v.get("config")
            .and_then(|c| c.get(key))
            .or_else(|| v.get(key))
    };
    let limit = field("monthlyLimit")
        .and_then(grok_cents)
        .filter(|n| *n > 0.0);
    let used = as_f64(field("creditUsagePercent"))
        .filter(|n| n.is_finite())
        .or_else(|| {
            let spent = match field("used") {
                Some(value) => grok_cents(value)?,
                None => 0.0,
            };
            Some(spent / limit? * 100.0)
        });
    let Some(used) = used else { return Vec::new() };

    // Prefer the current period as a pair. A legacy start paired with a
    // modern end could turn a weekly window into an unrelated duration.
    let period = field("currentPeriod");
    let current_end = as_timestamp(period.and_then(|p| p.get("end")));
    let (start, end) = if current_end.is_some() {
        (
            as_timestamp(period.and_then(|p| p.get("start"))),
            current_end,
        )
    } else {
        (
            as_timestamp(field("billingPeriodStart")),
            as_timestamp(field("billingPeriodEnd")),
        )
    };
    let secs = match (start, end) {
        (Some(s), Some(e)) if e > s => e.checked_sub(s),
        _ => None,
    };
    let kind = match period.and_then(|p| p.get("type")).and_then(|t| t.as_str()) {
        Some("USAGE_PERIOD_TYPE_MONTHLY" | "MONTHLY" | "monthly") => "monthly",
        Some("USAGE_PERIOD_TYPE_WEEKLY" | "WEEKLY" | "weekly") => "weekly",
        _ if secs.is_some() => kind_for_seconds(secs, "period"),
        _ if limit.is_some() || (end.is_some() && current_end.is_none()) => "monthly",
        _ => "period",
    };
    vec![UsageWindow {
        kind,
        used_percent: used.clamp(0.0, 100.0),
        resets_at: end,
        window_seconds: secs,
    }]
}

//   connected".
const GROK_SIGNED_OUT_NOTE: &str = "grok.com sign-in expired.";
const GROK_WEB_SHAPE_NOTE: &str =
    "grok.com answered in a format this app doesn't recognise — its API has probably changed.";
const GROK_WEB_EMPTY_NOTE: &str = "grok.com answered with an empty body.";

/// gRPC statuses that mean "the caller is not allowed": `UNAUTHENTICATED` and
/// `PERMISSION_DENIED`. Everything else non-zero is the server's problem, not
/// the account's.
const GRPC_NOT_ALLOWED: [i64; 2] = [16, 7];

/// Report from the grok.com webview: `{b64: <GetGrokCreditsConfig gRPC-web
/// response>, grpc: "<grpc-status>"}`, `{auth: false}` or `{error}`.
pub fn grok_from_web(report: &serde_json::Value, now: i64) -> ServiceStatus {
    let base = ServiceStatus {
        source: "web",
        ..ServiceStatus::new("grok", "Grok", State::NotConnected)
    };
    if web_auth_failed(report) {
        return ServiceStatus {
            state: State::Expired,
            ..base
        }
        .with_note(GROK_SIGNED_OUT_NOTE);
    }
    let header_status = report
        .get("grpc")
        .and_then(|g| g.as_str())
        .and_then(|g| g.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if GRPC_NOT_ALLOWED.contains(&header_status) {
        return ServiceStatus {
            state: State::Expired,
            ..base
        }
        .with_note(GROK_SIGNED_OUT_NOTE);
    }
    let bytes = report
        .get("b64")
        .and_then(|b| b.as_str())
        .and_then(base64_decode);
    let Some(bytes) = bytes else {
        let why = report
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("no data");
        return ServiceStatus {
            state: State::Unavailable,
            ..base
        }
        .with_note(format!("grok.com: {why}"));
    };
    // A webview cannot read gRPC trailers as headers, so a refused call usually
    // says so only inside the body: read that before judging the message.
    if let Some(status) = grpc_trailer_status(&bytes) {
        if GRPC_NOT_ALLOWED.contains(&status) {
            return ServiceStatus {
                state: State::Expired,
                ..base
            }
            .with_note(GROK_SIGNED_OUT_NOTE);
        }
        if status != 0 {
            return ServiceStatus {
                state: State::Unavailable,
                ..base
            }
            .with_note(format!("grok.com answered with gRPC status {status}."));
        }
    }
    match read_grok_credits(&bytes, now) {
        GrokCredits::Quota(w) => ServiceStatus {
            state: State::Connected,
            // The credits answer names no plan, so none is claimed.
            plan: None,
            windows: vec![w],
            ..base
        },
        GrokCredits::Empty => ServiceStatus {
            state: State::Unavailable,
            ..base
        }
        .with_note(GROK_WEB_EMPTY_NOTE),
        GrokCredits::Unreadable => ServiceStatus {
            state: State::Changed,
            ..base
        }
        .with_note(GROK_WEB_SHAPE_NOTE),
    }
}

#[derive(Debug)]
enum GrokCredits {
    /// The numbers, read from a body whose shape this app still knows.
    Quota(UsageWindow),
    /// A well-formed gRPC-web answer carrying no message at all.
    Empty,
    /// Bytes this app cannot read: the framing or the message shape has moved.
    Unreadable,
}

/// Reads a `GetGrokCreditsConfig` response: gRPC-web frames, or a bare
/// protobuf message (older captures). The used percent is the float at field
/// path .../1 closest to the root (normally `[1, 1]`), the reset the timestamp
/// at `[1, 5, 1]`.
fn read_grok_credits(data: &[u8], now: i64) -> GrokCredits {
    let mut payloads: Vec<&[u8]> = Vec::new();
    let mut i = 0;
    let mut framed = true;
    while i < data.len() {
        if i + 5 > data.len() {
            framed = false;
            break;
        }
        let flags = data[i];
        if flags != 0 && flags != 0x80 {
            framed = false;
            break;
        }
        let len = u32::from_be_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]) as usize;
        let start = i + 5;
        if len > data.len() - start {
            framed = false;
            break;
        }
        let end = start + len;
        if flags == 0 {
            payloads.push(&data[start..end]);
        }
        i = end;
    }
    if framed && payloads.is_empty() {
        // A proper envelope with no data frame in it: the call succeeded and
        // carried nothing. Not a schema change.
        return GrokCredits::Empty;
    }
    if !framed && payloads.is_empty() {
        // Not a gRPC-web body at all: try the whole thing as one message. A
        // body that stops mid-frame after good frames is different — those
        // frames were read and still carry the numbers, so they are kept and
        // only the truncated tail is dropped.
        payloads = vec![data];
    }
    if payloads.iter().all(|p| p.is_empty()) {
        return GrokCredits::Empty;
    }
    let mut scan = ProtoScan::default();
    for p in payloads {
        if !scan_proto(p, &mut Vec::new(), &mut scan, 0) {
            // Bytes that are not a protobuf message either: a JSON error body,
            // an HTML page, whatever the endpoint says now.
            return GrokCredits::Unreadable;
        }
    }
    let percent = scan
        .fixed32
        .iter()
        .filter(|(p, v)| p.last() == Some(&1) && v.is_finite() && (0.0..=100.0).contains(v))
        .min_by_key(|(p, _)| p.len())
        .map(|(_, v)| *v as f64);
    let future: Vec<(&Vec<u64>, i64)> = scan
        .varints
        .iter()
        .filter(|(_, v)| (1_700_000_000..=2_100_000_000).contains(v))
        .map(|(p, v)| (p, *v as i64))
        .filter(|(_, t)| *t > now)
        .collect();
    let reset = future
        .iter()
        .filter(|(p, _)| p.as_slice() == [1, 5, 1])
        .map(|(_, t)| *t)
        .min()
        .or_else(|| future.iter().map(|(_, t)| *t).min());
    let used = match (percent, reset) {
        (Some(p), _) => p,
        // A current period but no usage scalar: nothing used yet (proto3 omits 0).
        (None, Some(_)) if scan.fixed32.is_empty() => 0.0,
        // A message, but with neither number where they used to be: the shape
        // moved under us.
        _ => return GrokCredits::Unreadable,
    };
    let secs = reset.map(|r| r - now);
    let kind = match secs {
        Some(s) if s <= 8 * 86_400 => "weekly",
        _ => "period",
    };
    GrokCredits::Quota(UsageWindow {
        kind,
        used_percent: used.clamp(0.0, 100.0),
        resets_at: reset,
        window_seconds: if kind == "weekly" {
            Some(7 * 86_400)
        } else {
            None
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_json_reads_the_login_key_not_the_api_key() {
        let auth = json!({
            "xai::api_key": {"key": "xai-apikey", "auth_mode": "api_key"},
            "https://auth.x.ai": {
                "key": "login-token", "auth_mode": "oidc",
                "create_time": "2026-11-01T00:00:00Z", "refresh_token": "r"
            }
        });
        assert_eq!(token_from_auth_json(&auth).as_deref(), Some("login-token"));
        // Only an API key: nothing to send.
        let only = json!({"xai::api_key": {"key": "xai-apikey", "auth_mode": "api_key"}});
        assert_eq!(token_from_auth_json(&only), None);
        // The newest login wins; the refresh token is never picked.
        let two = json!({
            "a": {"key": "old", "auth_mode": "oidc", "create_time": "2026-01-01T00:00:00Z"},
            "b": {"key": "new", "auth_mode": "oidc", "create_time": "2026-06-01T00:00:00Z"}
        });
        assert_eq!(token_from_auth_json(&two).as_deref(), Some("new"));
        // Older shape.
        let legacy = json!({"access_token": "legacy"});
        assert_eq!(token_from_auth_json(&legacy).as_deref(), Some("legacy"));
        // A bare api_key field is no longer taken as a token.
        assert_eq!(token_from_auth_json(&json!({"api_key": "k"})), None);
    }

    use crate::providers::test_bytes::*;
    use serde_json::json;

    #[test]
    fn grok_web_reads_a_real_credits_response() {
        let body = grok_credits_response(37.5, Some(1_795_672_800));
        let st = grok_from_web(
            &json!({"b64": base64(&body), "grpc": "0", "status": 200}),
            1_795_200_000,
        );
        assert_eq!(st.state, State::Connected);
        assert_eq!(st.source, "web");
        assert_eq!(st.plan, None);
        assert_eq!(st.windows.len(), 1);
        assert_eq!(st.windows[0].used_percent, 37.5);
        assert_eq!(st.windows[0].resets_at, Some(1_795_672_800));
        assert_eq!(st.windows[0].kind, "weekly");
        assert_eq!(st.note, None);
    }

    #[test]
    fn grok_web_reads_a_response_with_nothing_used_yet() {
        // proto3 leaves a 0.0 float out of the message; the period is still
        // there, so this is "nothing used", not "cannot read".
        let mut config = Vec::new();
        config.extend(field_len(5, &field_varint(1, 1_795_672_800)));
        let body = frame(0, &field_len(1, &config));
        let st = grok_from_web(&json!({"b64": base64(&body)}), 1_795_200_000);
        assert_eq!(st.state, State::Connected);
        assert_eq!(st.windows[0].used_percent, 0.0);
    }

    #[test]
    fn grok_web_tells_a_signed_out_session_from_a_changed_api() {
        // The page itself saw the 401/403: signed out.
        let st = grok_from_web(&json!({"auth": false}), 0);
        assert_eq!(st.state, State::Expired);

        // The status only inside the trailer frame — which is how a webview
        // learns it, since trailers are not readable as headers.
        let mut refused = Vec::new();
        refused.extend(frame(0x80, b"grpc-status:16\r\n"));
        let st = grok_from_web(&json!({"b64": base64(&refused), "grpc": "0"}), 0);
        assert_eq!(st.state, State::Expired);
        assert!(st.note.unwrap().contains("sign-in"));

        // A server-side failure is not the account's either: retried shortly.
        let mut broken = Vec::new();
        broken.extend(frame(0x80, b"grpc-status:13\r\n"));
        let st = grok_from_web(&json!({"b64": base64(&broken), "grpc": "0"}), 0);
        assert_eq!(st.state, State::Unavailable);

        // JSON where protobuf used to be: the API moved, and that must never
        // read as "not connected".
        let body = br#"{"error":{"code":404,"message":"Not Found"}}"#;
        let st = grok_from_web(&json!({"b64": base64(body), "grpc": "0"}), 0);
        assert_eq!(st.state, State::Changed);
        assert!(st.note.unwrap().contains("API has probably changed"));

        // A 200 carrying nothing at all: retryable, not an API change.
        let st = grok_from_web(&json!({"b64": "", "grpc": "0"}), 0);
        assert_eq!(st.state, State::Unavailable);
        assert!(st.note.unwrap().contains("empty body"));

        // The request never got an answer.
        let st = grok_from_web(&json!({"error": "HTTP 502"}), 0);
        assert_eq!(st.state, State::Unavailable);
    }

    #[test]
    fn grok_web_calls_moved_fields_a_changed_api() {
        // A message that parses, but with the numbers in other fields: the
        // shape changed under us.
        let config = field_float(3, 42.0);
        let body = frame(0, &field_len(1, &config));
        let st = grok_from_web(&json!({"b64": base64(&body)}), 1_795_200_000);
        assert_eq!(st.state, State::Changed);

        // Bytes that are not protobuf at all.
        let st = grok_from_web(&json!({"b64": base64(b"<html>nope</html>")}), 0);
        assert_eq!(st.state, State::Changed);
    }

    #[test]
    fn grok_credits_keeps_good_frames_before_a_truncated_one() {
        // A body cut off mid-frame after a complete data frame: what was read
        // still holds the numbers, so the read must not fall back to scanning
        // the raw bytes as one message.
        let mut body = grok_credits_response(37.5, Some(1_795_672_800));
        body.extend([0x00, 0x00, 0x00, 0x00, 0x28]);
        match read_grok_credits(&body, 1_795_200_000) {
            GrokCredits::Quota(w) => {
                assert_eq!(w.used_percent, 37.5);
                assert_eq!(w.resets_at, Some(1_795_672_800));
            }
            other => panic!("a truncated tail must not cost the data frame: {other:?}"),
        }

        // The same body with nothing complete in it is still unreadable, not
        // silently empty: the first bytes are a cut frame header.
        assert!(matches!(
            read_grok_credits(&[0x00, 0x00, 0x00, 0x00, 0x28], 0),
            GrokCredits::Unreadable
        ));
    }

    #[test]
    fn grok_credits_reads_a_bare_message_and_an_empty_envelope() {
        // Older captures are a bare message with no gRPC-web frames.
        let mut config = field_float(1, 12.5);
        config.extend(field_len(5, &field_varint(1, 1_795_672_800)));
        let bare = field_len(1, &config);
        match read_grok_credits(&bare, 1_795_200_000) {
            GrokCredits::Quota(w) => assert_eq!(w.used_percent, 12.5),
            other => panic!("a bare message should read: {other:?}"),
        }
        // A framed answer with no data frame in it.
        match read_grok_credits(&frame(0x80, b"grpc-status:0\r\n"), 0) {
            GrokCredits::Empty => {}
            other => panic!("an empty envelope is empty, not unreadable: {other:?}"),
        }
    }

    #[test]
    fn grok_payload() {
        let v = json!({
            "config": {"creditUsagePercent": 57.5},
            "currentPeriod": {"start": "2026-02-01T00:00:00Z", "end": "2026-02-08T00:00:00Z"}
        });
        let w = parse_grok(&v);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, "weekly");
        assert_eq!(w[0].used_percent, 57.5);
        assert!(parse_grok(&json!({})).is_empty());
    }

    #[test]
    fn grok_build_legacy_monthly_credits() {
        let mut v = json!({"config": {
            "monthlyLimit": {"val": 2000}, "used": {"val": 80},
            "billingPeriodStart": "2026-02-01T00:00:00Z",
            "billingPeriodEnd": "2026-03-01T00:00:00Z"
        }});
        let w = parse_grok(&v);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, "monthly");
        assert_eq!(w[0].used_percent, 4.0);
        assert_eq!(w[0].window_seconds, Some(28 * 86_400));
        assert_eq!(w[0].resets_at, parse_rfc3339("2026-03-01T00:00:00Z"));

        // Proto3 may omit a zero-valued Cent.val.
        v["config"]["used"] = json!({});
        assert_eq!(parse_grok(&v)[0].used_percent, 0.0);
        v["config"]["monthlyLimit"] = json!({"val": 0});
        assert!(parse_grok(&v).is_empty());
    }

    #[test]
    fn grok_build_infers_a_month_from_an_untyped_nested_period() {
        let v = json!({"config": {
            "creditUsagePercent": 25,
            "currentPeriod": {"start": "2026-12-01T00:00:00Z", "end": "2027-01-01T00:00:00Z"}
        }});
        let w = parse_grok(&v);
        assert_eq!(w[0].kind, "monthly");
        assert_eq!(w[0].window_seconds, Some(31 * 86_400));
        assert_eq!(w[0].resets_at, parse_rfc3339("2027-01-01T00:00:00Z"));
    }

    #[test]
    fn grok_build_nested_period_takes_precedence() {
        let mut v = json!({"config": {
            "creditUsagePercent": 12.5,
            "currentPeriod": {"type": "USAGE_PERIOD_TYPE_MONTHLY", "end": 1800000000},
            "monthlyLimit": {"val": 100}, "used": {"val": 90},
            "billingPeriodEnd": 1790000000
        }});
        let w = parse_grok(&v);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, "monthly");
        assert_eq!(w[0].used_percent, 12.5);
        assert_eq!(w[0].resets_at, Some(1800000000));
        assert_eq!(w[0].window_seconds, None);

        v["config"]["currentPeriod"]["type"] = json!("USAGE_PERIOD_TYPE_WEEKLY");
        assert_eq!(parse_grok(&v)[0].kind, "weekly");
    }
}
