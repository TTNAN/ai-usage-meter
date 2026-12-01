//! GitHub Copilot: the GitHub OAuth token, the subscription request and its
//! parse.

use super::*;

// matters is `premium_interactions`; `chat` only exists on some plans.

pub(super) const COPILOT_LABEL: &str = "Copilot";

fn github_config_dir() -> Option<PathBuf> {
    env_nonempty("GH_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".config").join("gh")))
}

/// Where a GitHub OAuth token may already be sitting, most likely first.
fn copilot_token_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = github_config_dir() {
        paths.push(dir.join("hosts.yml"));
    }
    if cfg!(windows) {
        if let Some(appdata) = env_nonempty("APPDATA") {
            paths.push(PathBuf::from(appdata).join("GitHub CLI").join("hosts.yml"));
        }
        if let Some(local) = env_nonempty("LOCALAPPDATA") {
            paths.push(
                PathBuf::from(local)
                    .join("github-copilot")
                    .join("hosts.json"),
            );
        }
    } else if let Some(home) = home_dir() {
        paths.push(home.join(".config/github-copilot/hosts.json"));
        paths.push(home.join(".config/github-copilot/apps.json"));
        paths.push(home.join("Library/Application Support/github-copilot/hosts.json"));
    }
    paths
}

/// `oauth_token: ghp_…` from the `github.com:` block of a `gh` hosts.yml
/// (quotes optional). Other hosts, such as a GitHub Enterprise server, are
/// skipped: their token must never be sent to api.github.com.
/// The value after `key:` on one line: a quoted value up to its closing quote,
/// otherwise up to a trailing ` # comment`.
fn yaml_value(rest: &str) -> String {
    let rest = rest.trim();
    for q in ['"', '\''] {
        if let Some(inner) = rest.strip_prefix(q) {
            return match inner.find(q) {
                Some(end) => inner[..end].trim().to_string(),
                None => inner.trim().to_string(),
            };
        }
    }
    let cut = rest
        .char_indices()
        .find(|&(i, c)| c == '#' && (i == 0 || rest[..i].ends_with(char::is_whitespace)))
        .map_or(rest.len(), |(i, _)| i);
    rest[..cut].trim().to_string()
}

fn yaml_oauth_token(text: &str) -> Option<String> {
    let mut in_github_com = false;
    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = raw.len() != trimmed.len();
        if !indented {
            // A new top-level key: a host name such as `github.com:`.
            let key = trimmed
                .trim_end()
                .trim_end_matches(':')
                .trim_matches(['"', '\'']);
            in_github_com = trimmed.trim_end().ends_with(':') && key == "github.com";
            continue;
        }
        if !in_github_com {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("oauth_token:") {
            let token = yaml_value(rest);
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

/// The token of the `github.com` entry in a Copilot `hosts.json` / `apps.json`.
/// Keys look like `github.com` or `github.com:<app id>`; any other host is
/// ignored.
fn json_oauth_token(v: &serde_json::Value) -> Option<String> {
    let map = v.as_object()?;
    map.iter()
        .filter(|(host, _)| *host == "github.com" || host.starts_with("github.com:"))
        .find_map(|(_, entry)| find_string(entry, &["oauth_token"]).map(str::to_string))
}

/// Every token source that has one, most likely first and without repeats.
/// A source can hold a token that is valid but not for Copilot (a personal
/// `GH_TOKEN` is the usual one), so the caller tries them in turn.
fn copilot_tokens() -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut add = |t: String| {
        if !tokens.contains(&t) {
            tokens.push(t);
        }
    };
    if let Some(t) = env_nonempty("GH_TOKEN") {
        add(t);
    }
    if let Some(t) = env_nonempty("GITHUB_TOKEN") {
        add(t);
    }
    for path in copilot_token_paths() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.ends_with(".yml") || name.ends_with(".yaml") {
            if let Some(t) = fs::read_to_string(&path)
                .ok()
                .and_then(|s| yaml_oauth_token(&s))
            {
                add(t);
            }
        } else if let Some(t) = read_json_file(&path).and_then(|v| json_oauth_token(&v)) {
            add(t);
        }
    }
    // Last resort: ask the CLI, but never wait on it for long. New `gh`
    // versions keep the token in the system keychain, so this is often the
    // only place it is.
    if let Some(t) = gh_cli_token() {
        add(t);
    }
    tokens
}

/// Where `gh` may live. An app started from Finder or the Start menu gets a
/// short PATH without Homebrew, so the usual install folders are tried too.
fn gh_candidates() -> Vec<String> {
    let mut v = vec!["gh".to_string()];
    for dir in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/home/linuxbrew/.linuxbrew/bin",
        "C:\\Program Files\\GitHub CLI",
    ] {
        let exe = if cfg!(windows) { "gh.exe" } else { "gh" };
        let path = std::path::Path::new(dir).join(exe);
        if path.is_file() {
            v.push(path.to_string_lossy().into_owned());
        }
    }
    v
}

