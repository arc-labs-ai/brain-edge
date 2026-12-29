//! Operation accounting and write derivation receipts on the HTTP surface.
//!
//! Operation accounting records which operation ran, where its time went, what it read and
//! wrote, and how it ended. The identity it ran under is not repeated here —
//! `GET /v1/whoami` reports that — and Brain's internal namespace and space
//! ids never leave the edge. Every enumerated value is a lowercase name.

// Field names are the API; see `dto/space.rs` for the manifest note.
#![allow(missing_docs)]

use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use brain_db_sdk::wire::envelope::{ProviderUsage, ReceiptOutcome, SchemaDecl};
use brain_db_sdk::wire::opcode::Opcode;
use brain_db_sdk::wire::types::{
    AdmissionDiagnostic, AdmissionDisposition, AdmissionReason, AdmitFailure, AdmitReceiptRowView,
    AdmitReceiptView, AssertionId, ComposeFailure, ComposeReceiptRowView, ComposeReceiptView,
    DerivationReceiptView, DetectFailure, DetectReceiptView, DetectedSpanView, ErrorCodeWire,
    InspectPage, InspectReceiptView, OpenedRoleView, ReceiptRows, SlotDowngradeView,
};
use brain_db_sdk::{BrainError, Receipt};
use serde::de::value::{Error as DecodeError, U16Deserializer};
use serde::{Deserialize, Serialize};

use crate::error::engine_code_slug;
use crate::wire_text::Hex;

/// Receipt stage names, indexed by Brain's stage code.
const STAGES: [&str; 12] = [
    "queue", "admit", "route", "embed", "plan", "retrieve", "rank", "wal", "apply", "index",
    "execute", "respond",
];

