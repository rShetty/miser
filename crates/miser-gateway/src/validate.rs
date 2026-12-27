use miser_types::{
    ClassifierConfig, ClassifierEndpointConfig, ClassifierEngine, ClassifierMode, ComplexityTier,
    GatewayConfig,
};

/// Classifier stages the gateway knows how to execute. Anything else is a
/// config typo that would silently disable part of the pipeline.
pub const KNOWN_CLASSIFIER_STAGES: &[&str] = &[
    "override",
    "structural",
    "heuristic",
    "local_llm",
    "cloud_llm",
    "jev",
];

/// Fail-fast validation performed before the gateway binds a socket.
///
/// Collects every problem found so operators can fix the config in one pass
/// instead of discovering issues one startup attempt at a time.
pub fn validate_config(config: &GatewayConfig) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    if config.max_streams_per_key == 0 {
        errors.push("max_streams_per_key must be positive".into());
    }
    if config.max_buffered_response_bytes == 0 {
        errors.push("max_buffered_response_bytes must be positive".into());
    }

    if config
        .price_per_1k_usd
        .is_some_and(|price| !price.is_finite() || price <= 0.0)
    {
        errors.push("price_per_1k_usd must be finite and greater than zero".into());
    }
    for (model, price) in &config.model_prices {
        let rates = [price.input_usd_per_million, price.output_usd_per_million];
        if model.trim().is_empty()
            || rates.iter().any(|rate| !rate.is_finite() || *rate < 0.0)
            || rates == [0.0, 0.0]
        {
            errors.push(format!("model_prices.{model}: model must be non-empty and its rates must be finite and non-negative with at least one positive rate"));
        }
    }

    // Compile the DLP engine at startup so a bad pattern, an unknown detector,
    // or a missing default policy is reported here rather than per request.
    if let Err(message) = miser_dlp::DlpEngine::compile(&config.dlp) {
        errors.push(message);
    }
    if config.dlp.sentiel.enabled {
        validate_base_url(
            "dlp.sentiel.url",
            &config.dlp.sentiel.url,
            true,
            &mut errors,
        );
    }

    // Every tier is reachable, including from session continuity or a quality
    // retry. Catalog mode also reads generation options from these routes.
    for tier in [
        ComplexityTier::Trivial,
        ComplexityTier::Simple,
        ComplexityTier::Standard,
        ComplexityTier::Hard,
        ComplexityTier::Reasoning,
    ] {
        match config.tiers.get(&tier) {
            None => errors.push(format!("tiers.{tier:?} must be configured")),
            Some(route) if route.model.trim().is_empty() => {
                errors.push(format!("tiers.{tier:?}.model must not be empty"));
            }
            Some(route) if route.max_tokens == Some(0) => {
                errors.push(format!("tiers.{tier:?}.max_tokens must be positive"));
            }
            Some(_) => {}
        }
    }

    let mut seen_stages = std::collections::BTreeSet::new();
    for stage in &config.classifier.stages {
        if !KNOWN_CLASSIFIER_STAGES.contains(&stage.as_str()) {
            errors.push(format!(
                "classifier.stages contains unknown stage '{stage}' (known stages: {})",
                KNOWN_CLASSIFIER_STAGES.join(", ")
            ));
        }
        if !seen_stages.insert(stage.as_str()) {
            errors.push(format!(
                "classifier.stages contains duplicate stage '{stage}'"
            ));
        }
    }

    validate_endpoint(
        "classifier.local_llm",
        &config.classifier.local_llm,
        &mut errors,
    );
    validate_endpoint(
        "classifier.cloud_llm",
        &config.classifier.cloud_llm,
        &mut errors,
    );
    let classifier_jev = uses_classifier_jev(&config.classifier);
    validate_evaluation(
        "classifier.jev",
        &config.classifier.jev,
        classifier_jev,
        config,
        &mut errors,
    );
    if classifier_jev
        && config.classifier.jev.enabled
        && config.classifier.engine == ClassifierEngine::Blood
    {
        errors.push("gateway Jev metering requires classifier.engine = 'rust'; otherwise disable the classifier Jev mode and verification cascade".into());
    }
    if let Some(judge) = &config.quality.judge {
        validate_evaluation("quality.judge", judge, true, config, &mut errors);
    }

    for (field, value) in [
        (
            "classifier.confidence_threshold",
            config.classifier.confidence_threshold,
        ),
        (
            "classifier.cascade.verify_below",
            config.classifier.cascade.verify_below,
        ),
        (
            "classifier.cascade.verify_confidence",
            config.classifier.cascade.verify_confidence,
        ),
        (
            "classifier.security.threshold",
            config.classifier.security.threshold,
        ),
        ("quality.minimum_score", config.quality.minimum_score),
        (
            "cache.similarity_threshold",
            config.cache.similarity_threshold,
        ),
        (
            "cache.semantic_candidate_threshold",
            config.cache.semantic_candidate_threshold,
        ),
    ] {
        if !(0.0..=1.0).contains(&value) {
            errors.push(format!("{field} must be between 0 and 1"));
        }
    }

    validate_base_url(
        "provider.base_url",
        &config.provider.base_url,
        true,
        &mut errors,
    );

    let bands = &config.routing.bands;
    // Every `<=` and `>=` is false when either side is NaN, and TOML has both a
    // `nan` and an `inf` float literal, so a single `standard_max = nan` slipped
    // through all the order comparisons and the gateway started normally. The
    // band ordering then collapsed silently: with `standard_max` NaN, every
    // model in the affected price slice failed the `<= NaN` test and fell
    // through to the next band up, cheap open-weight models included. The
    // message this function emits asserts a strict ordering, so the check has to
    // test finiteness too.
    let bounds = [
        bands.trivial_max,
        bands.simple_max,
        bands.standard_max,
        bands.hard_max,
        bands.reasoning_max,
    ];
    if bounds.iter().any(|bound| !bound.is_finite())
        || bands.trivial_max <= 0.0
        || bands.trivial_max >= bands.simple_max
        || bands.simple_max >= bands.standard_max
        || bands.standard_max >= bands.hard_max
        || bands.hard_max >= bands.reasoning_max
    {
        errors.push(
            "routing.bands must be finite and satisfy 0 < trivial_max < simple_max \
             < standard_max < hard_max < reasoning_max"
                .to_string(),
        );
    }
    if !(0.0..1.0).contains(&config.routing.switch_saving_ratio) {
        errors.push("routing.switch_saving_ratio must be in [0, 1)".to_string());
    }
    if config.routing.failover_threshold == 0 {
        errors.push("routing.failover_threshold must be at least 1".to_string());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "invalid configuration:\n  - {}",
            errors.join("\n  - ")
        ))
    }
}

