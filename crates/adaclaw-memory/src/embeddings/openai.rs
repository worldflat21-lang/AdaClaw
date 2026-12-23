//! OpenAI-compatible remote Embedding Provider (lightweight, reuses `reqwest`).

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use super::EmbeddingProvider;

const DEFAULT_MODEL: &str = "text-embedding-3-small";
const DEFAULT_DIM: usize = 1536;

pub struct OpenAiEmbedProvider {
    client: Client,
    api_key: String,
    base_url: String,
    model: String,
    dim: usize,
}

impl OpenAiEmbedProvider {
    pub fn new(api_key: String, base_url: String) -> Self {
        Self::with_model(api_key, base_url, DEFAULT_MODEL.to_string(), DEFAULT_DIM)
    }

    pub fn with_model(api_key: String, base_url: String, model: String, dim: usize) -> Self {
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            api_key,
            base_url,
            model,
            dim,
        }
    }
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    input: Vec<&'a str>,
    model: &'a str,
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedData>,
}

#[derive(Deserialize)]
struct EmbedData {
    embedding: Vec<f32>,
    index: usize,
}

#[async_trait]
impl EmbeddingProvider for OpenAiEmbedProvider {
    fn name(&self) -> &str {
        "openai"
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }

        let url = format!("{}/embeddings", self.base_url.trim_end_matches('/'));
        let mut all_embeddings = Vec::with_capacity(texts.len());

        // Chunk large batches (max 64 inputs per API request)
        for chunk in texts.chunks(64) {
            let body = EmbedRequest {
                input: chunk.to_vec(),
                model: &self.model,
            };

            let resp = self
                .client
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
                .await
                .context("OpenAI embedding request failed")?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(anyhow::anyhow!(
                    "OpenAI embedding API error {}: {}",
                    status,
                    text
                ));
            }

            let mut response: EmbedResponse = resp
                .json()
                .await
                .context("Failed to parse OpenAI embedding response")?;

            response.data.sort_by_key(|d| d.index);
            all_embeddings.extend(response.data.into_iter().map(|d| d.embedding));
        }

        Ok(all_embeddings)
    }
}
