//! Central embedding client supporting Ollama `/api/embed` and OpenAI-compatible
//! `/v1/embeddings` endpoints, with graceful fallback when unconfigured or unreachable.

use crate::model::EmbedderStatus;
use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::warn;

const EMBED_TIMEOUT_SECS: u64 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmbedProtocol {
    Ollama,
    OpenAi,
}

#[derive(Clone, Debug)]
struct EmbedClient {
    http: Client,
    endpoint: String,
    protocol: EmbedProtocol,
    api_key: Option<String>,
}

/// Optional central embedder shared by workspace search and note indexing.
#[derive(Clone, Debug)]
pub struct Embedder {
    client: Option<EmbedClient>,
    model: String,
    display_endpoint: String,
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a str,
}

#[derive(Deserialize)]
struct OllamaEmbedResponse {
    #[serde(default)]
    embeddings: Vec<Vec<f32>>,
    #[serde(default)]
    embedding: Option<Vec<f32>>,
}

#[derive(Deserialize)]
struct OpenAiEmbedResponse {
    #[serde(default)]
    data: Vec<OpenAiEmbedItem>,
}

#[derive(Deserialize)]
struct OpenAiEmbedItem {
    embedding: Vec<f32>,
}

impl Embedder {
    /// Creates an embedder from optional URL and model. When `embed_url` is `None` or empty,
    /// the embedder stays disabled and all calls degrade cleanly to lexical-only mode.
    pub fn new(
        embed_url: Option<String>,
        model: String,
        api_key: Option<String>,
    ) -> Result<Self> {
        let model = model.trim().to_string();
        let raw_url = embed_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());

        let Some(url) = raw_url else {
            return Ok(Self {
                client: None,
                model,
                display_endpoint: String::new(),
            });
        };

        let (endpoint, protocol) = resolve_endpoint(&url);
        let http = Client::builder()
            .timeout(Duration::from_secs(EMBED_TIMEOUT_SECS))
            .build()
            .context("building embedder HTTP client")?;

        let api_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        Ok(Self {
            client: Some(EmbedClient {
                http,
                endpoint: endpoint.clone(),
                protocol,
                api_key,
            }),
            model,
            display_endpoint: endpoint,
        })
    }

    #[cfg(test)]
    pub fn disabled(model: impl Into<String>) -> Self {
        Self {
            client: None,
            model: model.into(),
            display_endpoint: String::new(),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.client.is_some() && !self.model.is_empty()
    }

    pub fn default_model(&self) -> &str {
        &self.model
    }

    pub fn status(&self) -> EmbedderStatus {
        EmbedderStatus {
            configured: self.is_configured(),
            model: self.model.clone(),
            endpoint: self.display_endpoint.clone(),
        }
    }

    /// Computes an embedding vector, returning `Ok(None)` when unconfigured.
    pub async fn embed_result(
        &self,
        text: &str,
        model_override: Option<&str>,
    ) -> Result<Option<Vec<f32>>> {
        let Some(client) = &self.client else {
            return Ok(None);
        };
        let model = model_override
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.model);
        if model.is_empty() {
            return Ok(None);
        }

        let mut req = client
            .http
            .post(&client.endpoint)
            .json(&EmbedRequest { model, input: text });
        if let Some(key) = &client.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("calling embedder at {}", client.endpoint))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "embedder returned HTTP {}: {}",
                status.as_u16(),
                body.chars().take(200).collect::<String>()
            );
        }

        let vec = match client.protocol {
            EmbedProtocol::Ollama => {
                let parsed: OllamaEmbedResponse = resp
                    .json()
                    .await
                    .context("parsing Ollama /api/embed response")?;
                parsed
                    .embeddings
                    .into_iter()
                    .next()
                    .or(parsed.embedding)
                    .context("Ollama embed response contained no vector")?
            }
            EmbedProtocol::OpenAi => {
                let parsed: OpenAiEmbedResponse = resp
                    .json()
                    .await
                    .context("parsing OpenAI /v1/embeddings response")?;
                parsed
                    .data
                    .into_iter()
                    .next()
                    .map(|item| item.embedding)
                    .context("OpenAI embed response contained no data[0]")?
            }
        };

        validate_vector(&vec)?;
        Ok(Some(vec))
    }

    /// Best-effort embedding helper that logs and falls back to `None` on network/model failure.
    pub async fn embed_best_effort(
        &self,
        text: &str,
        model_override: Option<&str>,
    ) -> Option<Vec<f32>> {
        match self.embed_result(text, model_override).await {
            Ok(vec) => vec,
            Err(err) => {
                warn!("embedder request failed, falling back to lexical mode: {err}");
                None
            }
        }
    }
}

fn resolve_endpoint(raw: &str) -> (String, EmbedProtocol) {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.ends_with("/v1/embeddings") || trimmed.ends_with("/embeddings") {
        (trimmed.to_string(), EmbedProtocol::OpenAi)
    } else if trimmed.ends_with("/api/embed") || trimmed.ends_with("/api/embeddings") {
        (trimmed.to_string(), EmbedProtocol::Ollama)
    } else {
        (format!("{trimmed}/api/embed"), EmbedProtocol::Ollama)
    }
}

fn validate_vector(vec: &[f32]) -> Result<()> {
    if vec.is_empty() {
        bail!("embedding vector is empty");
    }
    if vec.iter().any(|v| !v.is_finite()) {
        bail!("embedding vector contains non-finite values");
    }
    Ok(())
}

/// Computes cosine similarity in `[-1.0, 1.0]`, returning `None` for mismatched or zero vectors.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    Some((dot / denom) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_ollama_and_openai_endpoints() {
        assert_eq!(
            resolve_endpoint("http://ollama:11434"),
            ("http://ollama:11434/api/embed".into(), EmbedProtocol::Ollama)
        );
        assert_eq!(
            resolve_endpoint("http://ollama:11434/api/embed"),
            ("http://ollama:11434/api/embed".into(), EmbedProtocol::Ollama)
        );
        assert_eq!(
            resolve_endpoint("http://localhost:11434/v1/embeddings"),
            (
                "http://localhost:11434/v1/embeddings".into(),
                EmbedProtocol::OpenAi
            )
        );
    }

    #[test]
    fn cosine_similarity_handles_identical_orthogonal_and_mismatch() {
        let sim = cosine_similarity(&[1.0, 0.0, 0.0], &[1.0, 0.0, 0.0]).unwrap();
        assert!((sim - 1.0).abs() < 1e-6);
        let ortho = cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).unwrap();
        assert!(ortho.abs() < 1e-6);
        assert!(cosine_similarity(&[1.0], &[1.0, 2.0]).is_none());
        assert!(cosine_similarity(&[0.0, 0.0], &[1.0, 0.0]).is_none());
    }
}
