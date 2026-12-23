//! FastEmbed local ONNX embedding provider (optional tier: `--features fastembed`).
//!
//! Lazily initializes the ONNX model on first `embed()` call inside
//! `tokio::task::spawn_blocking` so daemon cold-start remains fast (<50ms) and
//! supports multilingual models (defaulting to `MultilingualE5Small`, 384-dim).

use anyhow::Result;
use async_trait::async_trait;
use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
use std::sync::{Arc, Mutex};

use super::EmbeddingProvider;

pub const DIM: usize = 384;

pub struct FastEmbedProvider {
    model_choice: EmbeddingModel,
    dim: usize,
    inner: Arc<Mutex<Option<TextEmbedding>>>,
}

impl FastEmbedProvider {
    /// Create a lazy-loading FastEmbed provider using `MultilingualE5Small` (384-dim,
    /// strong Chinese + English recall). Model weights download/load on first embed call.
    pub fn new() -> Result<Self> {
        Ok(Self::with_model("multilingual-e5-small"))
    }

    pub fn with_model(model_name: &str) -> Self {
        let (model_choice, dim) = match model_name.to_ascii_lowercase().as_str() {
            "all-minilm-l6-v2" | "minilm" => (EmbeddingModel::AllMiniLML6V2, 384),
            "bge-small-zh" | "bge-small-zh-v1.5" => (EmbeddingModel::BGESmallZHV15, 512),
            "bge-small-en" | "bge-small-en-v1.5" => (EmbeddingModel::BGESmallENV15, 384),
            _ => (EmbeddingModel::MultilingualE5Small, 384),
        };
        Self {
            model_choice,
            dim,
            inner: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl EmbeddingProvider for FastEmbedProvider {
    fn name(&self) -> &str {
        "fastembed"
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let owned: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
        let inner = Arc::clone(&self.inner);
        let model_choice = self.model_choice.clone();

        tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .lock()
                .map_err(|_| anyhow::anyhow!("FastEmbed mutex poisoned"))?;
            if guard.is_none() {
                let model = TextEmbedding::try_new(
                    InitOptions::new(model_choice).with_show_download_progress(false),
                )?;
                *guard = Some(model);
            }
            let model = guard
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("FastEmbed model not initialized"))?;
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            let embeddings = model.embed(refs, None)?;
            Ok(embeddings)
        })
        .await
        .map_err(|e| anyhow::anyhow!("spawn_blocking join error: {}", e))?
    }
}
