//! Claude: the Claude Code OAuth token, the usage request and its parse.

use super::*;

// ----------------------------------------------------------------- Claude

fn claude_config_dir() -> Option<PathBuf> {
    env_nonempty("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".claude")))
}

/// Claude Code keeps its OAuth credentials in the macOS Keychain; on Linux
/// and Windows they live in `~/.claude/.credentials.json`.
fn claude_credentials() -> Option<serde_json::Value> {
    #[cfg(target_os = "macos")]
    {
        // A locked Keychain can wait for a password prompt forever; never let
        // that stall the whole poll. On timeout fall through to the file.
        if let Some(text) = run_with_timeout(
            "/usr/bin/security",
            &[
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-w",
            ],
            Duration::from_secs(4),
        ) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim()) {
                return Some(v);
            }
        }
    }
    read_json_file(&claude_config_dir()?.join(".credentials.json"))
}

pub fn fetch_claude() -> ServiceStatus {
    let base = ServiceStatus::new("claude", "Claude", State::NotConnected);

    let (token, plan) = if let Some(t) = env_nonempty("CLAUDE_CODE_OAUTH_TOKEN") {
        (t, None)
    } else {
        let Some(creds) = claude_credentials() else {
            return base.with_note("Sign in to Claude Code once (run `claude`).");
        };
        let oauth = creds.get("claudeAiOauth").unwrap_or(&creds);
        let token = oauth
            .get("accessToken")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| find_string(&creds, &["accessToken", "access_token"]).map(str::to_string));
        let Some(token) = token else {
            return base.with_note("Sign in to Claude Code once (run `claude`).");
        };
        let plan = oauth
            .get("subscriptionType")
            .and_then(|v| v.as_str())
            .map(title_case);
        (token, plan)
    };

    let res = http_get_json(
        "https://api.anthropic.com/api/oauth/usage",
        &[
            ("Authorization", format!("Bearer {token}")),
            ("anthropic-beta", "oauth-2025-04-20".to_string()),
        ],
    );
    let v = match res {
        Ok(v) => v,
        Err(HttpError::Auth(_)) => {
            return ServiceStatus {
                state: State::Expired,
                plan,
                ..base
            }
            .with_note("Login expired — open Claude Code once to refresh it.")
        }
        Err(e) => {
            return ServiceStatus {
                state: State::Unavailable,
                plan,
                ..base
            }
            .with_note(format!("Couldn't reach Claude ({}).", e.describe()))
        }
    };
    let windows = parse_claude(&v);
    if windows.is_empty() {
        return ServiceStatus {
            state: State::Changed,
            plan,
            ..base
        }
        .with_note(CLAUDE_WEB_SHAPE_NOTE);
    }
    ServiceStatus {
        state: State::Connected,
        plan,
        windows,
        ..base
    }
}

fn parse_claude(v: &serde_json::Value) -> Vec<UsageWindow> {
    let mut out = Vec::new();
    for (key, kind) in [
        ("five_hour", "session"),
        ("seven_day", "weekly"),
        ("seven_day_opus", "weekly_opus"),
        ("seven_day_sonnet", "weekly_sonnet"),
        ("seven_day_fable", "weekly_fable"),
    ] {
        let Some(w) = v.get(key).filter(|w| !w.is_null()) else {
            continue;
        };
        let Some(used) = as_f64(w.get("utilization")) else {
            continue;
        };
        push_claude_window(&mut out, kind, used, as_timestamp(w.get("resets_at")));
    }
    // Per-model weekly limits now live in `limits[]` (`kind: "weekly_scoped"`,
    // `scope.model`), and the legacy `seven_day_<model>` keys come back null.
    // Max and Ultra's own Fable weekly limit is only reported here. An entry
    // in `limits[]` is the source of truth: it replaces a legacy key's value.
    if let Some(limits) = v.get("limits").and_then(|l| l.as_array()) {
        for l in limits {
            let Some((kind, used)) = scoped_limit(l) else {
                continue;
            };
            out.retain(|w| w.kind != kind);
            push_claude_window(&mut out, kind, used, as_timestamp(l.get("resets_at")));
        }
    }
    out
}

