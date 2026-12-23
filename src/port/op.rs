//! Names for the operations served by the HTTP translator.

/// Declare the vocabulary once; derive the type, the labels and the full set
/// from it.
macro_rules! ops {
    ($( $variant:ident => $label:literal ),+ $(,)?) => {
        /// One op the HTTP surface serves, identified by its stable label.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Op {
            $(
                #[doc = concat!("The `", $label, "` op.")]
                $variant,
            )+
        }

        impl Op {
            /// Every op, in declaration order.
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            /// The stable operation label.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $( Self::$variant => $label, )+ }
            }
        }
    };
}

ops! {
    // identity
    Whoami => "whoami",
    Capabilities => "capabilities",
    // memory
    Encode => "encode",
    EncodeVectorDirect => "encode_vector_direct",
    Recall => "recall",
    MemoryList => "memory_list",
    MemoryInspect => "memory_inspect",
    MemoryFeedback => "memory_feedback",
    MemorySpeakers => "memory_speakers",
    Forget => "forget",
    Subscribe => "subscribe",
    // reasoning
    Plan => "plan",
    Reason => "reason",
    // memory graph
    Link => "link",
    Unlink => "unlink",
    GraphFetch => "graph_fetch",
    // typed-graph entities
    CreateEntity => "create_entity",
    ListEntities => "list_entities",
    EntityTypeList => "entity_type_list",
    ResolveEntity => "resolve_entity",
    GetEntity => "get_entity",
    UpdateEntity => "update_entity",
    RenameEntity => "rename_entity",
    MergeEntities => "merge_entities",
    UnmergeEntity => "unmerge_entity",
    TombstoneEntity => "tombstone_entity",
    Traverse => "traverse",
    // typed-graph relations
    CreateRelation => "create_relation",
    ListRelations => "list_relations",
    GetRelation => "get_relation",
    SupersedeRelation => "supersede_relation",
    TombstoneRelation => "tombstone_relation",
    // typed-graph statements
    CreateStatement => "create_statement",
    ListStatements => "list_statements",
    GetStatement => "get_statement",
    SupersedeStatement => "supersede_statement",
    RetractStatement => "retract_statement",
    TombstoneStatement => "tombstone_statement",
    StatementHistory => "statement_history",
    // schema
    GetSchema => "get_schema",
    ListSchemas => "list_schemas",
    UploadSchema => "upload_schema",
    ReplaceSchema => "replace_schema",
    DropSchema => "drop_schema",
    ValidateSchema => "validate_schema",
    ExtractorList => "extractor_list",
    MaterializeProcedural => "materialize_procedural",
    // spaces
    CreateSpace => "create_space",
    ListSpaces => "list_spaces",
    SpaceState => "space_state",
    SpaceStatus => "space_status",
    DeleteSpace => "delete_space",
    // sessions
    CreateSession => "create_session",
    ListSessions => "list_sessions",
    DeleteSession => "delete_session",
    // query introspection
    QueryExplain => "query_explain",
    QueryTrace => "query_trace",
    // BYOK provider credentials
    LlmCredentialPut => "llm_credential_put",
    LlmCredentialGet => "llm_credential_get",
    LlmCredentialDelete => "llm_credential_delete",
    LlmCredentialVerify => "llm_credential_verify",
}

#[cfg(test)]
mod tests {
    use super::Op;

    /// Two ops sharing a label put two verbs in one row, which makes both
    /// unreadable and either unbillable.
    #[test]
    fn every_op_has_its_own_label() {
        let mut labels: Vec<&str> = Op::ALL.iter().map(|o| o.as_str()).collect();
        labels.sort_unstable();
        let before = labels.len();
        labels.dedup();
        assert_eq!(before, labels.len(), "duplicate op label");
    }

    /// The labels are a dimension in somebody's analytics store, so they stay
    /// in one shape: lowercase snake_case, no spaces, no punctuation.
    #[test]
    fn labels_are_snake_case() {
        for op in Op::ALL {
            let label = op.as_str();
            assert!(
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "`{label}` is not a snake_case label"
            );
        }
    }
}
