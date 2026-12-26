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
    ) -> (NlpPlan, NlpEntities) {
        let Some(selected) = self.policies.get(policy) else {
            return (NlpPlan::Disabled, NlpEntities::default());
        };
        let mut entities = selected
            .pick(direction, destination)
            .map_or_else(NlpEntities::default, |route| route.nlp_entities);
        let required = !entities.is_empty() && selected.mode == DlpMode::Enforce;
        for shadow in &selected.shadows {
            if let Some(route) = self.policies[shadow].pick(direction, destination) {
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
        self.nlp_selection(policy, direction, destination).0
    }

    pub(super) fn collect_nlp_fields(
        &self,
        policy: &str,
        direction: DlpDirection,
        destination: DlpDestination,
        visit: impl FnOnce(&mut dyn FnMut(&str)),
    ) -> Vec<NlpField> {
        let entities = self.nlp_selection(policy, direction, destination).1;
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
        let (plan, entities) = self.nlp_selection(policy, direction, destination);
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