pub(super) fn uses_classifier_jev(classifier: &ClassifierConfig) -> bool {
    classifier.mode == ClassifierMode::Jev || classifier.cascade.enabled
}

fn validate_evaluation(
    prefix: &str,
    endpoint: &ClassifierEndpointConfig,
    selected: bool,
    config: &GatewayConfig,
    errors: &mut Vec<String>,
) {
    validate_endpoint(prefix, endpoint, errors);
    if !endpoint.enabled {
        return;
    }
    if let Some(path) = endpoint.path.as_deref() {
        let field = format!("{prefix}.path");
        if path.starts_with("http://") || path.starts_with("https://") {
            validate_base_url(&field, path, true, errors);
        } else if path.starts_with("//")
            || path.contains(['?', '#', '\\'])
            || path.contains("://")
            || path.chars().any(char::is_whitespace)
        {
            errors.push(format!(
                "{field} must be a relative path or an HTTP(S) URL, without a query or fragment"
            ));
        }
    }
    if selected
        && !endpoint.model.trim().is_empty()
        && config.price_per_1k_usd.is_none()
        && !config.model_prices.contains_key(&endpoint.model)
    {
        errors.push(format!(
            "{prefix}.model has no price; configure model_prices for {:?} or set price_per_1k_usd",
            endpoint.model
        ));
    }
}

fn validate_endpoint(prefix: &str, endpoint: &ClassifierEndpointConfig, errors: &mut Vec<String>) {
    // A zero timeout is harmless for an endpoint that cannot receive traffic.
    if endpoint.enabled {
        if endpoint.timeout_ms == 0 {
            errors.push(format!("{prefix}.timeout_ms must be greater than 0"));
        }
        if endpoint.model.trim().is_empty() {
            errors.push(format!("{prefix}.model must not be empty when enabled"));
        }
        validate_base_url(
            &format!("{prefix}.base_url"),
            &endpoint.base_url,
            true,
            errors,
        );
    } else if !endpoint.base_url.trim().is_empty() {
        // Still surface malformed URLs for disabled endpoints, but do not
        // demand one that was never configured.
        validate_base_url(
            &format!("{prefix}.base_url"),
            &endpoint.base_url,
            false,
            errors,
        );
    }
}

