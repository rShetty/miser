use serde::{Deserialize, Serialize};

use super::*;

const MAX_FIELDS: usize = 256;
const MAX_FIELD_BYTES: usize = 262_144;
const MAX_FINDINGS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NlpEntity {
    PersonName,
    PostalAddress,
    Phone,
    DateOfBirth,
    Iban,
    UsBankAccount,
    UsPassport,
    InPassport,
    MedicationRequest,
}

impl NlpEntity {
    const ALL: [Self; 9] = [
        Self::PersonName,
        Self::PostalAddress,
        Self::Phone,
        Self::DateOfBirth,
        Self::Iban,
        Self::UsBankAccount,
        Self::UsPassport,
        Self::InPassport,
        Self::MedicationRequest,
    ];

    pub(super) fn from_rule(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|entity| entity.rule_name() == name)
    }

    fn rule_name(self) -> &'static str {
        match self {
            Self::PersonName => "person_name",
            Self::PostalAddress => "postal_address",
            Self::Phone => "phone",
            Self::DateOfBirth => "date_of_birth",
            Self::Iban => "iban",
            Self::UsBankAccount => "us_bank_account",
            Self::UsPassport => "us_passport",
            Self::InPassport => "in_passport",
            Self::MedicationRequest => "medication_request",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct NlpEntities(u16);

impl NlpEntities {
    pub(super) fn insert(&mut self, entity: NlpEntity) -> bool {
        let new = !self.contains(entity);
        self.0 |= 1 << entity as u8;
        new
    }

    pub(super) fn contains(self, entity: NlpEntity) -> bool {
        self.0 & (1 << entity as u8) != 0
    }

    pub(super) fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn iter(self) -> impl Iterator<Item = NlpEntity> {
        NlpEntity::ALL
            .into_iter()
            .filter(move |&entity| self.contains(entity))
    }
}

/// One complete logical field, in the same order used by inspection.
#[derive(Serialize)]
pub struct NlpField {
    pub text: String,
    pub entities: Vec<NlpEntity>,
}

/// An annotation's half-open UTF-8 byte range within its original field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NlpSpan {
    pub entity: NlpEntity,
    pub start: usize,
    pub end: usize,
}

/// Untrusted wire annotations; inspected only after validating every field.
pub type NlpFindings = Vec<Vec<NlpSpan>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NlpPlan {
    Disabled,
    /// Monitor-only analysis; deterministically inspect if NLP is unavailable.
    Shadow,
    /// An enforcing policy must receive a complete valid result.
    Required,
}

impl DlpEngine {
    fn nlp_selection(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        pdf: Option<PdfScope>,
    ) -> (NlpPlan, NlpEntities) {
        let Some(selected) = self.policies.get(policy) else {
            return (NlpPlan::Disabled, NlpEntities::default());
        };
        let mut entities = selected
            .pick_scoped(direction, destination, pdf)
            .map_or_else(NlpEntities::default, |route| route.nlp_entities);
        let required = !entities.is_empty() && selected.mode == DlpMode::Enforce;
        for shadow in &selected.shadows {
            if let Some(route) = self.policies[shadow].pick_scoped(direction, destination, pdf) {
                entities.0 |= route.nlp_entities.0;
            }
        }
        let plan = if required {
            NlpPlan::Required
        } else if entities.is_empty() {
            NlpPlan::Disabled
        } else {
            NlpPlan::Shadow
        };
        (plan, entities)
    }

    pub fn nlp_plan(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
    ) -> NlpPlan {
        self.nlp_selection(policy, direction, destination, None).0
    }

    pub(super) fn collect_nlp_fields(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        visit: impl FnOnce(&mut dyn FnMut(&str)),
    ) -> Vec<NlpField> {
        let entities = self.nlp_selection(policy, direction, destination, None).1;
        self.collect_fields_for_entities(entities, visit)
    }

