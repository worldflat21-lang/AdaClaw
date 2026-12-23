//! Groq Whisper speech transcription.

use crate::client::{build_http_client, parse_retry_after};
use crate::error::ProviderError;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use secrecy::{ExposeSecret, Secret};
use serde_json::Value;
use tracing::debug;

const BASE_URL: &str = "https://api.groq.com/openai/v1";
const WHISPER_MODEL: &str = "whisper-large-v3";

pub struct GroqWhisper {
    key: Secret<String>,
    base_url: String,
    client: Client,
}

impl GroqWhisper {
    pub fn new(key: impl Into<String>, base_url: Option<&str>) -> Self {
        Self {
            key: Secret::new(key.into()),
            base_url: base_url
                .unwrap_or(BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            client: build_http_client(Some(60)),
        }
    }

    fn infer_audio_mime(filename: &str) -> &'static str {
        match filename
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "mp3" | "mpeg" => "audio/mpeg",
            "wav" => "audio/wav",
            "m4a" | "mp4" => "audio/mp4",
            "webm" => "audio/webm",
            "flac" => "audio/flac",
            "opus" | "ogg" | "oga" => "audio/ogg",
            _ => "application/octet-stream",
        }
    }
}

#[async_trait]
impl adaclaw_core::transcribe::Transcriber for GroqWhisper {
    async fn transcribe(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        language: Option<&str>,
    ) -> Result<String> {
        let mime = Self::infer_audio_mime(filename);
        let part = reqwest::multipart::Part::bytes(audio_bytes)
            .file_name(filename.to_string())
            .mime_str(mime)?;

        let mut form = reqwest::multipart::Form::new()
            .text("model", WHISPER_MODEL)
            .part("file", part);

        if let Some(lang) = language {
            form = form.text("language", lang.to_string());
        }

        let resp = self
            .client
            .post(format!("{}/audio/transcriptions", self.base_url))
            .header(
                "Authorization",
                format!("Bearer {}", self.key.expose_secret()),
            )
            .multipart(form)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let retry_after = parse_retry_after(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(ProviderError::from_status(
                status,
                &text,
                retry_after,
            )));
        }

        let data: Value = resp.json().await?;
        let text = data["text"].as_str().unwrap_or("").trim().to_string();

        debug!(chars = text.len(), mime, "Whisper transcription complete");
        Ok(text)
    }
}