fn validate_base_url(key: &str, value: &str, required: bool, errors: &mut Vec<String>) {
    if value.trim().is_empty() {
        if required {
            errors.push(format!("{key} must not be empty"));
        }
        return;
    }
    match reqwest::Url::parse(value) {
        Ok(url) => match url.scheme() {
            "http" | "https" if url.query().is_some() || url.fragment().is_some() => {
                errors.push(format!("{key} must not contain a query or fragment"));
            }
            "http" | "https" => {}
            scheme => errors.push(format!("{key} must use http or https (found '{scheme}')")),
        },
        Err(error) => errors.push(format!("{key} is not a valid URL ({error})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_config() -> GatewayConfig {
        serde_json::from_value(json!({
            "host": "127.0.0.1",
            "port": 0,
            "classifier": {"mode": "heuristic"},
            "provider": {"api_key": "test-key"},
            "tiers": {
                "trivial": {"model": "test/trivial"},
                "simple": {"model": "test/simple"},
                "standard": {"model": "test/standard"},
                "hard": {"model": "test/hard"},
                "reasoning": {"model": "test/reasoning"}
            }
        }))
        .expect("base config parses")
    }

    #[test]
    fn accepts_valid_config() {
        assert_eq!(validate_config(&base_config()), Ok(()));
    }

    #[test]
    fn shipped_models_have_usable_prices_and_reject_invalid_blended_rates() {
        let shipped = include_str!("../../../config/miser.toml");
        let config: GatewayConfig = toml::from_str(shipped).unwrap();
        assert_eq!(validate_config(&config), Ok(()));
        assert!(
            config
                .tiers
                .values()
                .all(|tier| config.model_prices.contains_key(&tier.model))
        );
        for bad in ["0.0", "-0.5", "nan", "inf"] {
            let config = toml::from_str(&format!("price_per_1k_usd = {bad}\n{shipped}")).unwrap();
            let error = validate_config(&config).unwrap_err();
            assert!(
                error.contains("price_per_1k_usd must be finite and greater than zero"),
                "{error}"
            );
        }
        for (input, output) in [(0.0, 0.0), (-1.0, 1.0), (1.0, f64::NAN)] {
            let mut config = base_config();
            config.model_prices.insert(
                "test/trivial".into(),
                miser_types::ModelPrice {
                    input_usd_per_million: input,
                    output_usd_per_million: output,
                },
            );
            assert!(
                validate_config(&config)
                    .unwrap_err()
                    .contains("model_prices.test/trivial")
            );
        }
    }

    #[test]
    fn blood_is_rejected_only_when_gateway_config_enables_jev_dispatch() {
        let mut config = base_config();
        config.classifier.engine = ClassifierEngine::Blood;
        config.classifier.jev.enabled = true;
        config.classifier.jev.base_url = "https://example.com/v1".into();
        config.classifier.jev.model = "test/jev".into();
        config.price_per_1k_usd = Some(0.001);
        assert_eq!(validate_config(&config), Ok(()));
        config.classifier.cascade.enabled = true;
        assert!(
            validate_config(&config)
                .unwrap_err()
                .contains("requires classifier.engine = 'rust'")
        );
        config.classifier.jev.enabled = false;
        assert_eq!(validate_config(&config), Ok(()));
    }

    #[test]
    fn accepts_shipped_stage_list() {
        let mut config = base_config();
        config.classifier.stages = KNOWN_CLASSIFIER_STAGES
            .iter()
            .map(|stage| (*stage).to_string())
            .collect();
        assert_eq!(validate_config(&config), Ok(()));
    }

    #[test]
    fn rejects_empty_tier_model() {
        let mut config = base_config();
        config.tiers.get_mut(&ComplexityTier::Hard).unwrap().model = "   ".to_string();
        let error = validate_config(&config).unwrap_err();
        assert!(
            error.contains("tiers.Hard.model must not be empty"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_missing_route_and_invalid_thresholds() {
        let mut config = base_config();
        config.tiers.remove(&ComplexityTier::Hard);
        config.quality.minimum_score = f32::NAN;
        config.cache.similarity_threshold = 1.5;
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("tiers.Hard must be configured"), "{error}");
        assert!(error.contains("quality.minimum_score"), "{error}");
        assert!(error.contains("cache.similarity_threshold"), "{error}");
    }

    #[test]
    fn rejects_a_base_url_that_cannot_be_extended_with_a_path() {
        let mut config = base_config();
        config.provider.base_url = "https://example.com/api?tenant=test".to_owned();
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("provider.base_url must not contain a query or fragment"));
    }

    #[test]
    fn rejects_unknown_classifier_stage() {
        let mut config = base_config();
        config.classifier.stages = vec!["override".to_string(), "vibes".to_string()];
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("unknown stage 'vibes'"), "{error}");
        assert!(error.contains("known stages:"), "{error}");
    }

    #[test]
    fn rejects_duplicate_classifier_stage() {
        let mut config = base_config();
        config.classifier.stages = vec!["heuristic".to_string(), "heuristic".to_string()];
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("duplicate stage 'heuristic'"), "{error}");
    }

    #[test]
    fn rejects_zero_timeout_on_enabled_endpoint() {
        let mut config = base_config();
        config.classifier.local_llm.enabled = true;
        config.classifier.local_llm.model = "qwen3:1.7b".to_string();
        config.classifier.local_llm.base_url = "http://127.0.0.1:11434/v1".to_string();
        config.classifier.local_llm.timeout_ms = 0;
        let error = validate_config(&config).unwrap_err();
        assert!(
            error.contains("classifier.local_llm.timeout_ms must be greater than 0"),
            "{error}"
        );
    }

    #[test]
    fn allows_zero_timeout_on_disabled_endpoint() {
        let mut config = base_config();
        config.classifier.local_llm.timeout_ms = 0;
        assert_eq!(validate_config(&config), Ok(()));
    }

    #[test]
    fn rejects_invalid_provider_base_url() {
        let mut config = base_config();
        config.provider.base_url = "not a url".to_string();
        let error = validate_config(&config).unwrap_err();
        assert!(
            error.contains("provider.base_url is not a valid URL"),
            "{error}"
        );
    }

    #[test]
    fn rejects_non_http_scheme() {
        let mut config = base_config();
        config.provider.base_url = "ftp://openrouter.ai/api/v1".to_string();
        let error = validate_config(&config).unwrap_err();
        assert!(
            error.contains("provider.base_url must use http or https"),
            "{error}"
        );
    }

    #[test]
    fn enabled_endpoint_requires_model_and_base_url() {
        let mut config = base_config();
        config.classifier.cloud_llm.enabled = true;
        config.classifier.cloud_llm.timeout_ms = 1500;
        let error = validate_config(&config).unwrap_err();
        assert!(
            error.contains("classifier.cloud_llm.model must not be empty"),
            "{error}"
        );
        assert!(
            error.contains("classifier.cloud_llm.base_url must not be empty"),
            "{error}"
        );
    }

    /// Every band comparison is false when either side is NaN, and TOML has a
    /// `nan` float literal that `toml` 0.9 accepts. So `standard_max = nan`
    /// passed all four order checks and the gateway started normally — then
    /// `band_tier`'s `<= NaN` tests all failed, so every model in the affected
    /// price slice fell through to the strongest tier. The message this
    /// function emits asserts a strict ordering, so finiteness has to be part of
    /// the check.
    #[test]
    fn rejects_non_finite_band_bounds() {
        for (field, value) in [
            ("trivial", f64::NAN),
            ("simple", f64::NAN),
            ("standard", f64::NAN),
            ("reasoning", f64::NAN),
            ("reasoning", f64::INFINITY),
        ] {
            let mut config = base_config();
            match field {
                "trivial" => config.routing.bands.trivial_max = value,
                "simple" => config.routing.bands.simple_max = value,
                "standard" => config.routing.bands.standard_max = value,
                _ => config.routing.bands.reasoning_max = value,
            }
            let error = validate_config(&config)
                .expect_err("{field} = {value} must be rejected at startup");
            assert!(
                error.contains("routing.bands must be finite"),
                "unhelpful error for {field} = {value}: {error}"
            );
        }
    }

    /// The consequence the check above exists to prevent, recorded directly:
    /// with a NaN bound, a mid-priced model skips a tier, because every
    /// `<= NaN` test is false and the comparison falls through to the next band
    /// down. That is a silent, whole-catalog re-routing to expensive models.
    #[test]
    fn a_nan_band_bound_would_shift_every_model_up_a_tier() {
        let bands = miser_types::RoutingBands {
            standard_max: f64::NAN,
            ..Default::default()
        };
        // 0.20/M sits between simple_max (0.09) and standard_max (0.36).
        assert_eq!(
            crate::catalog::band_tier(0.20, &miser_types::RoutingBands::default()),
            miser_types::ComplexityTier::Standard,
            "test premise: with finite bounds 0.20/M is Standard"
        );
        assert_eq!(
            crate::catalog::band_tier(0.20, &bands),
            miser_types::ComplexityTier::Hard,
            "with standard_max = NaN the Standard test is false, so 0.20/M falls \
             through to the next band -- a silent upgrade to a more expensive tier"
        );
    }

    #[test]
    fn reports_all_errors_at_once() {
        let mut config = base_config();
        config
            .tiers
            .get_mut(&ComplexityTier::Trivial)
            .unwrap()
            .model = String::new();
        config.classifier.stages = vec!["nope".to_string()];
        config.classifier.local_llm.enabled = true;
        config.classifier.local_llm.model = "qwen3:1.7b".to_string();
        config.classifier.local_llm.base_url = "http://127.0.0.1:11434/v1".to_string();
        config.classifier.local_llm.timeout_ms = 0;
        config.provider.base_url = ":::".to_string();
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("tiers.Trivial.model"), "{error}");
        assert!(error.contains("unknown stage 'nope'"), "{error}");
        assert!(error.contains("classifier.local_llm.timeout_ms"), "{error}");
        assert!(error.contains("provider.base_url"), "{error}");
        assert_eq!(error.matches("  - ").count(), 4, "{error}");
    }
}