    fn collect_fields_for_entities(
        &self,
        entities: NlpEntities,
        visit: impl FnOnce(&mut dyn FnMut(&str)),
    ) -> Vec<NlpField> {
        if entities.is_empty() {
            return Vec::new();
        }
        let mut fields = Vec::new();
        let mut bytes = 0usize;
        let mut too_large = false;
        visit(&mut |text| {
            if too_large {
                return;
            }
            bytes = bytes.saturating_add(text.len());
            if fields.len() == MAX_FIELDS || bytes > MAX_FIELD_BYTES.min(self.max_scan_bytes) {
                too_large = true;
                return;
            }
            fields.push(NlpField {
                text: text.to_owned(),
                entities: if text.is_empty() {
                    Vec::new()
                } else {
                    entities.iter().collect()
                },
            });
        });
        if too_large || bytes == 0 {
            Vec::new()
        } else {
            fields
        }
    }

    /// Whether these inline PDF fields are required, observational, or disabled.
    pub fn pdf_plan(&self, policy: &str, destination: DlpDestination, scope: PdfScope) -> NlpPlan {
        let Some(selected) = self.policies.get(policy) else {
            return NlpPlan::Disabled;
        };
        if selected
            .pick_scoped(DlpDirection::Input, destination, Some(scope))
            .is_some()
        {
            return if selected.mode == DlpMode::Enforce {
                NlpPlan::Required
            } else {
                NlpPlan::Shadow
            };
        }
        if selected.shadows.iter().any(|shadow| {
            self.policies[shadow]
                .pick_scoped(DlpDirection::Input, destination, Some(scope))
                .is_some()
        }) {
            NlpPlan::Shadow
        } else {
            NlpPlan::Disabled
        }
    }

    pub fn pdf_nlp_fields(
        &self,
        policy: &str,
        destination: DlpDestination,
        scope: PdfScope,
        fields: &[(String, String)],
    ) -> Vec<NlpField> {
        let entities = self
            .nlp_selection(policy, DlpDirection::Input, destination, Some(scope))
            .1;
        self.collect_fields_for_entities(entities, |visit| {
            for (_, text) in fields {
                visit(text);
            }
        })
    }

    /// Scan extracted PDF fields without modifying them. The second result is
    /// true when a governing redact verdict had to become a block.
    pub fn inspect_pdf_fields(
        &self,
        policy: &str,
        destination: DlpDestination,
        scope: PdfScope,
        fields: &mut [(String, String)],
        annotations: Option<&NlpFindings>,
    ) -> Result<(Outcome, bool), DlpError> {
        let annotations = self.validate_nlp_selection(
            self.nlp_selection(policy, DlpDirection::Input, destination, Some(scope)),
            annotations,
            |visit| {
                for (_, text) in fields.iter() {
                    visit(text);
                }
            },
        )?;
        let mut outcome = self.inspect_scoped_fields(
            policy,
            DlpDirection::Input,
            destination,
            Some(scope),
            None,
            annotations,
            |visit| {
                for (field, text) in fields {
                    visit(field, text);
                }
            },
        )?;
        let redact_blocked = outcome.action == DlpAction::Redact;
        if redact_blocked {
            outcome.action = DlpAction::Block;
        }
        Ok((outcome, redact_blocked))
    }

    pub fn pdf_inspection_failure(
        &self,
        policy: &str,
        destination: DlpDestination,
        scope: PdfScope,
        field: &str,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(selected) = self.policies.get(policy) else {
            return outcome;
        };
        if selected
            .pick_scoped(DlpDirection::Input, destination, Some(scope))
            .is_some()
        {
            outcome.action = if selected.mode == DlpMode::Enforce {
                DlpAction::Block
            } else {
                DlpAction::Tag
            };
            outcome.findings.push(pdf_failure_finding(field, scope));
        }
        for name in &selected.shadows {
            if self.policies[name]
                .pick_scoped(DlpDirection::Input, destination, Some(scope))
                .is_some()
            {
                outcome.shadow.push(ShadowFinding {
                    policy: name.clone(),
                    findings: vec![pdf_failure_finding(field, scope)],
                });
            }
        }
        outcome
    }

