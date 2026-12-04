//! Secret redaction for memory notes before indexing or sharing.

use regex::{Captures, Regex};
use std::borrow::Cow;
use std::sync::OnceLock;

const REDACTED: &str = "[REDACTED]";

struct BuiltinPatterns {
    pem_key: Regex,
    auth_header: Regex,
    cred_url: Regex,
    provider_tokens: Regex,
    env_secret_quoted: Regex,
    env_secret_unquoted: Regex,
}

fn builtins() -> &'static BuiltinPatterns {
    static PATTERNS: OnceLock<BuiltinPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| BuiltinPatterns {
        pem_key: Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("valid PEM regex"),
        auth_header: Regex::new(
            r#"(?i)(["']?authorization["']?\s*:\s*["']?(?:bearer|basic)\s+)([^\s'"\n]+)"#,
        )
        .expect("valid authorization header regex"),
        cred_url: Regex::new(
            r"((?:postgres(?:ql)?|mysql|mariadb|redis|mongodb(?:\+srv)?|amqp|https?)://[^/\s:@]+:)([^@\s/]+)(@)",
        )
        .expect("valid credentialed URL regex"),
        provider_tokens: Regex::new(
            r"\b(?:sk-ant-[A-Za-z0-9_-]{16,}|sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AIza[0-9A-Za-z_-]{30,}|xox[baprs]-[0-9A-Za-z-]{10,}|AKIA[0-9A-Z]{16})",
        )
        .expect("valid provider token regex"),
        env_secret_quoted: Regex::new(
            r#"(?i)\b([A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|PRIVATE_KEY|PASSWORD|PASSWD|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN)['"]?\s*[:=]\s*)(['"])([^\n'"]{8,})(['"])"#,
        )
        .expect("valid quoted env secret regex"),
        env_secret_unquoted: Regex::new(
            r#"(?i)\b([A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|PRIVATE_KEY|PASSWORD|PASSWD|AUTH_TOKEN|ACCESS_TOKEN|REFRESH_TOKEN)\s*=\s*)(\[REDACTED\]|[^\s'"\n;,)}\]]{8,})"#,
        )
        .expect("valid unquoted env secret regex"),
    })
}

/// Redacts sensitive credentials and user-configured secret patterns from text.
#[derive(Clone, Debug)]
pub struct Scrubber {
    extra: Vec<Regex>,
}

impl Scrubber {
    /// Builds a scrubber with built-in secret rules plus any valid non-empty `extra_patterns`.
    pub fn new(extra_patterns: &[String]) -> Self {
        let _ = builtins();
        let extra = extra_patterns
            .iter()
            .filter(|p| !p.trim().is_empty())
            .filter_map(|p| Regex::new(p).ok())
            // Skip degenerate patterns that match the empty string so every character isn't rewritten.
            .filter(|re| !re.is_match(""))
            .collect();
        Self { extra }
    }

    /// Replaces detected secrets with `[REDACTED]` and returns `(redacted_text, replacement_count)`.
    pub fn redact(&self, text: &str) -> (String, usize) {
        let p = builtins();
        let mut count = 0usize;
        let mut cur: Cow<'_, str> = Cow::Borrowed(text);

        // 1. PEM private key blocks first so multiline base64 cannot trigger inner token rules.
        cur = replace_whole(cur, &p.pem_key, &mut count);

        // 2. Authorization headers before provider tokens so `Bearer sk-...` counts once.
        cur = replace_with_count(cur, &p.auth_header, |caps| {
            if &caps[2] == REDACTED {
                None
            } else {
                Some(format!("{}{}", &caps[1], REDACTED))
            }
        }, &mut count);

        // 3. Credentialed URLs before env/provider rules.
        cur = replace_with_count(cur, &p.cred_url, |caps| {
            if &caps[2] == REDACTED {
                None
            } else {
                Some(format!("{}{}{}", &caps[1], REDACTED, &caps[3]))
            }
        }, &mut count);

        // 4. Provider API keys and tokens.
        cur = replace_whole(cur, &p.provider_tokens, &mut count);

        // 5a. Quoted env/config secrets (supports multi-word values), keeping matching quotes.
        cur = replace_with_count(cur, &p.env_secret_quoted, |caps| {
            let open_q = &caps[2];
            let val = &caps[3];
            let close_q = &caps[4];
            if open_q != close_q || is_placeholder(val.trim()) {
                None
            } else {
                Some(format!("{}{}{}{}", &caps[1], open_q, REDACTED, close_q))
            }
        }, &mut count);

        // 5b. Unquoted `KEY=value` secrets, skipping placeholders and code-like identifiers.
        cur = replace_with_count(cur, &p.env_secret_unquoted, |caps| {
            let val = &caps[2];
            if is_placeholder(val) || is_code_like(val) {
                None
            } else {
                Some(format!("{}{}", &caps[1], REDACTED))
            }
        }, &mut count);

        // 6. User extra patterns.
        for re in &self.extra {
            cur = replace_whole(cur, re, &mut count);
        }

        (cur.into_owned(), count)
    }
}

