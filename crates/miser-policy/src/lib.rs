use miser_types::{
    ChatCompletionRequest, ClassificationResult, ComplexityTier, GatewayConfig, TaskType,
    TierModelRouteConfig,
};
use thiserror::Error;

pub mod quality;

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("no model route configured for tier {0:?}")]
    MissingRoute(ComplexityTier),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierDecision {
    pub tier: ComplexityTier,
    /// Binding policy floor, absent when the classification already meets it.
    pub floor: Option<&'static str>,
}

#[derive(Clone)]
pub struct PolicyEngine {
    config: GatewayConfig,
}

impl PolicyEngine {
    pub fn new(config: GatewayConfig) -> Self {
        Self { config }
    }

    pub fn select(
        &self,
        request: &ChatCompletionRequest,
        classification: &ClassificationResult,
    ) -> Result<TierModelRouteConfig, PolicyError> {
        let tier = self.effective_tier(request, classification);
        self.config
            .tiers
            .get(&tier)
            .cloned()
            .ok_or(PolicyError::MissingRoute(tier))
    }

    /// Return the configured route for the next tier. The gateway decides
    /// whether to retry after resolving any catalog model overrides.
    pub fn next(
        &self,
        request: &ChatCompletionRequest,
        classification: &ClassificationResult,
    ) -> Result<Option<TierModelRouteConfig>, PolicyError> {
        let Some(next_tier) = self.escalated_tier(request, classification) else {
            return Ok(None);
        };
        self.config
            .tiers
            .get(&next_tier)
            .cloned()
            .map(Some)
            .ok_or(PolicyError::MissingRoute(next_tier))
    }

    /// One tier above the effective tier, when one exists. Drives
    /// quality-escalation: a response that fails the quality gate is
    /// retried with this tier's model.
    pub fn escalated_tier(
        &self,
        request: &ChatCompletionRequest,
        classification: &ClassificationResult,
    ) -> Option<ComplexityTier> {
        next_tier(self.effective_tier(request, classification))
    }

    pub fn effective_tier(
        &self,
        request: &ChatCompletionRequest,
        classification: &ClassificationResult,
    ) -> ComplexityTier {
        self.tier_decision(request, classification).tier
    }

    pub fn tier_decision(
        &self,
        request: &ChatCompletionRequest,
        classification: &ClassificationResult,
    ) -> TierDecision {
        use ComplexityTier::{Hard, Reasoning, Standard};
        let tier = classification.tier;
        // Evaluate strongest floors first and only when they can raise the tier.
        let (tier, floor) = if tier < Reasoning && classification.task == Some(TaskType::Reasoning)
        {
            (Reasoning, Some("reasoning_task"))
        } else if tier < Hard && classification.task == Some(TaskType::Agentic) {
            (Hard, Some("agentic_task"))
        } else if tier < Hard && has_tool_history(request) {
            (Hard, Some("tool_history"))
        } else if tier < Standard
            && classification.confidence < self.config.classifier.confidence_threshold
        {
            (Standard, Some("low_confidence"))
        } else if tier < Standard
            && request
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty())
        {
            (Standard, Some("tools_declared"))
        } else if tier < Standard && request.response_format.is_some() {
            (Standard, Some("structured_output"))
        } else {
            (tier, None)
        };
        TierDecision { tier, floor }
    }

    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }
}

/// True when the transcript shows tool use, even if the request declares no
/// `tools` array. A client resuming an agentic loop commonly replays the
/// history without re-declaring its tools.
pub fn has_tool_history(request: &ChatCompletionRequest) -> bool {
    request.messages.iter().any(|msg| {
        msg.tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
            || msg.tool_call_id.is_some()
            || msg.role == "tool"
    })
}