fn gh_cli_token() -> Option<String> {
    gh_candidates().into_iter().find_map(|gh| {
        run_with_timeout(
            &gh,
            &["auth", "token", "--hostname", "github.com"],
            Duration::from_secs(4),
        )
    })
}

/// What the row says when Copilot answered, but in a shape this app cannot
/// read: the app is behind, not the login.
const COPILOT_SHAPE_NOTE: &str =
    "Copilot answered in a format this app doesn't recognise — its API has probably changed.";

fn copilot_request(token: &str) -> Result<serde_json::Value, HttpError> {
    http_get_json(
        "https://api.github.com/copilot_internal/user",
        &[
            ("Authorization", format!("Bearer {token}")),
            ("Accept", "application/json".to_string()),
            ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        ],
    )
}

pub fn fetch_copilot() -> ServiceStatus {
    let base = ServiceStatus::new("copilot", COPILOT_LABEL, State::NotConnected);
    let tokens = copilot_tokens();
    if tokens.is_empty() {
        return base
            .with_note("Sign in with the GitHub CLI (run `gh auth login`) or the Copilot CLI.");
    }
    // A 401 only means this token is not the one: try the next source, and
    // call the login expired only when every token was refused.
    let mut result = None;
    for token in &tokens {
        match copilot_request(token) {
            Err(HttpError::Auth(_)) => continue,
            other => {
                result = Some(other);
                break;
            }
        }
    }
    let v = match result {
        None => {
            return ServiceStatus {
                state: State::Expired,
                ..base
            }
            .with_note("Login expired — run `gh auth login` again.")
        }
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return ServiceStatus {
                state: State::Unavailable,
                ..base
            }
            .with_note(format!("Couldn't reach Copilot ({}).", e.describe()))
        }
    };
    let plan = v
        .get("copilot_plan")
        .and_then(|p| p.as_str())
        .filter(|p| !p.is_empty())
        .map(title_case);
    if copilot_subscription_ended(&v) {
        return ServiceStatus {
            state: State::Expired,
            plan,
            ..base
        }
        .with_note("Your Copilot subscription has ended — resubscribe to see usage.");
    }
    let resets_at = as_timestamp(v.get("quota_reset_date_utc"));
    let windows = parse_copilot(&v, resets_at);
    if windows.is_empty() {
        return ServiceStatus {
            state: State::Changed,
            plan,
            ..base
        }
        .with_note(COPILOT_SHAPE_NOTE);
    }
    ServiceStatus {
        state: State::Connected,
        plan,
        windows,
        ..base
    }
}

fn copilot_subscription_ended(v: &serde_json::Value) -> bool {
    v.get("access_type_sku").and_then(|s| s.as_str()) == Some("subscription_ended")
}

fn parse_copilot(v: &serde_json::Value, resets_at: Option<i64>) -> Vec<UsageWindow> {
    let Some(snapshots) = v.get("quota_snapshots").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let unlimited = |s: &serde_json::Value| s.get("unlimited").and_then(as_bool).unwrap_or(false);
    // A plan with no cap at all still has a row; it is simply never used up.
    if !snapshots.is_empty() && snapshots.values().all(unlimited) {
        return vec![UsageWindow {
            kind: "premium",
            used_percent: 0.0,
            resets_at,
            window_seconds: None,
        }];
    }
    let window = |kind: &'static str, remaining: f64| UsageWindow {
        kind,
        used_percent: (100.0 - remaining).clamp(0.0, 100.0),
        resets_at,
        window_seconds: None,
    };
    let mut windows = Vec::new();
    if let Some(p) = snapshots
        .get("premium_interactions")
        .filter(|p| !unlimited(p))
    {
        if let Some(remaining) = as_f64(p.get("percent_remaining")) {
            windows.push(window("premium", remaining));
        }
    }
    if let Some(c) = snapshots.get("chat").filter(|c| !unlimited(c)) {
        let has_quota = c.get("has_quota").and_then(as_bool).unwrap_or(false);
        if has_quota {
            if let Some(remaining) = as_f64(c.get("percent_remaining")) {
                windows.push(window("chat", remaining));
            }
        }
    }
    windows
}

// ------------------------------------------------------------------- mock

