//! The delegated-identity seam: what `act_as` does to a request, and what the
//! edge does with a verb that cannot carry one.

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use brain_db_sdk::wire::types::{
    ActAs, EncodeRequest, EntityUpdateRequest, ExtractorListRequest, MemoryInspectRequest,
    RecallRequest, SpacePermissions, StatementHistoryRequest, TxnAbortRequest, TxnCommitRequest,
    permissions,
};
use brain_db_sdk::{EncodeBuilder, RecallBuilder};
use brain_edge::port::{
    ResolvedCredential, SUBJECT_HEADER, SUBJECT_MAX_BYTES, subject_from_headers,
};

fn encode_request() -> EncodeRequest {
    EncodeBuilder::new("a memory").build()
}

fn recall_request() -> RecallRequest {
    RecallBuilder::new("a cue").build()
}

fn hosted() -> ResolvedCredential {
    hosted_for("")
}

/// The hosted identity, acting for one named end user.
fn hosted_for(subject: &str) -> ResolvedCredential {
    ResolvedCredential {
        credential: "service-principal".into(),
        tenant: Some("acme/prod".into()),
        act_as: Some(ActAs {
            namespace: "acme".into(),
            space: "support-bot:user123".into(),
            subject: subject.into(),
            grant: 0,
        }),
        key_space: None,
    }
}

fn self_host() -> ResolvedCredential {
    ResolvedCredential {
        credential: "brain_tenant_key".into(),
        tenant: None,
        act_as: None,
        key_space: None,
    }
}

#[test]
fn scoping_stamps_the_resolved_identity_onto_a_request() {
    let mut req = encode_request();
    hosted().scope(&mut req);
    let act_as = req.act_as.expect("hosted identity must reach the wire");
    assert_eq!(act_as.namespace, "acme");
    assert_eq!(act_as.space, "support-bot:user123");
}

#[test]
fn the_self_host_default_leaves_the_connection_as_the_identity() {
    let mut req = recall_request();
    self_host().scope(&mut req);
    assert!(
        req.act_as.is_none(),
        "self-host must not claim to act as anyone; Brain reads the identity \
         off the connection"
    );
}

/// The security property the whole seam rests on: a client cannot choose who
/// it acts as. A body that arrives carrying an `act_as` has it replaced by
/// what the resolver returned — including replaced with `None`.
#[test]
fn a_client_supplied_act_as_is_discarded() {
    let mut req = MemoryInspectRequest {
        memory_id: 7,
        section_limit: None,
        as_of: None,
        include: Vec::new(),
        trace: false,
        limit: None,
        cursors: None,
        act_as: Some(ActAs {
            namespace: "victim".into(),
            space: "victim-space".into(),
            subject: "victim-user".into(),
            grant: u32::MAX,
        }),
    };

    hosted_for("alice").scope(&mut req);
    let act_as = req.act_as.clone().expect("resolver identity");
    assert_eq!(
        act_as.namespace, "acme",
        "the forged namespace must not survive"
    );
    assert_eq!(act_as.grant, 0, "the forged grant must not survive");
    assert_eq!(
        act_as.subject, "alice",
        "the forged subject must not survive: a caller that could name another \
         end user's subject could read and erase that user's rows"
    );

    // And the same request against a self-host deployment loses it entirely,
    // rather than being forwarded to Brain as a delegation attempt.
    self_host().scope(&mut req);
    assert!(req.act_as.is_none(), "the forged identity must not survive");
}

#[test]
fn every_scoped_request_type_round_trips() {
    // One representative per request shape the handlers build differently:
    // builder-produced, DTO-produced, and struct-literal.
    let ident = hosted();
    let mut encode = encode_request();
    let mut recall = recall_request();
    let mut inspect = MemoryInspectRequest {
        memory_id: 1,
        section_limit: None,
        as_of: None,
        include: Vec::new(),
        trace: false,
        limit: None,
        cursors: None,
        act_as: None,
    };
    ident.scope(&mut encode);
    ident.scope(&mut recall);
    ident.scope(&mut inspect);
    assert!(encode.act_as.is_some() && recall.act_as.is_some() && inspect.act_as.is_some());
}

// --- the subject header -----------------------------------------------------

/// A header map carrying `raw` as the subject, bytes and all.
fn with_subject(raw: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        SUBJECT_HEADER,
        HeaderValue::from_bytes(raw).expect("a header value the http crate accepts"),
    );
    headers
}

/// The status and message a caller is actually handed for a refused subject.
async fn refusal(raw: &[u8]) -> (StatusCode, String) {
    let err = subject_from_headers(&with_subject(raw)).expect_err("must be refused");
    let response = err.into_response();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("the envelope IS json");
    assert_eq!(body["code"], "request.malformed");
    (
        status,
        body["detail"].as_str().expect("a message").to_owned(),
    )
}