fn is_placeholder(val: &str) -> bool {
    val == REDACTED || val.starts_with('$') || (val.starts_with('<') && val.ends_with('>'))
}

fn is_code_like(val: &str) -> bool {
    val.starts_with("Option<")
        || val == "String"
        || val.starts_with("String::")
        || val.starts_with("Vec<")
        || val.starts_with("self.")
        || val.starts_with("cfg.")
}

fn replace_whole<'a>(input: Cow<'a, str>, re: &Regex, count: &mut usize) -> Cow<'a, str> {
    replace_with_count(input, re, |caps| {
        if &caps[0] == REDACTED {
            None
        } else {
            Some(REDACTED.to_string())
        }
    }, count)
}

fn replace_with_count<'a, F>(
    input: Cow<'a, str>,
    re: &Regex,
    mut build: F,
    count: &mut usize,
) -> Cow<'a, str>
where
    F: FnMut(&Captures<'_>) -> Option<String>,
{
    let mut local_hits = 0usize;
    let replaced = re.replace_all(&input, |caps: &Captures<'_>| {
        if let Some(out) = build(caps) {
            local_hits += 1;
            out
        } else {
            caps[0].to_string()
        }
    });
    if local_hits == 0 {
        return input;
    }
    *count += local_hits;
    Cow::Owned(replaced.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_pem_private_key_block() {
        let scrubber = Scrubber::new(&[]);
        let input = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nabcdef123456\nxyz987654\n-----END OPENSSH PRIVATE KEY-----\nafter\n";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 1);
        assert_eq!(out, "before\n[REDACTED]\nafter\n");
    }

    #[test]
    fn redacts_provider_tokens() {
        let scrubber = Scrubber::new(&[]);
        let samples = [
            ("openai", "key=sk-1234567890abcdef1234"),
            ("anthropic", "token=sk-ant-api03-abcdef1234567890"),
            ("github", "ghp_1234567890abcdefghij1234"),
            ("github_pat", "github_pat_1234567890_abcdefghij"),
            ("google", "AIzaSyD-1234567890abcdefgHIJKLMN_opqr"),
            ("slack", "xoxb-1234567890-abcdefg"),
            ("aws", "AKIAIOSFODNN7EXAMPLE"),
        ];
        for (label, s) in samples {
            let (out, n) = scrubber.redact(s);
            assert_eq!(n, 1, "expected 1 replacement for {label}: {out}");
            assert!(out.contains("[REDACTED]"), "missing redaction for {label}: {out}");
            assert!(!out.contains("EXAMPLE") && !out.contains("abcdef"), "leaked secret for {label}: {out}");
        }
    }

    #[test]
    fn redacts_authorization_headers_preserving_scheme() {
        let scrubber = Scrubber::new(&[]);
        let input = "\
Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig
authorization: basic dXNlcjpwYXNz
{\"Authorization\": \"Bearer eyJhbGciOiJIUzI1NiJ9.json.sig\"}
'authorization': 'Basic dXNlcjpwYXNz'
";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 4);
        assert_eq!(
            out,
            "\
Authorization: Bearer [REDACTED]
authorization: basic [REDACTED]
{\"Authorization\": \"Bearer [REDACTED]\"}
'authorization': 'Basic [REDACTED]'
"
        );
        let (twice, n2) = scrubber.redact(&out);
        assert_eq!(n2, 0);
        assert_eq!(twice, out);
    }

    #[test]
    fn redacts_credentialed_urls_across_schemes() {
        let scrubber = Scrubber::new(&[]);
        let input = "\
postgres://alice:s3cr3tPass@db.internal:5432/app
postgresql://bob:p4ssw0rd@localhost/db
redis://default:redisPass99@cache:6379
mongodb+srv://admin:mongoSecret@cluster.example.net/prod
https://ci:gh_token_here@github.com/org/repo.git
";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 5);
        assert!(out.contains("postgres://alice:[REDACTED]@db.internal:5432/app"));
        assert!(out.contains("postgresql://bob:[REDACTED]@localhost/db"));
        assert!(out.contains("redis://default:[REDACTED]@cache:6379"));
        assert!(out.contains("mongodb+srv://admin:[REDACTED]@cluster.example.net/prod"));
        assert!(out.contains("https://ci:[REDACTED]@github.com/org/repo.git"));
    }

    #[test]
    fn redacts_env_secrets_and_preserves_placeholders() {
        let scrubber = Scrubber::new(&[]);
        let input = "\
DB_PASSWORD=super_secret_pw
DB_PASSWORD=\"my super secret\"
MY_API_KEY=\"custom_token_value\"
REFRESH_TOKEN: 'refresh_987654321'
{\"api_key\": \"json_secret_value\"}
DB_PASSWORD=$API_KEY_VALUE
DB_PASSWORD=${DB_PASSWORD}
DB_PASSWORD=<your-secret-token>
DB_PASSWORD=\"$QUOTED_VAR\"
DB_PASSWORD=\"<your secret>\"
DB_PASSWORD=[REDACTED]
";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 5);
        assert!(out.contains("DB_PASSWORD=[REDACTED]\n"));
        assert!(out.contains("DB_PASSWORD=\"[REDACTED]\"\n"));
        assert!(out.contains("MY_API_KEY=\"[REDACTED]\"\n"));
        assert!(out.contains("REFRESH_TOKEN: '[REDACTED]'\n"));
        assert!(out.contains("{\"api_key\": \"[REDACTED]\"}\n"));
        assert!(out.contains("DB_PASSWORD=$API_KEY_VALUE\n"));
        assert!(out.contains("DB_PASSWORD=${DB_PASSWORD}\n"));
        assert!(out.contains("DB_PASSWORD=<your-secret-token>\n"));
        assert!(out.contains("DB_PASSWORD=\"$QUOTED_VAR\"\n"));
        assert!(out.contains("DB_PASSWORD=\"<your secret>\"\n"));
        assert!(out.contains("DB_PASSWORD=[REDACTED]\n"));

        let (twice, n2) = scrubber.redact(&out);
        assert_eq!(n2, 0);
        assert_eq!(twice, out);
    }

    #[test]
    fn applies_valid_extra_patterns_and_ignores_invalid_ones() {
        let scrubber = Scrubber::new(&[
            "[unclosed".to_string(),
            "".to_string(),
            "a*".to_string(),
            r"CUSTOM_[A-Z0-9]{8}".to_string(),
        ]);
        let input = "token=CUSTOM_AB12CD34 normal=ok";
        let (out, n) = scrubber.redact(input);
        assert_eq!(n, 1);
        assert_eq!(out, "token=[REDACTED] normal=ok");
    }

    #[test]
    fn leaves_clean_code_and_paths_untouched_and_is_idempotent() {
        let scrubber = Scrubber::new(&[]);
        let clean = "\
use std::path::PathBuf;
// path: /workspace/frag/src/memory/task-implementation-plan.md
// flask-application-configuration / disk-partition-manager
let url = \"https://example.com/docs/guide\";
let api_key_name = \"OPENAI_API_KEY\";
struct AuthCfg { api_key: Option<String>, password: String }
let s = AuthCfg { api_key: Option<String>, password: cfg.password };
let p1 = password = cfg.password;
let p2 = api_key = self.api_key;
let p3 = access_token = Option<String>;
let p4 = secret_key = Vec<String>;
";
        let (out, n) = scrubber.redact(clean);
        assert_eq!(n, 0);
        assert_eq!(out, clean);

        let (once, n1) = scrubber.redact("Authorization: Bearer sk-1234567890abcdef1234");
        assert_eq!(n1, 1);
        let (twice, n2) = scrubber.redact(&once);
        assert_eq!(n2, 0);
        assert_eq!(twice, once);

        let (env_tok, n3) = scrubber.redact("DB_PASSWORD=sk-1234567890abcdef1234");
        assert_eq!(n3, 1);
        assert_eq!(env_tok, "DB_PASSWORD=[REDACTED]");
        let (env_tok2, n4) = scrubber.redact(&env_tok);
        assert_eq!(n4, 0);
        assert_eq!(env_tok2, env_tok);
    }
}