/// Operation names, by the request opcode Brain records on the receipt.
const OPERATIONS: &[(Opcode, &str)] = &[
    (Opcode::EncodeReq, "encode"),
    (Opcode::RecallReq, "recall"),
    (Opcode::PlanReq, "plan"),
    (Opcode::ReasonReq, "reason"),
    (Opcode::ForgetReq, "forget"),
    (Opcode::MemorySupersedeReq, "memory_supersede"),
    (Opcode::RestoreReq, "restore"),
    (Opcode::ReextractReq, "reextract"),
    (Opcode::LinkReq, "link"),
    (Opcode::UnlinkReq, "unlink"),
    (Opcode::MemoryListReq, "memory_list"),
    (Opcode::MemoryInspectReq, "memory_inspect"),
    (Opcode::MemoryFeedbackReq, "memory_feedback"),
    (Opcode::MemorySpeakersReq, "memory_speakers"),
    (Opcode::EncodeVectorDirectReq, "encode_vector_direct"),
    (Opcode::SubscribeReq, "subscribe"),
    (Opcode::UnsubscribeReq, "unsubscribe"),
    (Opcode::TxnBegin, "txn_begin"),
    (Opcode::TxnCommit, "txn_commit"),
    (Opcode::TxnAbort, "txn_abort"),
    (Opcode::SpaceCreateReq, "space_create"),
    (Opcode::SpaceListReq, "space_list"),
    (Opcode::SpaceDeleteReq, "space_delete"),
    (Opcode::SessionCreateReq, "session_create"),
    (Opcode::SessionListReq, "session_list"),
    (Opcode::SessionDeleteReq, "session_delete"),
    (Opcode::LlmCredentialPutReq, "llm_credential_put"),
    (Opcode::LlmCredentialGetReq, "llm_credential_get"),
    (Opcode::LlmCredentialDeleteReq, "llm_credential_delete"),
    (Opcode::LlmCredentialVerifyReq, "llm_credential_verify"),
    (Opcode::EmbedCredentialPutReq, "embed_credential_put"),
    (Opcode::EmbedCredentialGetReq, "embed_credential_get"),
    (Opcode::EmbedCredentialDeleteReq, "embed_credential_delete"),
    (Opcode::SpaceStateReq, "space_state"),
    (Opcode::SpaceStatusReq, "space_status"),
    (Opcode::ReceiptLookupReq, "receipt_lookup"),
    (Opcode::GetCapabilitiesReq, "get_capabilities"),
    (Opcode::SchemaUploadReq, "schema_upload"),
    (Opcode::SchemaGetReq, "schema_get"),
    (Opcode::SchemaListReq, "schema_list"),
    (Opcode::SchemaValidateReq, "schema_validate"),
    (Opcode::SchemaDropReq, "schema_drop"),
    (Opcode::SchemaReplaceReq, "schema_replace"),
    (Opcode::ExtractorListReq, "extractor_list"),
    (Opcode::EntityCreateReq, "entity_create"),
    (Opcode::EntityGetReq, "entity_get"),
    (Opcode::EntityResolveReq, "entity_resolve"),
    (Opcode::EntityListReq, "entity_list"),
    (Opcode::EntityUpdateReq, "entity_update"),
    (Opcode::EntityRenameReq, "entity_rename"),
    (Opcode::EntityMergeReq, "entity_merge"),
    (Opcode::EntityUnmergeReq, "entity_unmerge"),
    (Opcode::EntityTombstoneReq, "entity_tombstone"),
    (Opcode::EntityTypeListReq, "entity_type_list"),
    (Opcode::StatementCreateReq, "statement_create"),
    (Opcode::StatementGetReq, "statement_get"),
    (Opcode::StatementListReq, "statement_list"),
    (Opcode::StatementSupersedeReq, "statement_supersede"),
    (Opcode::StatementTombstoneReq, "statement_tombstone"),
    (Opcode::StatementRetractReq, "statement_retract"),
    (Opcode::StatementHistoryReq, "statement_history"),
    (
        Opcode::StatementResolveConflictReq,
        "statement_resolve_conflict",
    ),
    (Opcode::StatementVoidReq, "statement_void"),
    (Opcode::StatementRetierReq, "statement_retier"),
    (Opcode::RelationCreateReq, "relation_create"),
    (Opcode::RelationListFromReq, "relation_list_from"),
    (Opcode::RelationListToReq, "relation_list_to"),
    (Opcode::RelationGetReq, "relation_get"),
    (Opcode::RelationSupersedeReq, "relation_supersede"),
    (Opcode::RelationTombstoneReq, "relation_tombstone"),
    (Opcode::RelationTraverseReq, "relation_traverse"),
    (Opcode::QueryExplainReq, "query_explain"),
    (Opcode::QueryTraceReq, "query_trace"),
    (Opcode::GraphFetchReq, "graph_fetch"),
    (Opcode::MaterializeProceduralReq, "materialize_procedural"),
    (
        Opcode::AdminListMergeProposalsReq,
        "admin_list_merge_proposals",
    ),
];

/// The name of the operation `op` identifies; `unknown` for one this edge
/// does not know.
#[must_use]
pub fn operation_name(op: u16) -> &'static str {
    OPERATIONS
        .iter()
        .find_map(|(opcode, name)| (opcode.as_u16() == op).then_some(*name))
        .unwrap_or("unknown")
}

/// `receipt` on a JSON response, an SSE `receipt` event and a problem body.
#[derive(Debug, Serialize)]
pub struct ReceiptDto {
    /// The operation Brain ran, by name (`encode`, `recall`, ...).
    pub op: &'static str,
    /// Brain's id for this request (32 lowercase hex digits), also sent as
    /// the `brain-server-request-id` header.
    pub server_request_id: String,
    /// `true` when Brain answered from an earlier request with the same
    /// idempotency key rather than running the operation again.
    pub replayed: bool,
    /// Microseconds spent per pipeline stage, keyed by stage name.
    pub stages_us: BTreeMap<&'static str, u64>,
    pub total_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memories_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memories_written: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_scanned: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embed_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hits: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_misses: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub provider_usage: Vec<ProviderUsageDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_decl: Option<SchemaDeclDto>,
    pub outcome: ReceiptOutcomeDto,
}

/// One model's share of the provider calls an operation made.
#[derive(Debug, Serialize)]
pub struct ProviderUsageDto {
    pub model: String,
    pub calls: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
}

/// The schema declaration an operation touched.
#[derive(Debug, Serialize)]
pub struct SchemaDeclDto {
    pub kind: SchemaDeclKindDto,
    pub id: u64,
}

/// What kind of declaration [`SchemaDeclDto`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaDeclKindDto {
    EntityType,
    Predicate,
    RelationType,
    Unknown,
}