    pub fn text_nlp_fields(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        text: &str,
    ) -> Vec<NlpField> {
        self.collect_nlp_fields(policy, direction, destination, |visit| visit(text))
    }

    pub fn inspect_text_with_nlp(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        field: &str,
        text: &mut String,
        annotations: Option<&NlpFindings>,
    ) -> Result<Outcome, DlpError> {
        self.inspect_annotated_fields(policy, direction, destination, None, annotations, |visit| {
            visit(field, text);
        })
    }

    pub fn request_nlp_fields(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
    ) -> Vec<NlpField> {
        self.collect_nlp_fields(policy, DlpDirection::Input, destination, |visit| {
            visit_request_fields(body, &mut |_, text| visit(text));
        })
    }

    pub fn response_nlp_fields(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
    ) -> Vec<NlpField> {
        self.collect_nlp_fields(policy, DlpDirection::Output, destination, |visit| {
            visit_response_fields(body, &mut |_, text| visit(text));
        })
    }

    pub fn inspect_request_with_nlp(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
        redactor: Option<&mut Redactor<'_>>,
        annotations: Option<&NlpFindings>,
    ) -> Result<Outcome, DlpError> {
        self.inspect_annotated_fields(
            policy,
            DlpDirection::Input,
            destination,
            redactor,
            annotations,
            |visit| {
                visit_request_fields(body, visit);
            },
        )
    }

    pub fn inspect_response_with_nlp(
        &self,
        policy: &str,
        destination: DlpDestination,
        body: &mut Value,
        redactor: Option<&mut Redactor<'_>>,
        annotations: Option<&NlpFindings>,
    ) -> Result<Outcome, DlpError> {
        self.inspect_annotated_fields(
            policy,
            DlpDirection::Output,
            destination,
            redactor,
            annotations,
            |visit| {
                visit_response_fields(body, visit);
            },
        )
    }

    pub(super) fn inspect_annotated_fields(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        redactor: Option<&mut Redactor<'_>>,
        annotations: Option<&NlpFindings>,
        mut visit_fields: impl FnMut(&mut dyn FnMut(&str, &mut String)),
    ) -> Result<Outcome, DlpError> {
        let annotations =
            self.validate_nlp(policy, direction, destination, annotations, |visit| {
                visit_fields(&mut |_, text| visit(text));
            })?;
        self.inspect_fields(
            policy,
            direction,
            destination,
            redactor,
            annotations,
            visit_fields,
        )
    }