/// The ordinary hosted write: the tenant's application names its end user and
/// that name reaches the wire unchanged.
#[test]
fn the_subject_header_reaches_the_identity_verbatim() {
    let subject = subject_from_headers(&with_subject(b"User_42:Ab-cd")).expect("accepted");
    assert_eq!(subject, "User_42:Ab-cd", "never trimmed, never case-folded");

    let mut req = encode_request();
    hosted_for(&subject).scope(&mut req);
    assert_eq!(
        req.act_as.expect("hosted identity").subject,
        "User_42:Ab-cd",
        "the subject must reach Brain, or no per-subject key is ever minted \
         and the end user cannot be erased"
    );
}

/// No header is the common case and must behave exactly as before: the op is
/// filed under the credential's own identity, with no subject to erase.
#[test]
fn no_subject_header_leaves_the_identity_unchanged() {
    let subject = subject_from_headers(&HeaderMap::new()).expect("absence is valid");
    assert_eq!(subject, "", "an absent header claims no subject");

    let mut req = encode_request();
    hosted_for(&subject).scope(&mut req);
    let act_as = req.act_as.expect("hosted identity");
    assert!(act_as.subject.is_empty(), "no subject claimed");
    assert_eq!(act_as.namespace, "acme");
    assert_eq!(act_as.space, "support-bot:user123");
}

/// An empty header is a caller mistake, not a request to drop the subject.
/// Coercing it to "no subject" would file that end user's rows under the
/// tenant's own identity, where no erasure can reach them.
#[tokio::test]
async fn an_empty_subject_is_refused() {
    let (status, message) = refusal(b"").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains(SUBJECT_HEADER.as_str()), "{message}");
    assert!(message.contains("empty"), "{message}");
}

/// Refused, not truncated: a truncated subject names a different end user.
#[tokio::test]
async fn an_oversized_subject_is_refused_rather_than_truncated() {
    let over = vec![b'a'; SUBJECT_MAX_BYTES + 1];
    let (status, message) = refusal(&over).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains(SUBJECT_HEADER.as_str()), "{message}");
    assert!(
        message.contains(&(SUBJECT_MAX_BYTES + 1).to_string())
            && message.contains(&SUBJECT_MAX_BYTES.to_string()),
        "the refusal names the size sent and the ceiling: {message}"
    );

    // The ceiling itself is accepted — the boundary is inclusive.
    let at = vec![b'a'; SUBJECT_MAX_BYTES];
    assert_eq!(
        subject_from_headers(&with_subject(&at)).expect("the maximum is allowed"),
        String::from_utf8(at).expect("ascii")
    );
}

/// Control characters, spaces and bytes above ASCII are each refused. A
/// subject is matched byte for byte, so anything that does not survive the
/// round trip intact would silently split or merge end users' data sets.
#[tokio::test]
async fn a_subject_outside_visible_ascii_is_refused() {
    for raw in [
        b"has space".as_slice(),
        b"tab\there",
        b"\xc3\xa9t\xc3\xa9",
        b" leading",
        b"trailing ",
    ] {
        let (status, message) = refusal(raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw:?}");
        assert!(
            message.contains(SUBJECT_HEADER.as_str()),
            "the refusal names the header: {message}"
        );
        assert!(
            message.contains("visible ASCII"),
            "the refusal says what is wrong: {message}"
        );
    }
}

/// The verbs that once had nowhere to put an identity. Each is a typed-graph
/// mutation, a query-introspection call or a single-space op that a hosted
/// tenant could not be offered at all until the protocol grew `act_as` for
/// them — with no field to carry the tenant, they would have run as the
/// gateway's own principal in the gateway's own space.
#[test]
fn the_formerly_non_delegable_verbs_now_carry_an_identity() {
    let ident = hosted();

    let mut update = EntityUpdateRequest {
        entity_id: [0u8; 16],
        canonical_name: "n".into(),
        aliases: Vec::new(),
        attributes_blob: Vec::new(),
        act_as: None,
    };
    let mut history = StatementHistoryRequest {
        anchor_id: [0u8; 16],
        include_tombstoned: true,
        limit: 10,
        cursor: Vec::new(),
        act_as: None,
    };
    let mut extractors = ExtractorListRequest::new(10);

    ident.scope(&mut update);
    ident.scope(&mut history);
    ident.scope(&mut extractors);

    for (name, act_as) in [
        ("entity_update", update.act_as),
        ("statement_history", history.act_as),
        ("extractor_list", extractors.act_as),
    ] {
        let a = act_as.unwrap_or_else(|| panic!("{name} lost its identity"));
        assert_eq!(a.namespace, "acme", "{name}");
        assert_eq!(a.space, "support-bot:user123", "{name}");
    }
}

