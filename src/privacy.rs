use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub fn private_name(name: &str) -> bool {
    matches!(
        name,
        "cookies"
            | "cookies.sqlite"
            | "login data"
            | "local state"
            | "web data"
            | "history"
            | "places.sqlite"
            | "logins.json"
            | "key4.db"
            | "user data"
            | "firefox"
            | "bravesoftware"
            | "chromium"
            | "chrome"
            | "edge"
            | "opera software"
            | "wallet.dat"
            | "vault"
            | ".password-store"
            | ".config"
            | ".gnupg"
            | ".secrets"
            | ".terraform"
            | "kubeconfig"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "token.json"
            | ".gitconfig"
            | ".pgpass"
            | ".my.cnf"
            | ".bash_history"
            | ".zsh_history"
            | "consolehost_history.txt"
            | ".claude.json"
            | "service-account.json"
    ) || [
        ".p12",
        ".pfx",
        ".kdbx",
        ".jks",
        ".tfstate",
        ".tfstate.backup",
    ]
    .iter()
    .any(|ext| name.ends_with(ext))
}

// Only high-confidence patterns. Never treat a bare identifier in source as a credential.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----",
    r"|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
    r"|\b(?:sk-(?:ant-|proj-)?|gh[pousr]_|github_pat_|xox[baprs]-)[A-Za-z0-9_-]{20,}",
    r"|\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
    r"|(?i:\bbearer\s+[a-z0-9._~+/-]{12,})",
    r#"|(?i:\b(?:api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|password|secret[_-]?key)["']?\s*[:=]\s*["']?[^\s"';,{}]{8,})"#,
    r"|(?i:\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@)",
)).unwrap()
});

pub fn sensitive(value: &Value, gateway_key: &str) -> bool {
    let hit = |text: &str| {
        (!gateway_key.is_empty() && text.contains(gateway_key)) || SECRET.is_match(text)
    };
    match value {
        Value::String(text) => hit(text),
        Value::Array(items) => items.iter().any(|v| sensitive(v, gateway_key)),
        Value::Object(map) => map.iter().any(|(k, v)| hit(k) || sensitive(v, gateway_key)),
        _ => false,
    }
}

#[test]
fn privacy_result_filter() {
    for sample in [
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "Bearer synthetic-value-0123",
        "sk-proj-12345678901234567890",
        "postgres://user:synthetic@localhost/db",
        r#"{"client_secret":"synthetic-secret"}"#,
        "an exact test-gateway-key",
    ] {
        assert!(sensitive(
            &serde_json::json!([{"text": sample}]),
            "test-gateway-key"
        ));
    }
    assert!(!sensitive(
        &Value::from("fn check(password: &str) -> bool"),
        ""
    ));
}