    /// Validate the full batch before inspecting or mutating any original field.
    pub(super) fn validate_nlp<'a>(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        annotations: Option<&'a NlpFindings>,
        visit: impl FnOnce(&mut dyn FnMut(&str)),
    ) -> Result<Option<&'a [Vec<NlpSpan>]>, DlpError> {
        self.validate_nlp_selection(
            self.nlp_selection(policy, direction, destination, None),
            annotations,
            visit,
        )
    }

    fn validate_nlp_selection<'a>(
        &self,
        (plan, entities): (NlpPlan, NlpEntities),
        annotations: Option<&'a NlpFindings>,
        visit: impl FnOnce(&mut dyn FnMut(&str)),
    ) -> Result<Option<&'a [Vec<NlpSpan>]>, DlpError> {
        if plan == NlpPlan::Disabled || (plan == NlpPlan::Shadow && annotations.is_none()) {
            return Ok(None);
        }
        let mut positional = annotations.into_iter().flatten();
        let mut fields = 0usize;
        let mut bytes = 0usize;
        let mut count = 0usize;
        let mut malformed = false;
        visit(&mut |text| {
            fields += 1;
            bytes = bytes.saturating_add(text.len());
            if let Some(spans) = positional.next() {
                count = count.saturating_add(spans.len());
                malformed |= count > MAX_FINDINGS
                    || spans.iter().any(|span| {
                        !entities.contains(span.entity)
                            || span.start >= span.end
                            || text.get(span.start..span.end).is_none()
                    });
            } else {
                malformed |= annotations.is_some();
            }
        });
        malformed |= positional.next().is_some()
            || (annotations.is_none() && bytes != 0)
            || (annotations.is_some()
                && (fields > MAX_FIELDS || bytes > MAX_FIELD_BYTES.min(self.max_scan_bytes)));
        if malformed {
            return if plan == NlpPlan::Required {
                Err(DlpError::NlpUnavailable)
            } else {
                Ok(None)
            };
        }
        Ok(annotations.map(Vec::as_slice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEST: DlpDestination = DlpDestination::External;

    fn config() -> DlpConfig {
        serde_json::from_value(json!({
            "mode": "enforce",
            "default_policy": "test",
            "include_spans": true,
            "policies": {"test": {
                "direction": "both",
                "experimental_pii": true,
                "nlp_fallback": true,
                "on_match": "redact",
                "rules": ["person_name", "postal_address"],
                "allowlist": ["safe value"]
            }}
        }))
        .unwrap()
    }

    #[test]
    fn pdf_redact_blocks_without_mutation_and_explicit_block_takes_precedence() {
        let cfg = serde_json::from_value(json!({
            "mode": "enforce", "default_policy": "test", "policies": {"test": {
                "pdf_attachments": true, "on_match": "redact",
                "rules": {
                    "redact": {"pattern": "REDACTME"},
                    "block": {"pattern": "BLOCKME", "action": "block"}
                },
                "route": [{"direction": "input", "destinations": ["external"]}]
            }}
        }))
        .unwrap();
        let engine = DlpEngine::compile(&cfg).unwrap();
        assert_eq!(
            engine.pdf_plan("test", DEST, PdfScope::All),
            NlpPlan::Required
        );
        assert_eq!(
            engine.pdf_plan("test", DlpDestination::Internal, PdfScope::All),
            NlpPlan::Disabled
        );
        let mut fields = [("page".into(), "REDACTME".into())];
        let (outcome, redact_blocked) = engine
            .inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, None)
            .unwrap();
        assert!(outcome.is_blocked() && redact_blocked && !outcome.is_redacted());
        assert_eq!(fields[0].1, "REDACTME");
        let mut fields = [("page".into(), "REDACTME BLOCKME".into())];
        let (outcome, redact_blocked) = engine
            .inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, None)
            .unwrap();
        assert!(outcome.is_blocked() && !redact_blocked);
        assert_eq!(fields[0].1, "REDACTME BLOCKME");
    }

    #[test]
    fn pdf_monitor_and_shadows_use_their_own_opt_in_and_allowlist() {
        let cfg = serde_json::from_value(json!({
            "mode": "enforce", "default_policy": "test", "policies": {
                "test": {"rules": {"custom": {"pattern": "unsafe"}}, "on_match": "block",
                    "shadow_policies": ["included", "excluded"]},
                "included": {"mode": "monitor", "pdf_attachments": true, "on_match": "redact",
                    "rules": {"custom": {"pattern": "unsafe|safe"}}, "allowlist": ["safe"]},
                "excluded": {"mode": "monitor", "rules": {"custom": {"pattern": "unsafe|safe"}}}
            }
        }))
        .unwrap();
        let engine = DlpEngine::compile(&cfg).unwrap();
        assert_eq!(
            engine.pdf_plan("test", DEST, PdfScope::All),
            NlpPlan::Shadow
        );
        let mut fields = [("annotation".into(), "unsafe safe".into())];
        let (outcome, _) = engine
            .inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, None)
            .unwrap();
        assert_eq!(outcome.action, DlpAction::Allow);
        assert!(outcome.findings.is_empty());
        assert_eq!(outcome.shadow.len(), 1);
        assert_eq!(outcome.shadow[0].policy, "included");
        assert_eq!(outcome.shadow[0].findings[0].count, 1);
        let (monitor, _) = engine
            .inspect_pdf_fields("included", DEST, PdfScope::All, &mut fields, None)
            .unwrap();
        assert_eq!(monitor.action, DlpAction::Tag);
        assert_eq!(fields[0].1, "unsafe safe");
        let failed = engine.pdf_inspection_failure("test", DEST, PdfScope::All, "attachment");
        assert_eq!(failed.action, DlpAction::Allow);
        assert_eq!(failed.shadow[0].findings[0].rule, "pdf_inspection_failed");
        assert_eq!(
            engine
                .pdf_inspection_failure("included", DEST, PdfScope::All, "attachment")
                .action,
            DlpAction::Tag
        );
    }

    #[test]
    fn pdf_ocr_cannot_enable_attachment_scanning_by_itself() {
        let cfg = serde_json::from_value(json!({
            "mode": "enforce", "default_policy": "test", "policies": {"test": {
                "pdf_ocr": true, "direction": "input", "rules": ["email"]
            }}
        }))
        .unwrap();
        assert_eq!(
            DlpEngine::compile(&cfg).err().as_deref(),
            Some("DLP policy 'test' requires pdf_attachments for pdf_ocr")
        );
    }

    #[test]
    fn pdf_annotations_are_validated_and_scan_limit_is_enforced() {
        let mut cfg = config();
        let policy = cfg.policies.get_mut("test").unwrap();
        policy.pdf_attachments = true;
        policy.experimental_pii = None;
        policy.nlp_fallback = false;
        policy.nlp_entities = vec!["person_name".into()];
        policy.rules.remove("postal_address");
        let engine = DlpEngine::compile(&cfg).unwrap();
        let mut fields = [("annotation".into(), "Éva Choi".into())];
        assert_eq!(
            engine
                .pdf_nlp_fields("test", DEST, PdfScope::All, &fields)
                .len(),
            1
        );
        let malformed = vec![vec![NlpSpan {
            entity: NlpEntity::PersonName,
            start: 1,
            end: 4,
        }]];
        assert_eq!(
            engine.inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, Some(&malformed)),
            Err(DlpError::NlpUnavailable)
        );
        let valid = vec![vec![span(&fields[0].1, "Éva Choi")]];
        let (outcome, redact_blocked) = engine
            .inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, Some(&valid))
            .unwrap();
        assert!(outcome.is_blocked() && redact_blocked);
        assert_eq!(outcome.findings[0].field, "annotation");
        assert_eq!(fields[0].1, "Éva Choi");
        cfg.max_scan_bytes = 4;
        let policy = cfg.policies.get_mut("test").unwrap();
        policy.nlp_entities.clear();
        policy.experimental_pii = Some(true);
        let engine = DlpEngine::compile(&cfg).unwrap();
        assert_eq!(
            engine.inspect_pdf_fields("test", DEST, PdfScope::All, &mut fields, None),
            Err(DlpError::TooLarge)
        );
        assert!(
            engine
                .pdf_inspection_failure("test", DEST, PdfScope::All, "attachment")
                .is_blocked()
        );
        cfg.policies.get_mut("test").unwrap().direction = DlpDirection::Output;
        assert!(DlpEngine::compile(&cfg).is_err());
    }

    fn span(text: &str, needle: &str) -> NlpSpan {
        let start = text.find(needle).unwrap();
        NlpSpan {
            entity: NlpEntity::PersonName,
            start,
            end: start + needle.len(),
        }
    }

    #[test]
    fn annotations_extend_but_do_not_replace_deterministic_hits() {
        let engine = DlpEngine::compile(&config()).unwrap();
        let text = "🌿 Please contact Dr. Élodine O’Vesper; novra gleth and safe value";
        let covered = span(text, "Élodine");
        let extension = span(text, "O’Vesper; novra");
        let separate = span(text, "gleth");
        let allowed = span(text, "safe value");
        let mut body = json!({"messages": [{"content": text}, {"content": ""}]});
        let fields = engine.request_nlp_fields("test", DEST, &mut body);
        assert_eq!(fields[0].text, text);
        assert_eq!(fields[0].entities, [NlpEntity::PersonName]);
        assert!(fields[1].entities.is_empty());
        let annotations = vec![
            vec![
                covered,
                extension.clone(),
                separate.clone(),
                separate,
                allowed,
            ],
            vec![],
        ];
        let outcome = engine
            .inspect_request_with_nlp("test", DEST, &mut body, None, Some(&annotations))
            .unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            "🌿 Please contact Dr. [REDACTED:person_name] [REDACTED:person_name] and safe value"
        );
        assert_eq!(outcome.findings[0].count, 3);
        assert_eq!(
            outcome.findings[0].spans[1],
            MatchSpan {
                start: extension.start,
                len: extension.end - extension.start
            }
        );
    }

    #[test]
    fn invalid_batches_fail_before_modifying_any_field() {
        let engine = DlpEngine::compile(&config()).unwrap();
        let text = "é novra";
        let original = json!({"messages": [{"content": "novra"}, {"content": text}]});
        let valid = span(text, "novra");
        for invalid in [
            NlpSpan {
                start: 1,
                ..valid.clone()
            },
            NlpSpan {
                end: text.len() + 1,
                ..valid.clone()
            },
            NlpSpan {
                entity: NlpEntity::PostalAddress,
                ..valid
            },
        ] {
            let mut body = original.clone();
            let annotations = vec![vec![span("novra", "novra")], vec![invalid]];
            assert_eq!(
                engine.inspect_request_with_nlp("test", DEST, &mut body, None, Some(&annotations)),
                Err(DlpError::NlpUnavailable)
            );
            assert_eq!(body, original);
        }
        let mut body = original.clone();
        let incomplete = vec![vec![]];
        assert_eq!(
            engine.inspect_request_with_nlp("test", DEST, &mut body, None, Some(&incomplete)),
            Err(DlpError::NlpUnavailable)
        );
        assert_eq!(
            engine.inspect_request("test", &mut body),
            Err(DlpError::NlpUnavailable)
        );
        assert!(
            serde_json::from_value::<NlpSpan>(json!({"entity":"unknown","start":0,"end":1}))
                .is_err()
        );
    }

    #[test]
    fn best_effort_monitor_and_legacy_enforcement_keep_deterministic_findings() {
        let text = "🌿 Please contact Dr. Élodine O’Vesper; novra";
        let mut config = config();
        config.mode = DlpMode::Monitor;
        let engine = DlpEngine::compile(&config).unwrap();
        assert_eq!(
            engine.nlp_plan("test", DlpDirection::Input, DEST),
            NlpPlan::Shadow
        );
        let mut body = json!({"messages": [{"content": text}]});
        let outcome = engine.inspect_request("test", &mut body).unwrap();
        assert_eq!(outcome.action, DlpAction::Tag);
        assert_eq!(body["messages"][0]["content"], text);
        config.mode = DlpMode::Enforce;
        config.policies.get_mut("test").unwrap().nlp_fallback = false;
        let engine = DlpEngine::compile(&config).unwrap();
        let annotations = vec![vec![span(text, "novra")]];
        let outcome = engine
            .inspect_request_with_nlp("test", DEST, &mut body, None, Some(&annotations))
            .unwrap();
        assert_eq!(outcome.findings[0].count, 1);
        assert_eq!(
            body["messages"][0]["content"],
            "🌿 Please contact Dr. [REDACTED:person_name]; novra"
        );
    }

    #[test]
    fn primary_and_shadow_share_a_batch_without_sharing_rule_actions() {
        let config = serde_json::from_value(json!({
            "mode": "enforce", "default_policy": "primary",
            "policies": {
                "primary": {"nlp_entities": ["phone", "date_of_birth"],
                    "rules": {"phone": {"action":"redact"}, "date_of_birth": {"action":"redact"}},
                    "shadow_policies": ["shadow"]},
                "shadow": {"mode": "monitor", "nlp_entities": ["medication_request", "phone"],
                    "rules": {"medication_request": {"action":"block"}, "phone": {"action":"block"}}}
            }
        })).unwrap();
        let engine = DlpEngine::compile(&config).unwrap();
        let text = "📋 DOB: 12 May 1987; call +44 7700 900123. Maren asked for an insulin refill.";
        let mut body = json!({"messages":[{"content":text}]});
        let fields = engine.request_nlp_fields("primary", DEST, &mut body);
        assert_eq!(
            fields[0].entities,
            [
                NlpEntity::Phone,
                NlpEntity::DateOfBirth,
                NlpEntity::MedicationRequest
            ]
        );
        let findings = vec![vec![
            NlpSpan {
                entity: NlpEntity::Phone,
                ..span(text, "+44 7700 900123")
            },
            NlpSpan {
                entity: NlpEntity::DateOfBirth,
                ..span(text, "12 May 1987")
            },
            NlpSpan {
                entity: NlpEntity::MedicationRequest,
                ..span(text, "Maren asked for an insulin refill")
            },
        ]];
        let result = engine
            .inspect_request_with_nlp("primary", DEST, &mut body, None, Some(&findings))
            .unwrap();
        assert_eq!(result.action, DlpAction::Redact);
        assert_eq!(
            body["messages"][0]["content"],
            "📋 DOB: [REDACTED:date_of_birth]; call [REDACTED:phone]. Maren asked for an insulin refill."
        );
        assert!(
            result.shadow[0]
                .findings
                .iter()
                .any(|finding| finding.rule == "medication_request")
        );
    }

    #[test]
    fn compile_rejects_mistyped_or_unbacked_analyzer_labels() {
        for (labels, rules, message) in [
            (
                json!(["date_of_birth", "date_of_birth"]),
                json!(["date_of_birth"]),
                "repeats NLP entity",
            ),
            (json!(["ssn"]), json!(["ssn"]), "unsupported NLP entity"),
            (
                json!(["iban"]),
                json!(["ssn"]),
                "needs a matching built-in rule",
            ),
            (
                json!(["phone"]),
                json!({"phone": {"pattern":"custom"}}),
                "needs a matching built-in rule",
            ),
        ] {
            let config = serde_json::from_value(json!({"mode":"enforce", "default_policy":"test",
                "policies":{"test": {"nlp_entities":labels, "rules":rules}}}))
            .unwrap();
            assert!(DlpEngine::compile(&config).err().unwrap().contains(message));
        }
    }

    #[test]
    fn prepared_sse_annotates_reassembled_fields() {
        let engine = DlpEngine::compile(&config()).unwrap();
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"é no\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"vra\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut prepared = stream::prepare_output_body(
            &engine,
            "test",
            DEST,
            "text/event-stream",
            body.as_bytes(),
        )
        .unwrap();
        let fields = prepared.nlp_fields();
        assert_eq!(fields[0].text, "é novra");
        let annotations = vec![vec![span(&fields[0].text, "novra")]];
        let scanned = prepared.scan(Some(&annotations)).unwrap();
        let rebuilt = std::str::from_utf8(&scanned.body).unwrap();
        assert!(rebuilt.contains("é [REDACTED:person_name]"));
        assert!(!rebuilt.contains("vra"));
        assert_eq!(
            scanned.outcome.findings[0].spans,
            [MatchSpan { start: 3, len: 5 }]
        );
    }
}