impl From<u8> for SchemaDeclKindDto {
    fn from(kind: u8) -> Self {
        match kind {
            1 => Self::EntityType,
            2 => Self::Predicate,
            3 => Self::RelationType,
            _ => Self::Unknown,
        }
    }
}

/// How the operation ended. A refusal or failure names Brain's error code.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReceiptOutcomeDto {
    Ok,
    Refused { code: &'static str },
    Failed { code: &'static str },
}

impl TryFrom<ReceiptOutcome> for ReceiptOutcomeDto {
    type Error = BrainError;

    fn try_from(outcome: ReceiptOutcome) -> Result<Self, Self::Error> {
        let name = |code| {
            ErrorCodeWire::deserialize(U16Deserializer::<DecodeError>::new(code))
                .map(engine_code_slug)
                .map_err(|error| BrainError::Protocol(format!("invalid receipt outcome: {error}")))
        };
        Ok(match outcome {
            ReceiptOutcome::Ok => Self::Ok,
            ReceiptOutcome::Refused { code } => Self::Refused { code: name(code)? },
            ReceiptOutcome::Failed { code } => Self::Failed { code: name(code)? },
        })
    }
}

impl From<&ProviderUsage> for ProviderUsageDto {
    fn from(usage: &ProviderUsage) -> Self {
        Self {
            model: usage.model.clone(),
            calls: usage.calls,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
        }
    }
}

impl From<&SchemaDecl> for SchemaDeclDto {
    fn from(decl: &SchemaDecl) -> Self {
        Self {
            kind: SchemaDeclKindDto::from(decl.kind),
            id: decl.id,
        }
    }
}

impl TryFrom<&Receipt> for ReceiptDto {
    type Error = BrainError;

    fn try_from(r: &Receipt) -> Result<Self, Self::Error> {
        let outcome = ReceiptOutcomeDto::try_from(r.outcome)?;
        Ok(Self {
            op: operation_name(r.op),
            server_request_id: r.server_request_id.to_string(),
            replayed: r.replayed,
            stages_us: r
                .stages_us
                .iter()
                .map(|(code, micros)| {
                    let name = STAGES.get(usize::from(*code)).copied().unwrap_or("unknown");
                    (name, *micros)
                })
                .collect(),
            total_us: r.total_us,
            memories_read: r.memories_read,
            memories_written: r.memories_written,
            rows_scanned: r.rows_scanned,
            bytes_read: r.bytes_read,
            bytes_written: r.bytes_written,
            provider_calls: r.provider_calls,
            embed_tokens: r.embed_tokens,
            cache_hits: r.cache_hits,
            cache_misses: r.cache_misses,
            provider_usage: r
                .provider_usage
                .iter()
                .map(ProviderUsageDto::from)
                .collect(),
            schema_version: r.schema_version,
            schema_decl: r.schema_decl.as_ref().map(SchemaDeclDto::from),
            outcome,
        })
    }
}

/// Bounded detect, compose and admit results for a published assertion set.
#[derive(Debug, Serialize)]
pub struct DerivationReceiptDto {
    pub schema_generation_id: String,
    pub detect: DetectReceiptDto,
    /// Compose outcomes retain their response-local refusal paths.
    pub compose: ComposeReceiptDto,
    pub admit: AdmitReceiptDto,
}

impl From<DerivationReceiptView> for DerivationReceiptDto {
    fn from(receipt: DerivationReceiptView) -> Self {
        Self {
            schema_generation_id: Hex::encode(&receipt.schema_generation_id),
            detect: receipt.detect.into(),
            compose: receipt.compose.into(),
            admit: receipt.admit.into(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectReceiptDto {
    NotRun,
    Failed(DetectFailure),
    Completed {
        findings: ReceiptRows<DetectedSpanView>,
    },
}

impl From<DetectReceiptView> for DetectReceiptDto {
    fn from(receipt: DetectReceiptView) -> Self {
        match receipt {
            DetectReceiptView::NotRun => Self::NotRun,
            DetectReceiptView::Failed(reason) => Self::Failed(reason),
            DetectReceiptView::Completed { findings } => Self::Completed { findings },
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposeReceiptDto {
    NotRun,
    Failed(ComposeFailure),
    Completed {
        used: ReceiptRows<u32>,
        unused: ReceiptRows<u32>,
        outcomes: ReceiptRows<ComposeReceiptRowView>,
        /// The referring roles decoded facts kept open: at most 64 rows and
        /// their total.
        opened: ReceiptRows<OpenedRoleView>,
    },
}

impl From<ComposeReceiptView> for ComposeReceiptDto {
    fn from(receipt: ComposeReceiptView) -> Self {
        match receipt {
            ComposeReceiptView::NotRun => Self::NotRun,
            ComposeReceiptView::Failed(reason) => Self::Failed(reason),
            ComposeReceiptView::Completed {
                used,
                unused,
                outcomes,
                opened,
            } => Self::Completed {
                used,
                unused,
                outcomes,
                opened,
            },
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmitReceiptDto {
    NotRun,
    Failed(AdmitFailure),
    Completed {
        outcomes: ReceiptRows<AdmitReceiptRowDto>,
        downgrades: ReceiptRows<SlotDowngradeView>,
        diagnostics: ReceiptRows<AdmissionDiagnostic>,
    },
}

impl From<AdmitReceiptView> for AdmitReceiptDto {
    fn from(receipt: AdmitReceiptView) -> Self {
        match receipt {
            AdmitReceiptView::NotRun => Self::NotRun,
            AdmitReceiptView::Failed(reason) => Self::Failed(reason),
            AdmitReceiptView::Completed {
                outcomes,
                downgrades,
                diagnostics,
            } => Self::Completed {
                outcomes: ReceiptRows::new(
                    outcomes
                        .rows()
                        .iter()
                        .copied()
                        .map(AdmitReceiptRowDto::from)
                        .collect(),
                    outcomes.total(),
                )
                .expect("projecting each outcome preserves the validated receipt counts"),
                downgrades,
                diagnostics,
            },
        }
    }
}

/// Rows from one inspection collection, with its HTTP continuation.
#[derive(Debug, Serialize)]
pub struct InspectPageDto<T> {
    pub rows: Vec<T>,
    pub total: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

impl<T> InspectPageDto<T> {
    pub fn from_page<U>(page: InspectPage<U>, convert: impl FnMut(U) -> T) -> Self {
        Self {
            total: page.total(),
            next: page
                .next()
                .map(|cursor| URL_SAFE_NO_PAD.encode(cursor.as_bytes())),
            rows: page.into_rows().into_iter().map(convert).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InspectReceiptDto {
    pub schema_generation_id: String,
    pub detect: InspectDetectReceiptDto,
    pub compose: InspectComposeReceiptDto,
    pub admit: InspectAdmitReceiptDto,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectDetectReceiptDto {
    NotRun,
    Failed(DetectFailure),
    Completed {
        findings: InspectPageDto<DetectedSpanView>,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectComposeReceiptDto {
    NotRun,
    Failed(ComposeFailure),
    Completed {
        used: InspectPageDto<u32>,
        unused: InspectPageDto<u32>,
        outcomes: InspectPageDto<ComposeReceiptRowView>,
        /// The referring roles decoded facts kept open: at most 64 rows and
        /// their total, never paged.
        opened: ReceiptRows<OpenedRoleView>,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectAdmitReceiptDto {
    NotRun,
    Failed(AdmitFailure),
    Completed {
        outcomes: InspectPageDto<AdmitReceiptRowDto>,
        downgrades: InspectPageDto<SlotDowngradeView>,
        diagnostics: InspectPageDto<AdmissionDiagnostic>,
    },
}

impl From<InspectReceiptView> for InspectReceiptDto {
    fn from(receipt: InspectReceiptView) -> Self {
        Self {
            schema_generation_id: Hex::encode(&receipt.schema_generation_id),
            detect: match receipt.detect {
                DetectReceiptView::NotRun => InspectDetectReceiptDto::NotRun,
                DetectReceiptView::Failed(reason) => InspectDetectReceiptDto::Failed(reason),
                DetectReceiptView::Completed { findings } => InspectDetectReceiptDto::Completed {
                    findings: InspectPageDto::from_page(findings, std::convert::identity),
                },
            },
            compose: match receipt.compose {
                ComposeReceiptView::NotRun => InspectComposeReceiptDto::NotRun,
                ComposeReceiptView::Failed(reason) => InspectComposeReceiptDto::Failed(reason),
                ComposeReceiptView::Completed {
                    used,
                    unused,
                    outcomes,
                    opened,
                } => InspectComposeReceiptDto::Completed {
                    used: InspectPageDto::from_page(used, std::convert::identity),
                    unused: InspectPageDto::from_page(unused, std::convert::identity),
                    outcomes: InspectPageDto::from_page(outcomes, std::convert::identity),
                    opened,
                },
            },
            admit: match receipt.admit {
                AdmitReceiptView::NotRun => InspectAdmitReceiptDto::NotRun,
                AdmitReceiptView::Failed(reason) => InspectAdmitReceiptDto::Failed(reason),
                AdmitReceiptView::Completed {
                    outcomes,
                    downgrades,
                    diagnostics,
                } => InspectAdmitReceiptDto::Completed {
                    outcomes: InspectPageDto::from_page(outcomes, Into::into),
                    downgrades: InspectPageDto::from_page(downgrades, std::convert::identity),
                    diagnostics: InspectPageDto::from_page(diagnostics, std::convert::identity),
                },
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AdmitReceiptRowDto {
    pub ordinal: u32,
    pub disposition: AdmissionDispositionDto,
}

impl From<AdmitReceiptRowView> for AdmitReceiptRowDto {
    fn from(row: AdmitReceiptRowView) -> Self {
        let disposition = match row.disposition {
            AdmissionDisposition::Admitted(id) => AdmissionDispositionDto::Admitted(id.into()),
            AdmissionDisposition::Dropped(reason) => AdmissionDispositionDto::Dropped(reason),
        };
        Self {
            ordinal: row.ordinal,
            disposition,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionDispositionDto {
    Admitted(AssertionIdDto),
    Dropped(AdmissionReason),
}

/// The exact identity of a derived assertion in HTTP JSON.
#[derive(Debug, Serialize)]
pub struct AssertionIdDto {
    pub memory_id: String,
    pub generation: String,
    pub ordinal: u32,
}

impl From<AssertionId> for AssertionIdDto {
    fn from(id: AssertionId) -> Self {
        Self {
            memory_id: id.memory_id.to_string(),
            generation: id.generation.to_string(),
            ordinal: id.ordinal,
        }
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use brain_db_sdk::ServerRequestId;

    fn receipt() -> Receipt {
        Receipt {
            op: Opcode::RecallReq.as_u16(),
            namespace: Some([0x11; 16]),
            space: Some([0x22; 16]),
            server_request_id: ServerRequestId(0xabc),
            replayed: false,
            stages_us: BTreeMap::from([(0, 5), (5, 40)]),
            total_us: 50,
            memories_read: Some(3),
            memories_written: None,
            rows_scanned: None,
            bytes_read: None,
            bytes_written: None,
            provider_calls: None,
            embed_tokens: None,
            cache_hits: None,
            cache_misses: None,
            provider_usage: Vec::new(),
            schema_version: None,
            schema_decl: Some(SchemaDecl { kind: 2, id: 9 }),
            outcome: ReceiptOutcome::Refused {
                code: ErrorCodeWire::InvalidArgument as u16,
            },
        }
    }

    /// Brain's namespace and space ids stay inside the edge; every enumerated
    /// value is a name.
    #[test]
    fn the_receipt_names_everything_and_carries_no_brain_ids() {
        let json = serde_json::to_value(ReceiptDto::try_from(&receipt()).unwrap()).unwrap();
        assert_eq!(json["op"], "recall");
        assert_eq!(
            json["server_request_id"],
            "00000000000000000000000000000abc"
        );
        assert_eq!(
            json["stages_us"],
            serde_json::json!({"queue": 5, "retrieve": 40})
        );
        assert_eq!(json["memories_read"], 3);
        assert_eq!(
            json["schema_decl"],
            serde_json::json!({"kind": "predicate", "id": 9})
        );
        assert_eq!(
            json["outcome"],
            serde_json::json!({"kind": "refused", "code": "invalid_argument"})
        );
        assert!(json.get("namespace").is_none(), "{json}");
        assert!(json.get("space").is_none(), "{json}");
        let text = json.to_string();
        assert!(!text.contains("2222"), "{text}");
    }

    #[test]
    fn an_unknown_operation_or_stage_is_named_unknown() {
        let mut r = receipt();
        r.op = 0x7fff;
        r.stages_us = BTreeMap::from([(200, 1)]);
        r.schema_decl = Some(SchemaDecl { kind: 99, id: 1 });
        let json = serde_json::to_value(ReceiptDto::try_from(&r).unwrap()).unwrap();
        assert_eq!(json["op"], "unknown");
        assert_eq!(json["stages_us"], serde_json::json!({"unknown": 1}));
        assert_eq!(json["schema_decl"]["kind"], "unknown");
    }

    /// A completed compose stage keeps each refusal's `detail` (present and
    /// `null` for a reason that records none) and the referring roles decoded
    /// facts kept open, with every nullable field present.
    #[test]
    fn a_compose_receipt_keeps_refusal_details_and_opened_roles() {
        use brain_db_sdk::wire::types::{
            ComposeDisposition, ComposeReason, ComposeRefusal, DesignationFailure,
            ReferenceLabelView, RefusalDetail, RefusalWords, StructuralSlot,
        };

        let refused = |ordinal, refusal| ComposeReceiptRowView {
            ordinal,
            outcome: ComposeDisposition::Rejected(refusal),
        };
        let receipt = ComposeReceiptView::Completed {
            used: ReceiptRows::new(vec![0], 1).unwrap(),
            unused: ReceiptRows::new(Vec::new(), 0).unwrap(),
            outcomes: ReceiptRows::new(
                vec![
                    refused(
                        0,
                        ComposeRefusal::new(
                            ComposeReason::QuoteNotFound,
                            "facts[0].quote".parse().unwrap(),
                        )
                        .unwrap(),
                    ),
                    refused(
                        1,
                        ComposeRefusal::unresolved(
                            "facts[1].roles[2]".parse().unwrap(),
                            RefusalDetail::Role {
                                relation: None,
                                slot: StructuralSlot::Qualifiers,
                                label: ReferenceLabelView::Described,
                                words: Some(RefusalWords::exact("the valve").unwrap()),
                                cause: DesignationFailure::Uncited,
                            },
                        ),
                    ),
                ],
                2,
            )
            .unwrap(),
            opened: ReceiptRows::new(
                vec![
                    OpenedRoleView::new(
                        2,
                        "facts[2].roles[0]".parse().unwrap(),
                        StructuralSlot::Subject,
                        ReferenceLabelView::Speaker,
                        None,
                        None,
                        brain_db_sdk::wire::types::PlacementFailure::NoAgent,
                    )
                    .unwrap(),
                ],
                1,
            )
            .unwrap(),
        };
        let json = serde_json::to_value(ComposeReceiptDto::from(receipt)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"completed": {
                "used": {"rows": [0], "total": 1, "returned": 1},
                "unused": {"rows": [], "total": 0, "returned": 0},
                "outcomes": {"rows": [
                    {"ordinal": 0, "outcome": {"rejected": {
                        "reason": "quote_not_found", "path": "facts[0].quote", "detail": null
                    }}},
                    {"ordinal": 1, "outcome": {"rejected": {
                        "reason": "invalid_reference", "path": "facts[1].roles[2]",
                        "detail": {
                            "kind": "role", "relation": null, "slot": "qualifiers",
                            "label": "described", "words": "the valve", "cause": "uncited"
                        }
                    }}}
                ], "total": 2, "returned": 2},
                "opened": {"rows": [
                    {"ordinal": 2, "path": "facts[2].roles[0]", "slot": "subject",
                     "label": "speaker", "key": null, "words": null, "cause": "no_agent"}
                ], "total": 1, "returned": 1}
            }})
        );
    }

    #[test]
    fn every_request_opcode_has_a_distinct_name() {
        let mut names: Vec<_> = OPERATIONS.iter().map(|(_, name)| *name).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total);
        assert_eq!(operation_name(Opcode::EncodeReq.as_u16()), "encode");
        assert_eq!(operation_name(Opcode::TxnCommit.as_u16()), "txn_commit");
    }
}
