use miser_types::GatewayConfig;
use serde_json::Value;

pub(super) fn has_prices(config: &GatewayConfig) -> bool {
    config.price_per_1k_usd.is_some() || !config.model_prices.is_empty()
}

#[derive(Clone, Copy)]
pub(super) struct Estimate {
    tokens: (u64, u64),
    /// USD per token, for prompt and completion respectively.
    rates: Option<(f64, f64)>,
}

impl Estimate {
    pub(super) fn for_model(config: &GatewayConfig, model: &str, tokens: (u64, u64)) -> Self {
        let rates = config
            .model_prices
            .get(model)
            .map(|p| {
                (
                    p.input_usd_per_million / 1e6,
                    p.output_usd_per_million / 1e6,
                )
            })
            .or_else(|| config.price_per_1k_usd.map(|p| (p / 1000.0, p / 1000.0)));
        Self { tokens, rates }
    }

    pub(super) fn projected_cost(self) -> Option<f64> {
        self.cost_for(self.tokens)
    }

    fn cost_for(self, (prompt, completion): (u64, u64)) -> Option<f64> {
        self.rates
            .map(|(input, output)| prompt as f64 * input + completion as f64 * output)
    }

    fn reported_usage(self, body: &Value, token_fields: [&str; 2]) -> Option<Usage> {
        let usage = body.get("usage")?;
        let [prompt, completion] = token_fields.map(|name| usage.get(name).and_then(Value::as_u64));
        let cost = usage
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|cost| cost.is_finite() && *cost >= 0.0);
        if prompt.is_none() && completion.is_none() && cost.is_none() {
            return None;
        }
        let tokens = (
            prompt.unwrap_or(self.tokens.0),
            completion.unwrap_or(self.tokens.1),
        );
        Some(Usage {
            tokens,
            cost_usd: cost.or_else(|| self.cost_for(tokens)).unwrap_or_default(),
        })
    }

    pub(super) fn estimated_usage(self) -> Usage {
        Usage {
            tokens: self.tokens,
            cost_usd: self.projected_cost().unwrap_or_default(),
        }
    }

    pub(super) fn read_json(self, payload: &[u8]) -> Usage {
        serde_json::from_slice(payload)
            .ok()
            .and_then(|value| self.reported_usage(&value, ["prompt_tokens", "completion_tokens"]))
            .unwrap_or_else(|| self.estimated_usage())
    }

    pub(super) fn read_evaluation(self, body: Option<&Value>, rejected: bool) -> Usage {
        body.and_then(|body| self.reported_usage(body, ["input_tokens", "output_tokens"]))
            .unwrap_or_else(|| {
                if rejected {
                    Usage::default()
                } else {
                    self.estimated_usage()
                }
            })
    }

    pub(super) fn read_response(self, content_type: &str, body: &[u8]) -> Usage {
        if !miser_dlp::stream::is_sse_content_type(content_type) {
            return self.read_json(body);
        }
        // The final usage event is normally followed only by [DONE]. Inspect
        // from the end so we need not parse preceding generation chunks.
        for line in body.rsplit(|&b| b == b'\n') {
            let Some(payload) = line.trim_ascii().strip_prefix(b"data:") else {
                continue;
            };
            let payload = payload.trim_ascii();
            if payload.is_empty() || payload == b"[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(payload) else {
                continue;
            };
            if let Some(usage) = self.reported_usage(&value, ["prompt_tokens", "completion_tokens"])
            {
                return usage;
            }
        }
        self.estimated_usage()
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    pub(super) tokens: (u64, u64),
    pub(super) cost_usd: f64,
}

impl Usage {
    pub(super) fn add(&mut self, attempt: Self) {
        self.tokens.0 = self.tokens.0.saturating_add(attempt.tokens.0);
        self.tokens.1 = self.tokens.1.saturating_add(attempt.tokens.1);
        self.cost_usd += attempt.cost_usd;
    }
}
