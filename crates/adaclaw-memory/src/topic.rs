//! TopicManager — automatic topic detection and switching with CJK bigram support.

use adaclaw_core::memory::RecallScope;
use anyhow::Result;
use std::collections::HashSet;
use std::sync::Mutex;
use uuid::Uuid;

const SAME_TOPIC_THRESHOLD: f32 = 0.60;
const RELATED_TOPIC_THRESHOLD: f32 = 0.30;
const TOPIC_REUSE_THRESHOLD: f32 = 0.70;
const ROLLING_WINDOW: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum TopicSwitchResult {
    SameTopic,
    PartialDrift,
    Switched { new_topic_id: String },
}

impl TopicSwitchResult {
    pub fn to_recall_scope(&self) -> RecallScope {
        match self {
            TopicSwitchResult::SameTopic => RecallScope::Full,
            TopicSwitchResult::PartialDrift => RecallScope::FactsOnly,
            TopicSwitchResult::Switched { new_topic_id } => RecallScope::CurrentTopic {
                topic_id: new_topic_id.clone(),
            },
        }
    }
}

pub struct TopicManager {
    current_topic_id: Mutex<String>,
    rolling_embedding: Mutex<Vec<f32>>,
    recent_messages: Mutex<Vec<String>>,
    known_topics: Mutex<Vec<(String, String)>>,
}

impl TopicManager {
    pub fn new() -> Self {
        Self {
            current_topic_id: Mutex::new(Uuid::new_v4().to_string()),
            rolling_embedding: Mutex::new(vec![]),
            recent_messages: Mutex::new(vec![]),
            known_topics: Mutex::new(vec![]),
        }
    }

    pub fn with_topic(initial_topic_id: impl Into<String>) -> Self {
        Self {
            current_topic_id: Mutex::new(initial_topic_id.into()),
            rolling_embedding: Mutex::new(vec![]),
            recent_messages: Mutex::new(vec![]),
            known_topics: Mutex::new(vec![]),
        }
    }