fn next_tier(tier: ComplexityTier) -> Option<ComplexityTier> {
    match tier {
        ComplexityTier::Trivial => Some(ComplexityTier::Simple),
        ComplexityTier::Simple => Some(ComplexityTier::Standard),
        ComplexityTier::Standard => Some(ComplexityTier::Hard),
        ComplexityTier::Hard => Some(ComplexityTier::Reasoning),
        ComplexityTier::Reasoning => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_get_a_standard_floor() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role":"user","content":"say hi"}],
            "tools": [{"type":"function"}]
        }))
        .unwrap();
        let classification = ClassificationResult {
            tier: ComplexityTier::Trivial,
            confidence: 0.99,
            reasons: vec![],
            classifier: "test".into(),
            latency_ms: 0,
            ..Default::default()
        };
        let config: GatewayConfig =
            toml::from_str(include_str!("../../../config/miser.toml")).unwrap();
        let policy = PolicyEngine::new(config);
        assert_eq!(
            policy.tier_decision(&request, &classification),
            TierDecision {
                tier: ComplexityTier::Standard,
                floor: Some("tools_declared")
            }
        );
    }

    #[test]
    fn agentic_task_gets_hard_floor() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [{"role":"user","content":"run the test suite"}]
        }))
        .unwrap();
        let classification = ClassificationResult {
            tier: ComplexityTier::Simple,
            confidence: 0.99,
            reasons: vec![],
            classifier: "test".into(),
            latency_ms: 0,
            task: Some(TaskType::Agentic),
            risk: None,
            privacy: None,

            security_risk: None,
            jev_model: None,
            classifier_cost_usd: None,

            cascade: None,
            extra: Default::default(),
        };
        let config: GatewayConfig =
            toml::from_str(include_str!("../../../config/miser.toml")).unwrap();
        let policy = PolicyEngine::new(config);
        assert_eq!(
            policy.tier_decision(&request, &classification),
            TierDecision {
                tier: ComplexityTier::Hard,
                floor: Some("agentic_task")
            }
        );
    }

    #[test]
    fn low_confidence_is_not_a_hard_floor_and_does_not_lower_a_strong_route() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model":"auto", "messages":[{"role":"user","content":"Is that possible?"}]
        }))
        .unwrap();
        let policy =
            PolicyEngine::new(toml::from_str(include_str!("../../../config/miser.toml")).unwrap());
        let mut classification = ClassificationResult {
            tier: ComplexityTier::Simple,
            confidence: 0.30,
            ..Default::default()
        };
        assert_eq!(
            policy.tier_decision(&request, &classification),
            TierDecision {
                tier: ComplexityTier::Standard,
                floor: Some("low_confidence")
            }
        );
        classification.tier = ComplexityTier::Hard;
        assert_eq!(
            policy.tier_decision(&request, &classification),
            TierDecision {
                tier: ComplexityTier::Hard,
                floor: None
            }
        );
    }

    #[test]
    fn empty_tool_calls_do_not_raise_the_tier() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [
                {"role":"assistant", "content":"Ready", "tool_calls":[]},
                {"role":"user", "content":"Hello"}
            ]
        }))
        .unwrap();
        let classification = ClassificationResult {
            tier: ComplexityTier::Simple,
            confidence: 0.99,
            ..Default::default()
        };
        let config = toml::from_str(include_str!("../../../config/miser.toml")).unwrap();
        assert_eq!(
            PolicyEngine::new(config).effective_tier(&request, &classification),
            ComplexityTier::Simple
        );
    }

    #[test]
    fn tool_history_gets_hard_floor() {
        let request: ChatCompletionRequest = serde_json::from_value(json!({
            "model": "auto",
            "messages": [
                {"role":"user","content":"run the tests"},
                {"role":"assistant","content":"I'll run them.","tool_calls":[{"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"npm test\"}"}}]},
                {"role":"tool","tool_call_id":"call_1","content":"All tests passed"},
                {"role":"user","content":"now fix the failing one"}
            ]
        }))
        .unwrap();
        let classification = ClassificationResult {
            tier: ComplexityTier::Simple,
            confidence: 0.99,
            reasons: vec![],
            classifier: "test".into(),
            latency_ms: 0,
            ..Default::default()
        };
        let config: GatewayConfig =
            toml::from_str(include_str!("../../../config/miser.toml")).unwrap();
        let policy = PolicyEngine::new(config);
        assert_eq!(
            policy.effective_tier(&request, &classification),
            ComplexityTier::Hard
        );
    }
}