/// What Brain will actually enforce for a delegated identity, mirrored so
/// `/v1/whoami` can report it rather than the service principal's own powers.
///
/// A delegation is bounded three ways at once: it carries only bits the grant
/// names, only bits the delegator itself holds, and only bits that survive a
/// hop. Nothing is added back, so a delegated identity is never a superset of
/// its delegator.
#[test]
fn a_delegation_carries_only_what_the_grant_names() {
    // A gateway principal that can do everything, including act-as.
    let delegator = SpacePermissions {
        can_encode: true,
        can_recall: true,
        can_plan: true,
        can_reason: true,
        can_forget: true,
        can_admin: true,
        can_act_as: true,
        can_resolve: false,
    }
    .to_bits();

    // A grant naming the ordinary space bundle reaches the tenant intact.
    let tenant = SpacePermissions::from_bits(permissions::delegated(
        delegator,
        permissions::STANDARD_SPACE,
    ));
    assert!(tenant.can_encode && tenant.can_recall && tenant.can_forget);
    assert!(
        !tenant.can_admin,
        "a tenant must never inherit the gateway's admin rights"
    );
    assert!(
        !tenant.can_act_as,
        "a delegated op can never itself delegate"
    );
}

/// A grant that names nothing confers nothing.
///
/// There is no floor. A caller that sends an empty grant is asking for no
/// authority and receives none, rather than silently receiving the ordinary
/// space bundle — a floor would hand write access to any caller that simply
/// omitted the field.
#[test]
fn a_grant_that_names_nothing_confers_nothing() {
    let delegator = SpacePermissions {
        can_encode: true,
        can_recall: true,
        can_plan: true,
        can_reason: true,
        can_forget: true,
        can_admin: true,
        can_act_as: true,
        can_resolve: false,
    }
    .to_bits();

    assert_eq!(
        permissions::delegated(delegator, 0),
        0,
        "an empty grant must not be widened to a default bundle"
    );
}

#[test]
fn a_grant_cannot_exceed_what_the_delegator_holds() {
    // A delegator WITHOUT admin asking to grant admin.
    let delegator = SpacePermissions {
        can_encode: true,
        can_recall: true,
        can_plan: true,
        can_reason: true,
        can_forget: true,
        can_admin: false,
        can_act_as: true,
        can_resolve: false,
    }
    .to_bits();

    let tenant = SpacePermissions::from_bits(permissions::delegated(delegator, permissions::ADMIN));
    assert!(
        !tenant.can_admin,
        "a grant is bounded by the delegator's own bits"
    );
}

// --- the metering port ------------------------------------------------------

fn another_space() -> ActAs {
    ActAs {
        namespace: "acme".into(),
        space: "support-bot:user999".into(),
        subject: String::new(),
        grant: u32::MAX,
    }
}

/// A delegated commit or abort runs in the granted (namespace, space): a body
/// naming another space is rebound to the grant before it reaches Brain, so
/// a delegated key cannot settle a transaction outside the space it holds.
#[test]
fn a_delegated_commit_or_abort_naming_another_space_is_bound_to_the_granted_space() {
    let mut commit = TxnCommitRequest {
        txn_id: [0x5a; 16],
        act_as: Some(another_space()),
    };
    let mut abort = TxnAbortRequest {
        txn_id: [0x5a; 16],
        act_as: Some(another_space()),
    };

    let ident = hosted();
    ident.scope(&mut commit);
    ident.scope(&mut abort);

    for (verb, act_as) in [("commit", commit.act_as), ("abort", abort.act_as)] {
        assert_eq!(
            act_as, ident.act_as,
            "{verb} must carry the granted identity"
        );
    }
    assert_eq!(commit.txn_id, [0x5a; 16], "the transaction id is preserved");
}

/// The granted space is what a delegated commit or abort carries, and a
/// self-host connection forwards neither verb as a delegation.
#[test]
fn a_commit_or_abort_in_the_granted_space_carries_the_grant() {
    let mut commit = TxnCommitRequest {
        txn_id: [0x5b; 16],
        act_as: None,
    };
    let mut abort = TxnAbortRequest {
        txn_id: [0x5b; 16],
        act_as: None,
    };
    hosted().scope(&mut commit);
    hosted().scope(&mut abort);
    for act_as in [&commit.act_as, &abort.act_as] {
        let act_as = act_as.as_ref().expect("granted identity reaches the wire");
        assert_eq!(act_as.namespace, "acme");
        assert_eq!(act_as.space, "support-bot:user123");
    }

    self_host().scope(&mut commit);
    self_host().scope(&mut abort);
    assert!(commit.act_as.is_none() && abort.act_as.is_none());
}
