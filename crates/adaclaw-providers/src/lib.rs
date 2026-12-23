pub mod capabilities;
pub mod client;
pub mod error;
pub mod openai_compat;
pub mod openai_proto;
pub mod registry;
pub mod reliable;
pub mod router;
pub mod sse;

// Standalone native providers
pub mod anthropic;
pub mod gemini;
pub mod ollama;
pub mod openai;

// Groq Whisper speech-transcription helper
pub mod groq;