/// Demo data for screenshots, local testing and CI smoke tests only.

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ------------------------------------------------------------ Copilot
    #[test]
    fn copilot_premium_and_chat() {
        let v = json!({
            "copilot_plan": "individual",
            "quota_reset_date_utc": "2026-12-01T00:00:00.000Z",
            "quota_snapshots": {
                "chat": {"unlimited": false, "has_quota": true, "percent_remaining": 77.0},
                "completions": {"unlimited": true, "has_quota": false, "percent_remaining": 100.0},
                "premium_interactions": {"unlimited": false, "has_quota": true, "percent_remaining": 8.4}
            }
        });
        let resets = as_timestamp(v.get("quota_reset_date_utc"));
        assert_eq!(resets, parse_rfc3339("2026-12-01T00:00:00Z"));
        let w = parse_copilot(&v, resets);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].kind, "premium");
        assert!((w[0].used_percent - 91.6).abs() < 1e-9);
        assert_eq!(w[0].resets_at, resets);
        assert_eq!(w[1].kind, "chat");
        assert_eq!(w[1].used_percent, 23.0);
    }

    #[test]
    fn copilot_unlimited_and_quiet_chat() {
        // Chat unlimited is not a number to show; premium carries the row.
        let v = json!({"quota_snapshots": {
            "chat": {"unlimited": true, "has_quota": false, "percent_remaining": 100.0},
            "premium_interactions": {"unlimited": false, "has_quota": true, "percent_remaining": 40.0}
        }});
        let w = parse_copilot(&v, None);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, "premium");
        assert_eq!(w[0].used_percent, 60.0);
        // A plan with nothing finite anywhere is simply unused.
        let v = json!({"quota_snapshots": {
            "chat": {"unlimited": true, "percent_remaining": 100.0},
            "premium_interactions": {"unlimited": true, "percent_remaining": 100.0}
        }});
        let w = parse_copilot(&v, Some(1_800_000_000));
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].kind, "premium");
        assert_eq!(w[0].used_percent, 0.0);
        assert_eq!(w[0].resets_at, Some(1_800_000_000));
        // Chat without a quota, and a payload with no snapshots at all.
        let v = json!({"quota_snapshots": {"chat": {"unlimited": false, "has_quota": false, "percent_remaining": 100.0}}});
        assert!(parse_copilot(&v, None).is_empty());
        assert!(parse_copilot(&json!({}), None).is_empty());
    }

    #[test]
    fn copilot_subscription_state() {
        assert!(copilot_subscription_ended(
            &json!({"access_type_sku": "subscription_ended"})
        ));
        assert!(!copilot_subscription_ended(
            &json!({"access_type_sku": "copilot_standalone_seat_quota"})
        ));
        assert!(!copilot_subscription_ended(&json!({})));
    }

    #[test]
    fn gh_hosts_yml_token() {
        let text =
            "github.com:\n    user: caesar\n    oauth_token: gho_abc123\n    git_protocol: https\n";
        assert_eq!(yaml_oauth_token(text).as_deref(), Some("gho_abc123"));
        let quoted = "github.com:\n    oauth_token: \"ghp_q q\"\n";
        assert_eq!(yaml_oauth_token(quoted).as_deref(), Some("ghp_q q"));
        assert_eq!(yaml_oauth_token("github.com:\n    user: nobody\n"), None);
        // A trailing comment is not part of the token; a # inside is.
        assert_eq!(
            yaml_oauth_token("github.com:\n    oauth_token: gho_c # work\n").as_deref(),
            Some("gho_c")
        );
        assert_eq!(
            yaml_oauth_token("github.com:\n    oauth_token: \"gho_c\" # work\n").as_deref(),
            Some("gho_c")
        );
        assert_eq!(
            yaml_oauth_token("github.com:\n    oauth_token: gho_a#b\n").as_deref(),
            Some("gho_a#b")
        );
        assert_eq!(yaml_oauth_token("github.com:\n    oauth_token:   \n"), None);
    }

    #[test]
    fn gh_hosts_yml_ignores_other_hosts() {
        // An enterprise host listed first must never win.
        let text = "ghe.corp.example:\n    user: me\n    oauth_token: gho_enterprise\ngithub.com:\n    user: me\n    oauth_token: gho_public\n";
        assert_eq!(yaml_oauth_token(text).as_deref(), Some("gho_public"));
        // Only an enterprise host: nothing is returned.
        let only_ghe = "ghe.corp.example:\n    oauth_token: gho_enterprise\n";
        assert_eq!(yaml_oauth_token(only_ghe), None);
        // A block after github.com does not leak into it.
        let after =
            "github.com:\n    user: me\nghe.corp.example:\n    oauth_token: gho_enterprise\n";
        assert_eq!(yaml_oauth_token(after), None);
        // Newer multi-account layout keeps the token under the host block.
        let multi = "github.com:\n    users:\n        me:\n            oauth_token: gho_multi\n    user: me\n";
        assert_eq!(yaml_oauth_token(multi).as_deref(), Some("gho_multi"));
    }

    #[test]
    fn copilot_hosts_json_is_host_scoped() {
        let v = json!({
            "ghe.corp.example": {"user": "me", "oauth_token": "gho_enterprise"},
            "github.com:Iv1.abc": {"user": "me", "oauth_token": "gho_public"}
        });
        assert_eq!(json_oauth_token(&v).as_deref(), Some("gho_public"));
        let only_ghe = json!({"ghe.corp.example": {"oauth_token": "gho_enterprise"}});
        assert_eq!(json_oauth_token(&only_ghe), None);
        assert_eq!(
            json_oauth_token(&json!({"github.com": {"oauth_token": "gho_x"}})).as_deref(),
            Some("gho_x")
        );
    }
}
