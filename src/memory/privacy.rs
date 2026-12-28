//! Secret redaction and dual-gate privacy firewall for memory notes before indexing or sharing.

pub use frag_privacy::*;

/// Whether a note's bytes hold something the scrubber would redact.
pub fn holds_secret(scrubber: &Scrubber, bytes: &[u8]) -> bool {
    scrubber.redact(&String::from_utf8_lossy(bytes)).1 > 0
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