fn push_claude_window(
    out: &mut Vec<UsageWindow>,
    kind: &'static str,
    used: f64,
    resets_at: Option<i64>,
) {
    // Opus / Sonnet windows are noise until they are in use. Fable's is a
    // limit of its own on Max and Ultra, so it is shown even when untouched.
    if matches!(kind, "weekly_opus" | "weekly_sonnet") && used <= 0.0 {
        return;
    }
    out.push(UsageWindow {
        kind,
        used_percent: used.clamp(0.0, 100.0),
        resets_at,
        window_seconds: Some(if kind == "session" {
            5 * 3600
        } else {
            7 * 86_400
        }),
    });
}

/// One `limits[]` entry → (window kind, percent used), for the model-scoped
/// weekly limits this app knows. The model is matched on its stable `id`
/// first, its `display_name` only as a fallback (names get renamed).
fn scoped_limit(l: &serde_json::Value) -> Option<(&'static str, f64)> {
    if l.get("kind").and_then(|k| k.as_str()) != Some("weekly_scoped") {
        return None;
    }
    let model = l.get("scope")?.get("model")?;
    let name_of = |key: &str| {
        model
            .get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let kind = [name_of("id"), name_of("display_name")]
        .iter()
        .find_map(|n| {
            if n.contains("fable") {
                Some("weekly_fable")
            } else if n.contains("opus") {
                Some("weekly_opus")
            } else if n.contains("sonnet") {
                Some("weekly_sonnet")
            } else {
                None
            }
        })?;
    let used = percent_of(l.get("percent").or_else(|| l.get("utilization")))?;
    Some((kind, used))
}

/// A percent sent as a number, a numeric string or "73%".
fn percent_of(v: Option<&serde_json::Value>) -> Option<f64> {
    let v = v?;
    v.as_f64()
        .or_else(|| {
            v.as_str()
                .and_then(|s| s.trim().trim_end_matches('%').trim().parse().ok())
        })
        .filter(|p: &f64| p.is_finite())
}

/// What the row says when claude.ai answered, but in a shape this app cannot
/// read: the app is behind, not the login.
const CLAUDE_WEB_SHAPE_NOTE: &str =
    "claude.ai answered in a format this app doesn't recognise — its API has probably changed.";

/// Report from the claude.ai webview:
/// `{usage: <GET /api/organizations/{org}/usage>, capabilities: [...]}`,
/// `{auth: false}` or `{error: "..."}`.
pub fn claude_from_web(report: &serde_json::Value) -> ServiceStatus {
    let base = ServiceStatus {
        source: "web",
        ..ServiceStatus::new("claude", "Claude", State::NotConnected)
    };
    if web_auth_failed(report) {
        return ServiceStatus {
            state: State::Expired,
            ..base
        }
        .with_note("claude.ai sign-in expired.");
    }
    let Some(usage) = report.get("usage").filter(|u| u.is_object()) else {
        let why = report
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("no data");
        return ServiceStatus {
            state: State::Unavailable,
            ..base
        }
        .with_note(format!("claude.ai: {why}"));
    };
    let caps: Vec<&str> = report
        .get("capabilities")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let plan = if caps.iter().any(|c| c.contains("ultra")) {
        Some("Ultra".to_string())
    } else if caps.iter().any(|c| c.contains("max")) {
        Some("Max".to_string())
    } else if caps.iter().any(|c| c.contains("pro")) {
        Some("Pro".to_string())
    } else if caps.iter().any(|c| c.contains("enterprise")) {
        Some("Enterprise".to_string())
    } else if caps
        .iter()
        .any(|c| c.contains("team") || c.contains("raven"))
    {
        Some("Team".to_string())
    } else {
        None
    };
    let windows = parse_claude(usage);
    if windows.is_empty() {
        // The page answered, but with nothing this app can read as usage: the
        // shape moved, so the login is not the problem.
        return ServiceStatus {
            state: State::Changed,
            plan,
            ..base
        }
        .with_note(CLAUDE_WEB_SHAPE_NOTE);
    }
    ServiceStatus {
        state: State::Connected,
        plan,
        windows,
        ..base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_payload() {
        let v = json!({
            "five_hour": {"utilization": 42.0, "resets_at": "2026-02-08T04:59:59+00:00"},
            "seven_day": {"utilization": 26, "resets_at": "2026-02-10T00:00:00Z"},
            "seven_day_opus": null,
            "seven_day_sonnet": {"utilization": 0, "resets_at": null}
        });
        let w = parse_claude(&v);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].kind, "session");
        assert_eq!(w[0].resets_at, Some(1_770_526_799));
        assert_eq!(w[1].kind, "weekly");
        assert_eq!(w[1].used_percent, 26.0);
    }

    #[test]
    fn claude_web_report() {
        let r = serde_json::json!({
            "capabilities": ["chat", "claude_max"],
            "usage": {
                "five_hour": {"utilization": 42.0, "resets_at": "2026-11-20T10:00:00+00:00"},
                "seven_day": {"utilization": 26.0, "resets_at": "2026-11-24T08:00:00+00:00"},
                "seven_day_opus": null
            }
        });
        let st = claude_from_web(&r);
        assert_eq!(st.state, State::Connected);
        assert_eq!(st.plan.as_deref(), Some("Max"));
        assert_eq!(st.windows.len(), 2);
        assert_eq!(st.source, "web");
        assert_eq!(
            claude_from_web(&serde_json::json!({"auth": false})).state,
            State::Expired
        );
    }

    #[test]
    fn claude_web_calls_an_unreadable_answer_a_changed_api() {
        // Signed in and answered, but the usage object no longer holds the
        // windows this app reads: the login is fine, the app is behind.
        let st = claude_from_web(&json!({
            "capabilities": ["chat"],
            "usage": {"used_something_else": 1}
        }));
        assert_eq!(st.state, State::Changed);
        assert!(st.note.unwrap().contains("API has probably changed"));
    }

    #[test]
    fn claude_fable_weekly_from_limits() {
        // Max / Ultra: legacy per-model keys are null, Fable's own weekly
        // limit is only in limits[]. Fable used up must be the binding window.
        let v = json!({
            "five_hour": {"utilization": 12.0, "resets_at": "2026-12-06T12:00:00Z"},
            "seven_day": {"utilization": 31.0, "resets_at": "2026-12-09T08:00:00Z"},
            "seven_day_opus": null,
            "seven_day_sonnet": null,
            "limits": [
                {"kind": "weekly", "percent": 31},
                {"kind": "weekly_scoped", "percent": 100, "resets_at": "2026-12-09T08:00:00Z",
                 "is_active": true, "scope": {"model": {"id": null, "display_name": "Fable"}}},
                {"kind": "weekly_scoped", "percent": "4%", "resets_at": null,
                 "scope": {"model": {"id": "claude-sonnet", "display_name": "Sonnet only"}}}
            ]
        });
        let w = parse_claude(&v);
        let kinds: Vec<_> = w.iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            ["session", "weekly", "weekly_fable", "weekly_sonnet"]
        );
        let fable = &w[2];
        assert_eq!(fable.used_percent, 100.0);
        assert_eq!(fable.window_seconds, Some(7 * 86_400));
        assert!(fable.resets_at.is_some());
        assert_eq!(w[3].used_percent, 4.0);
        let st = ServiceStatus {
            windows: w,
            ..ServiceStatus::new("claude", "Claude", State::Connected)
        };
        assert_eq!(st.binding_window(None).unwrap().kind, "weekly_fable");
    }

    #[test]
    fn claude_limits_override_legacy_keys_and_keep_untouched_fable() {
        let v = json!({
            "five_hour": {"utilization": 0, "resets_at": null},
            "seven_day": {"utilization": 5, "resets_at": null},
            "seven_day_opus": {"utilization": 10, "resets_at": null},
            "limits": [
                {"kind": "weekly_scoped", "percent": 0,
                 "scope": {"model": {"display_name": "Fable"}}},
                {"kind": "weekly_scoped", "percent": 22.5,
                 "scope": {"model": {"display_name": "Opus"}}},
                {"kind": "something_new", "percent": 99,
                 "scope": {"model": {"display_name": "Fable"}}}
            ]
        });
        let w = parse_claude(&v);
        let fable = w.iter().find(|w| w.kind == "weekly_fable").unwrap();
        assert_eq!(fable.used_percent, 0.0);
        let opus: Vec<_> = w.iter().filter(|w| w.kind == "weekly_opus").collect();
        assert_eq!(opus.len(), 1);
        assert_eq!(opus[0].used_percent, 22.5);
    }

    #[test]
    fn claude_web_names_ultra() {
        let st = claude_from_web(&json!({
            "capabilities": ["chat", "claude_ultra"],
            "usage": {"five_hour": {"utilization": 1, "resets_at": null}}
        }));
        assert_eq!(st.plan.as_deref(), Some("Ultra"));
    }
}