    pub fn current_topic_id(&self) -> String {
        self.current_topic_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn check_and_switch(
        &self,
        new_message: &str,
        embedder: Option<&dyn crate::embeddings::EmbeddingProvider>,
    ) -> Result<TopicSwitchResult> {
        let prev_recent: Vec<String> = self
            .recent_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.push_recent_message(new_message);

        if let Some(emb) = embedder
            && emb.dim() > 0
        {
            return self.check_with_embedding(new_message, emb).await;
        }

        Ok(self.check_with_keywords(&prev_recent, new_message))
    }

    async fn check_with_embedding(
        &self,
        new_message: &str,
        embedder: &dyn crate::embeddings::EmbeddingProvider,
    ) -> Result<TopicSwitchResult> {
        let new_emb = embedder.embed_one(new_message).await?;
        let rolling = self
            .rolling_embedding
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if rolling.is_empty() {
            self.update_rolling_embedding(&new_emb);
            return Ok(TopicSwitchResult::SameTopic);
        }

        let sim = cosine_similarity(&rolling, &new_emb);

        if sim >= SAME_TOPIC_THRESHOLD {
            self.update_rolling_embedding(&new_emb);
            Ok(TopicSwitchResult::SameTopic)
        } else if sim >= RELATED_TOPIC_THRESHOLD {
            self.update_rolling_embedding(&new_emb);
            Ok(TopicSwitchResult::PartialDrift)
        } else {
            let new_topic = self.find_or_create_topic_by_keywords(new_message);
            *self
                .current_topic_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new_topic.clone();
            // Seed the new topic's rolling embedding with `new_emb` directly!
            *self
                .rolling_embedding
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new_emb;
            Ok(TopicSwitchResult::Switched {
                new_topic_id: new_topic,
            })
        }
    }

    fn update_rolling_embedding(&self, new_emb: &[f32]) {
        let mut rolling = self
            .rolling_embedding
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if rolling.is_empty() {
            *rolling = new_emb.to_vec();
            return;
        }
        let alpha = 0.30_f32;
        for (r, n) in rolling.iter_mut().zip(new_emb.iter()) {
            *r = *r * (1.0 - alpha) + n * alpha;
        }
        let norm: f32 = rolling.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-8 {
            rolling.iter_mut().for_each(|x| *x /= norm);
        }
    }

    fn check_with_keywords(&self, prev_recent: &[String], new_message: &str) -> TopicSwitchResult {
        if prev_recent.is_empty() {
            return TopicSwitchResult::SameTopic;
        }

        let history_words: HashSet<String> = prev_recent
            .iter()
            .flat_map(|m| tokenize_multilingual(m))
            .collect();

        if history_words.is_empty() {
            return TopicSwitchResult::SameTopic;
        }

        let new_words: HashSet<String> = tokenize_multilingual(new_message).into_iter().collect();
        if new_words.is_empty() {
            return TopicSwitchResult::SameTopic;
        }

        // Measure overlap relative to the smaller set so short follow-up replies
        // ("对，就按这个 Rust 方案部署") aren't penalized for being brief.
        let denom = history_words.len().min(new_words.len()).max(1);
        let common = history_words.intersection(&new_words).count();
        let overlap = common as f32 / denom as f32;

        if overlap >= SAME_TOPIC_THRESHOLD {
            TopicSwitchResult::SameTopic
        } else if overlap >= RELATED_TOPIC_THRESHOLD {
            TopicSwitchResult::PartialDrift
        } else {
            // Match known topics against `new_message` only (not stale old-topic messages).
            let new_topic = self.find_or_create_topic_by_keywords(new_message);
            *self
                .current_topic_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new_topic.clone();
            TopicSwitchResult::Switched {
                new_topic_id: new_topic,
            }
        }
    }

    fn find_or_create_topic_by_keywords(&self, new_message: &str) -> String {
        let new_words: HashSet<String> = tokenize_multilingual(new_message).into_iter().collect();
        let known = self.known_topics.lock().unwrap_or_else(|e| e.into_inner());
        let best = known
            .iter()
            .map(|(id, label)| {
                let label_words: HashSet<String> =
                    tokenize_multilingual(label).into_iter().collect();
                let score = intersection_ratio(&label_words, &new_words);
                (id, score)
            })
            .filter(|(_, score)| *score >= TOPIC_REUSE_THRESHOLD)
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

        if let Some((existing_id, _)) = best {
            existing_id.clone()
        } else {
            Uuid::new_v4().to_string()
        }
    }

    pub fn register_topic(&self, topic_id: impl Into<String>, label: impl Into<String>) {
        let mut known = self.known_topics.lock().unwrap_or_else(|e| e.into_inner());
        let id = topic_id.into();
        if let Some(entry) = known.iter_mut().find(|(tid, _)| tid == &id) {
            entry.1 = label.into();
        } else {
            known.push((id, label.into()));
        }
    }

    fn push_recent_message(&self, msg: &str) {
        let mut recent = self
            .recent_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        recent.push(msg.to_string());
        if recent.len() > ROLLING_WINDOW {
            recent.remove(0);
        }
    }
}

impl Default for TopicManager {
    fn default() -> Self {
        Self::new()
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a < 1e-8 || norm_b < 1e-8 {
        return 0.0;
    }
    (dot / (norm_a * norm_b)).clamp(-1.0, 1.0)
}

fn intersection_ratio(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f32 / a.len() as f32
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Multilingual tokenizer supporting both space-separated Latin words and CJK
/// character bigrams so Chinese/Japanese/Korean topics are detected accurately.
fn tokenize_multilingual(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut latin_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_latin = |buf: &mut String, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            let lower = buf.to_lowercase();
            if !STOP_WORDS.contains(&lower.as_str()) {
                out.push(lower);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        // Filter single CJK stop characters before building bigrams.
        let filtered: Vec<char> = buf
            .iter()
            .copied()
            .filter(|c| !CJK_STOP_CHARS.contains(c))
            .collect();
        if filtered.len() == 1 {
            out.push(filtered[0].to_string());
        } else {
            for win in filtered.windows(2) {
                let bg: String = win.iter().collect();
                if !STOP_WORDS.contains(&bg.as_str()) {
                    out.push(bg);
                }
            }
        }
        buf.clear();
    };

    for c in text.chars() {
        if is_cjk(c) {
            flush_latin(&mut latin_buf, &mut tokens);
            cjk_buf.push(c);
        } else if c.is_ascii_alphanumeric() || c == '_' {
            flush_cjk(&mut cjk_buf, &mut tokens);
            latin_buf.push(c);
        } else {
            flush_latin(&mut latin_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_latin(&mut latin_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens
}

static CJK_STOP_CHARS: &[char] = &[
    '我', '你', '他', '她', '它', '这', '那', '是', '的', '了', '在', '和', '也', '都', '就', '不',
    '很', '会', '要', '有', '吗', '呢', '吧', '啊', '把', '被', '给', '让', '下',
];

static STOP_WORDS: &[&str] = &[
    "the", "a", "an", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
    "do", "does", "did", "will", "would", "shall", "should", "may", "might", "must", "can",
    "could", "to", "of", "in", "on", "at", "by", "for", "with", "about", "as", "from", "that",
    "this", "it", "its", "and", "or", "but", "not", "no", "so", "if", "then", "than", "when", "my",
    "your", "his", "her", "our", "their", "we", "you", "they", "he", "she", "me", "him", "us",
    "them", "what", "which", "who", "how", "我们", "你们", "他们",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chinese_same_topic_does_not_false_switch() {
        let tm = TopicManager::new();
        let r1 = tm
            .check_and_switch("帮我看下项目的架构设计方案", None)
            .await
            .unwrap();
        assert_eq!(r1, TopicSwitchResult::SameTopic);

        let r2 = tm
            .check_and_switch("架构设计方案里数据库怎么优化", None)
            .await
            .unwrap();
        assert_ne!(
            std::mem::discriminant(&r2),
            std::mem::discriminant(&TopicSwitchResult::Switched {
                new_topic_id: String::new()
            }),
            "related Chinese follow-up should not trigger topic switch: {:?}",
            r2
        );
    }

    #[test]
    fn test_cosine_similarity() {
        let v = vec![1.0_f32, 0.0, 0.0];
        assert!((cosine_similarity(&v, &v) - 1.0).abs() < 1e-6);
        let o = vec![0.0_f32, 1.0, 0.0];
        assert!(cosine_similarity(&v, &o).abs() < 1e-6);
    }
}
