//! `AgentRouter` — Precompiled, compound-AND message router.
//!
//! Compiles all glob patterns once in [`AgentRouter::new`] (zero per-message
//! regex compilation) and evaluates all specified predicates on a rule with
//! logical `AND` semantics (`channel_pattern` + `sender_id` + `sender_name`).

use crate::config::schema::RoutingRule;
use adaclaw_core::channel::InboundMessage;
use regex::Regex;
use tracing::warn;

struct CompiledRule {
    channel_re: Option<Regex>,
    sender_id: Option<String>,
    sender_name_re: Option<Regex>,
    default: bool,
    agent: String,
}

impl CompiledRule {
    fn from_config(rule: RoutingRule) -> Self {
        let channel_re = rule.channel_pattern.as_deref().and_then(|pat| {
            let re_str = format!("^{}$", glob_to_regex(pat));
            match Regex::new(&re_str) {
                Ok(re) => Some(re),
                Err(e) => {
                    warn!(pattern = pat, error = %e, "Invalid routing channel_pattern");
                    None
                }
            }
        });
        let sender_name_re = rule.sender_name.as_deref().and_then(|pat| {
            let re_str = format!("^{}$", glob_to_regex(pat));
            match Regex::new(&re_str) {
                Ok(re) => Some(re),
                Err(e) => {
                    warn!(pattern = pat, error = %e, "Invalid routing sender_name pattern");
                    None
                }
            }
        });
        Self {
            channel_re,
            sender_id: rule.sender_id,
            sender_name_re,
            default: rule.default,
            agent: rule.agent,
        }
    }

    fn matches(&self, msg: &InboundMessage) -> bool {
        let has_predicate =
            self.channel_re.is_some() || self.sender_id.is_some() || self.sender_name_re.is_some();

        if !has_predicate {
            return self.default;
        }

        if let Some(ref re) = self.channel_re
            && !re.is_match(&msg.channel)
        {
            return false;
        }
        if let Some(ref sid) = self.sender_id
            && sid != &msg.sender_id
        {
            return false;
        }
        if let Some(ref re) = self.sender_name_re
            && !re.is_match(&msg.sender_name)
        {
            return false;
        }
        true
    }
}

pub struct AgentRouter {
    rules: Vec<CompiledRule>,
}

impl AgentRouter {
    pub fn new(rules: Vec<RoutingRule>) -> Self {
        let compiled = rules.into_iter().map(CompiledRule::from_config).collect();
        Self { rules: compiled }
    }

    pub fn route(&self, msg: &InboundMessage) -> Option<String> {
        for rule in &self.rules {
            if rule.matches(msg) {
                return Some(rule.agent.clone());
            }
        }
        None
    }

    pub fn route_or(&self, msg: &InboundMessage, fallback_agent: &str) -> String {
        self.route(msg)
            .unwrap_or_else(|| fallback_agent.to_string())
    }
}

fn glob_to_regex(glob: &str) -> String {
    let mut regex = String::with_capacity(glob.len() * 2);
    for ch in glob.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '.' | '+' | '^' | '$' | '{' | '}' | '[' | ']' | '(' | ')' | '|' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            _ => regex.push(ch),
        }
    }
    regex
}

#[cfg(test)]
mod tests {
    use super::*;
    use adaclaw_core::channel::MessageContent;
    use std::collections::HashMap;
    use uuid::Uuid;

    fn make_msg(channel: &str, sender_id: &str, sender_name: &str) -> InboundMessage {
        InboundMessage {
            id: Uuid::new_v4(),
            channel: channel.to_string(),
            session_id: "test-session".to_string(),
            sender_id: sender_id.to_string(),
            sender_name: sender_name.to_string(),
            content: MessageContent::Text("hello".to_string()),
            reply_to: None,
            metadata: HashMap::new(),
        }
    }

    fn make_rule(
        channel_pattern: Option<&str>,
        sender_id: Option<&str>,
        sender_name: Option<&str>,
        default: bool,
        agent: &str,
    ) -> RoutingRule {
        RoutingRule {
            channel_pattern: channel_pattern.map(str::to_string),
            sender_id: sender_id.map(str::to_string),
            sender_name: sender_name.map(str::to_string),
            default,
            agent: agent.to_string(),
        }
    }

    #[test]
    fn compound_rule_requires_all_predicates_and() {
        let router = AgentRouter::new(vec![
            make_rule(Some("telegram*"), Some("vip_1"), None, false, "vip_tg"),
            make_rule(None, None, None, true, "default_agent"),
        ]);

        // Matches channel AND sender_id
        assert_eq!(
            router
                .route(&make_msg("telegram", "vip_1", "Alice"))
                .as_deref(),
            Some("vip_tg")
        );
        // Matches channel ONLY (wrong sender) -> must NOT match compound rule!
        assert_eq!(
            router
                .route(&make_msg("telegram", "other", "Bob"))
                .as_deref(),
            Some("default_agent")
        );
    }

    #[test]
    fn route_by_channel_sender_and_default() {
        let router = AgentRouter::new(vec![
            make_rule(Some("telegram:*"), None, None, false, "coder"),
            make_rule(None, Some("user_123"), None, false, "vip_agent"),
            make_rule(None, None, Some("admin_*"), false, "admin_agent"),
            make_rule(None, None, None, true, "assistant"),
        ]);
        assert_eq!(
            router
                .route(&make_msg("telegram:@dev_bot", "u1", "A"))
                .as_deref(),
            Some("coder")
        );
        assert_eq!(
            router.route(&make_msg("cli", "user_123", "B")).as_deref(),
            Some("vip_agent")
        );
        assert_eq!(
            router
                .route(&make_msg("cli", "u2", "admin_carol"))
                .as_deref(),
            Some("admin_agent")
        );
        assert_eq!(
            router.route(&make_msg("cli", "u3", "guest")).as_deref(),
            Some("assistant")
        );
    }
}
