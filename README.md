# brain-edge

An **HTTP/JSON edge for the [Brain](https://github.com/arc-labs-ai/brain-db) memory
database** — the open-source, self-hostable front door.

Brain speaks a binary wire protocol (CBOR over TCP). `brain-edge` accepts the
**same HTTP/JSON `/v1/*` API the Arc cloud hosts** and translates it to the wire
protocol using the Brain SDK. Run it next to `brain`, point any HTTP
client at it, and your self-hosted experience matches the cloud — only the base
URL differs.

```
your app ──HTTP/JSON──▶ brain-edge ──wire/CBOR──▶ brain
   (curl / Brain HTTP SDK)         (this)          (the database)
```

`brain-edge` does **not** re-implement the wire protocol — it's a thin
[axum](https://github.com/tokio-rs/axum) server on top of the `brain-db-sdk`
Rust client, so there's one wire implementation, verified against Brain's
conformance corpus.

## API

Auth: `Authorization: Bearer <key>` (or `X-API-Key`). The key is forwarded to
Brain as its wire credential — Brain resolves `(namespace, agent, permissions)`
from it, so your key's scoping is honored end to end.

### `X-Brain-Subject` — naming the end user a request acts for

Brain seals each end user's rows under that user's own data key, and erasure is
crypto-shredding: destroy the key and the rows are unreadable forever. The
**subject** is the name of that user, and it is set by your application on each
request:

```
X-Brain-Subject: end-user-42
```

It is a **data-partitioning claim, not an authority claim**. It says whose rows
the operation reads and writes inside the `(namespace, space)` your credential
already names; it widens no permission, and the credential still bounds what the
operation may do. Because it is interpreted only inside your own namespace and
space, your subject strings can never name another tenant's.

| | |
| --- | --- |
| Header absent | Delegated `POST /v1/memories` returns HTTP 400 with problem code `scope.subject_required`. Delegated reads can omit the header. |
| Value | Visible ASCII, `0x21`–`0x7E` — no spaces, no tabs, no control characters, nothing above ASCII. Encode anything else |
| Length | 1–256 bytes |
| Matching | Byte for byte. The value is never trimmed, truncated or case-folded — `Alice` and `alice` are two different end users |

A header that is present and empty, over 256 bytes, or carrying anything
outside visible ASCII is a **`400`**, naming the header and what is wrong. It is
refused rather than reshaped: a subject that does not survive intact names a
different end user, whose rows would then be sealed under the wrong key and
unreachable by erasure.

**The subject cannot be supplied any other way.** The identity a request runs
as is replaced wholesale by the one this edge resolved, so an `act_as` in a
request body is discarded exactly as a caller-supplied namespace is.

**Not to be confused with `subject` in a `POST /v1/recall` body.** That one
names an *entity in the graph* and anchors a fact-shaped lookup — "what is
known about Lina". This header names the *end user whose rows are being read or
written*. They are independent: a request may send both, and neither affects
the other.

Self-hosted, the header is not read: the key you authenticate with *is* the
subject there, and erasing a subject means destroying that key's data set.

### Memory, reasoning, identity

| Method   | Path              | Body / query                               | Returns |
| -------- | ----------------- | ------------------------------------------ | ------- |
| `POST`   | `/v1/memories`    | `{ text, source_context?, session?, wait?, allow_duplicates? }`         | `{ memory_id, was_deduplicated, salience, kind, ingested_at, auto_edges_added }` |
| `GET`    | `/v1/memories`    | `limit?` (≤100, default 50), `cursor?`, `dir?` (`desc` default \| `asc`), `include_tombstoned?` | `{ items: [...], next_cursor? }` — each item carries `ingested_at` and optional `created_at`. The last page omits `next_cursor` |
| `DELETE` | `/v1/memories`    | `{ memory_id, hard? }`                     | `{ memory_id, was_already_forgotten, edges_removed }` |
| `GET` | `/v1/memories/{id}/inspect` | `trace?` | `{ memory_id, text, artifact, source_context?, assertion_inspect?, edges, edge_total_count, edges_truncated }` — a stored-stage record carries `ingested_at` and optional `created_at`. Traced inspection can include the bounded assertion set and derivation receipt |
| `POST`   | `/v1/recall`      | `{ query \| cue, max_results?, subject?, include_text?, include_trace? }` | `{ shape, evidence_complete, memories: [{ memory_id, text, creator, similarity_score, fused_score, rerank_score, confidence, salience, kind, ingested_at, created_at?, assertion?, contributing_retrievers, matched_statements, exchange }], trace? }` — each hit includes `matched_statements: [{ text, subject, event_at_unix_nanos }]`, empty when no statements matched. Each required `exchange` lists one to three turns in session order with `memory_id` (decimal string), `text` (null when `include_text: false`), `ingested_at`, optional `created_at` and `assertion`, nullable `creator`, and `matched`. Exactly one turn is matched and its ID equals the hit ID. Unknown source creation times are omitted. Unknown statement event times are null. A promotion includes `assertion.id` and nullable `assertion.time`. `contributing_retrievers` names the lanes that found the hit: `semantic`, `lexical`, `graph`, `statement`. Hits keep Brain's ranking order, led by `fused_score` descending (reciprocal-rank fusion of the lanes that found the hit); `rerank_score` is the reranker's raw score, `null` when it did not score the hit, and when present the order blends both; `similarity_score` is only the semantic lane's cosine, `0` for a hit found outside the semantic lane, and never decides the order; `shape` is always `passages` here, because a claim shape needs a declared `(subject, predicate)` cell and this body has no way to declare one; `evidence_complete` false means the answer rests on more than was returned. `max_results` past the engine's ceiling is **clamped, never refused**, and `0` or omitted means the server default, so a caller cannot read the returned count as "that is all there is"; `include_trace: true` includes the full engine trace as a JSON object with `retrievers`, `space_reads`, `filter_chain`, `rerank`, `total_latency_ms`, `fusion`, `assembly`, `resolution` and `embed`, plus `occurrence: { seeds, admissions, visited, cap }`. `visited` includes rejected entries and `cap` is the first traversal cap hit, or null. A space read reports `coverage: "unavailable"` when the engine has no resident coverage measurement. The trace contains integer IDs up to 128 bits and requires a lossless JSON decoder |
| `POST`   | `/v1/links`       | `{ source, target, kind, weight? }`        | `{ source, target, kind, weight, created_at_unix_nanos, already_existed }` |
| `DELETE` | `/v1/links`       | `{ source, target, kind }`                 | `{ source, target, kind, removed }` |
| `POST`   | `/v1/plan`        | `{ start:{text\|memory_id}, goal:{…}, max_steps?, strategy? }` | `{ steps: [{ step_index, memory_id, text, transition_kind, confidence, estimated_distance_to_goal }] }` |
| `POST`   | `/v1/reason`      | `{ observation:{text\|memory_id}, depth?, confidence_threshold?, max_inferences? }` | `{ inferences: [{ step_index, claim, supporting_memories, contradicting_memories, confidence, inference_kind }] }` |
| `GET`    | `/v1/whoami`      | —                                          | `{ namespace, space_id, space, brain_space_id, permissions }` |
| `GET`    | `/v1/capabilities`| —                                          | `{ rerank, llm_extractor, classifier_extractor, pattern_extractor, schema_namespaces, vector_dim }` |
| `GET`    | `/health/live`    | —                                          | `200` (process is up) |
| `GET`    | `/health/ready`   | —                                          | `200` when Brain is reachable, else `503` |

Both memory write routes accept optional `source_context` alongside the
utterance in `text`. Source context can carry `created_at`, `creator`,
`submitter`, `audience` entries with `agent` and `primary`, `source` with
`id`, `title` and `part_of`, `attachments` with `text` and `media_type`,
and `lang` and `region`. Supply `created_at` as a civil or instant value
with its precision and optional zone. Omit it when the source time is unknown.

Brain assigns `ingested_at` and returns it as a decimal string of Unix
nanoseconds. Both write routes reject a client-supplied `ingested_at` with
HTTP 422 (`validation.failed`). On recall, `assertion.time` describes the
assertion that promoted a hit or exchange turn. A known time includes the
bounds, precision and approximation, with a span or anchor when available.

Edge kinds: `caused` · `followed_by` · `derived_from` · `similar_to` · `contradicts` · `supports` · `references` · `part_of`.

Memory ids are decimal strings (they exceed the JS safe-integer range).

### Typed graph

The entity/relation/statement layer Brain builds from your memories. Entity,
relation and statement ids are **UUID strings**.

| Method | Path                             | Body / query                                                                 | Returns |
| ------ | -------------------------------- | ---------------------------------------------------------------------------- | ------- |
| `POST` | `/v1/entities`                   | `{ entity_type_id, canonical_name, aliases? }`                               | `{ entity_id }` — in a created space, the id of an existing entity when one already has that name. `X-Brain-Subject` is optional: without it the entity is owned by the tenant (`mention_count` 0). `aliases` holds at most 8 names, each non-blank and at most 256 bytes, deduplicated after normalising; a breach is `400` `request.invalid` with a problem detail naming `aliases` |
| `GET`  | `/v1/entities`                   | `type_id?`, `prefix?`, `mention_count_min?`, `include_tombstoned?`, `include_merged?`, `limit?` (≤1000, default 100) | `{ entities: [...], count }` |
| `POST` | `/v1/entities/resolve`           | `{ candidate_name, resolution_context?, type_hint?, allow_create? }`         | `{ outcome (resolved\|created\|ambiguous\|not_found), tier, confidence, entity_id, candidate_ids }` |
| `GET`  | `/v1/entities/{id}`              | —                                                                            | `{ entity_id, entity_type_id, canonical_name, aliases, mention_count, created_at_unix_nanos, … }` — `canonical_name`, `created_at_unix_nanos` and `updated_at_unix_nanos` are `null` when every subject who named the entity has been erased: the row, its type and its edges survive, the readable spelling does not |
| `POST` | `/v1/entities/{id}/traverse`     | `{ direction? (outgoing\|incoming\|both), relation_types?, max_depth? (≤5, default 3), max_nodes? (≤1000, default 100), include_superseded? }` | `{ paths: [{ steps: [...] }], total_paths, truncated }` |
| `GET`  | `/v1/entities/{id}/relations`    | `direction?` (`from`\|`to`), `type?`, `include_superseded?`, `include_tombstoned?`, `limit?` | `{ relations: [...], count }` |
| `GET`  | `/v1/relations/{id}`             | `follow_supersession?` (default `true`)                                      | the relation, or the head of its supersession chain |
| `GET`  | `/v1/statements`                 | `subject?`, `predicate?`, `kind?`, `min_confidence?`, `only_current?` (default `true`), `include_tombstoned?`, `limit?` | `{ statements: [...], count }` |
| `GET`  | `/v1/statements/{id}`            | `follow_supersession?` (default `true`)                                      | the statement, or the head of its supersession chain |
| `PUT`  | `/v1/entities/{id}`              | `{ canonical_name, aliases?, attributes? }`                                  | the updated entity — a **wholesale** replace: an omitted `aliases` clears them. Refused in a created space ¹ |
| `POST` | `/v1/entities/{id}/rename`       | `{ new_canonical_name }`                                     | the updated entity — retains the replaced canonical spelling as an alias. Refused in a created space ¹ |
| `POST` | `/v1/entities/{id}/merge`        | `{ merged, confidence?, reason? }`                                           | `{ audit_id, grace_period_seconds }` — folds `merged` into `{id}`; not symmetric. Refused in a created space ¹ |
| `POST` | `/v1/entities/{id}/unmerge`      | —                                                                            | `{ restored_entity_id }` — pass the **absorbed** id, not the survivor's. Refused in a created space ¹ |
| `DELETE` | `/v1/entities/{id}`            | `reason?`                                                                    | `{ tombstoned_at_unix_nanos }`. Refused in a created space ¹ |
| `POST` | `/v1/statements`                 | `{ kind, subject, predicate, object, confidence?, event_at_unix_nanos?, valid_from_unix_nanos?, valid_to_unix_nanos?, extractor_id?, schema_version?, session_id?, evidence? }` | `{ statement_id, auto_superseded, chain_root }` — an `evidence` memory id that is not active in the space is `400` `request.invalid` on field `evidence`, not `404` |
| `POST` | `/v1/statements/{id}/supersede`  | `{ statement }`                                                              | `{ new_statement_id, chain_root, version }` — keeps both and the link between them. Refused in a created space ¹ |
| `POST` | `/v1/statements/{id}/retract`    | `reason?`, `message?`                                                        | `{ retracted_at_unix_nanos, will_zero_at_unix_nanos }` — the **content** does not survive. Refused in a created space ¹ |
| `DELETE` | `/v1/statements/{id}`          | `reason?`, `message?`                                                        | `{ tombstoned_at_unix_nanos }` — soft; the row survives for audit. Refused in a created space ¹ |
| `GET`  | `/v1/statements/{id}/history`    | `limit?`, `cursor?`                                                          | `{ items, chain_root, total_versions, next_cursor }` — the supersession chain, oldest first |
| `POST` | `/v1/relations`                  | `{ relation_type, definition?, from_entity, to_entity, confidence?, valid_from_unix_nanos?, valid_to_unix_nanos?, extractor_id?, session_id?, evidence?, properties? }` | `{ relation_id }` — in a created space, `evidence` must name 1–8 active memories and `properties` must be empty. An evidence id that is not an active memory of the space is `400` `request.invalid` (`engine_code` `invalid_argument`, problem detail `evidence memory not found: memory N is not active in this space`), not `404` |
| `POST` | `/v1/relations/{id}/supersede`   | `{ relation }`                                                               | `{ new_relation_id, version }` — `properties` is replaced, not merged. Refused in a created space ¹ |
| `DELETE` | `/v1/relations/{id}`           | `reason?`                                                                    | `{ tombstoned_at_unix_nanos }` — traversals stop crossing it. Refused in a created space ¹ |
| `GET`  | `/v1/graph`                      | `limit?` (≤500, default 200), `cursor?`, `include_statements?`, `include_memories?`, `include_memory_edges?`, `include_tombstoned?` | `{ nodes, edges, next_cursor? }` — a paged node/edge export |

For relation writes, `relation_type` can name an active schema declaration or
supply the wording of an open relation. When that wording has no matching
declaration, Brain requires its `definition` and records it as
`brain:related_to`. Relation detail, lists, traversal and graph export use
`label.typed` for a stored relation, with `open_label: { text, definition }`
when it carries open wording. Assertion-projected edges use `label.generic`
with `slot`, `base_form`, `definition` and `lang`, and identify the projection
by `assertion_id` and `ordinal`.

`include_memory_edges` requires `include_memories`; asking for it alone returns
`400` rather than a relayed wire error, because the edges' endpoints wouldn't be
in the page.

¹ **In a space created with `POST /v1/spaces`**, the graph is written only by
extraction, `POST /v1/entities` and `POST /v1/relations`, and a claim is changed
only by writing a new memory or creating a new statement. Entity update, rename, merge, unmerge and delete, relation
supersede and delete, and statement supersede, delete and retract are refused with `400`
`request.invalid` with `engine_code` `exact_space_unsupported` and a message beginning
`<OP> is not supported on an exact space`. `POST /v1/statements/{id}/retract`
is refused the same way, as are the engine's `STATEMENT_VOID`,
`STATEMENT_RESOLVE_CONFLICT` and `STATEMENT_RETIER` (the edge exposes no route for
them). A created space's claims are read through `STATEMENT_GET`,
`STATEMENT_LIST`, `STATEMENT_HISTORY` and `RECALL`. In that space, `POST /v1/entities` returns the id of the existing
entity when one already has the same name, so creating the same name twice
yields one entity.

Predicates and relation types are always `namespace:name` — `acme:prefers`,
never `prefers`. A bare name is rejected. Where supersede is served, supersede
rather than delete when something changed: `DELETE` keeps the row for audit but
loses the history of having believed it, and `retract` destroys the content
outright. In a created space none of supersede, `DELETE` or `retract` is served; a claim is
corrected by writing a new memory (`remember` / encode) or creating a new
statement with `POST /v1/statements`.

### Schema

| Method | Path                  | Body / query                                  | Returns |
| ------ | --------------------- | --------------------------------------------- | ------- |
| `GET`  | `/v1/schema`          | `namespace?`, `version?` (`0`/omitted = active) | `{ namespace, schema_version, schema_document, uploaded_at_unix_nanos }` |
| `POST` | `/v1/schema`          | `{ schema_document, dry_run? }` | `{ namespace, schema_version, validation_errors }` |
| `POST` | `/v1/schema/validate` | `{ schema_document, scope? }`                          | `{ namespace, would_be_version, validation_errors }` — never touches storage |
| `PUT`  | `/v1/schema`          | `{ schema_document, force_drop_existing }`     | `{ namespace, schema_version, dropped_count, validation_errors }` |
| `GET`  | `/v1/schemas`         | `limit?`, `cursor?`                            | `{ namespace, items, total, next_cursor }` — the version history, as opposed to `/v1/schema`'s one active document |
| `DELETE` | `/v1/schema/{kind}/{name}` | `force?`                                  | `{ namespace, schema_version, target_kind, target_name, dropped, live_rows, validation_errors }` |
| `GET`  | `/v1/entity-types`    | —                                              | `{ items, total }` — every entity type this caller can use, each with the `entity_type_id` that `POST /v1/entities` takes in its body and `GET /v1/entities` takes as the `type_id` query parameter, its `<namespace>:<Name>` qname, and whether a schema declared it or extraction coined it. |
| `GET`  | `/v1/extractors`      | —                                              | `{ items, total }` — what reads a new memory and what it may produce |

`POST` **merges** into the active schema — additive and versioned. A
`schema_version` of `0` in the reply means the upload was rejected: either
validation failed, or `dry_run` was set.

⚠️ **`PUT` is destructive.** It drops every declared row in the namespace before
the new document lands; `dropped_count` is how many went. Entities whose type
disappears survive as orphans — still readable as plain memories, no longer
enriched from the typed-graph tables. `force_drop_existing` has no default and
must be `true`; the edge returns `400` naming the field otherwise, so an empty
body can't reach an irreversible operation. `PUT` rather than `POST` because the
method difference is the clearest available signal that this one is not additive.

`DELETE /v1/schema/{kind}/{name}` removes one declared `predicate` or
`relation_type` — the only two droppable kinds. `force` is not a confirmation
flag: it consents specifically to orphaning live rows, and `live_rows` reports
how many it did.

### Sessions and spaces

A **space** is the per-request isolation unit; a **session** groups one
conversation's memories inside it. Space state reads require the caller's own space in the path.

| Method   | Path                | Body / query        | Returns |
| -------- | ------------------- | ------------------- | ------- |
| `POST` | `/v1/sessions` | `{ session_id, title? }` | `{ space_id, brain_space_id, session_id, created, created_at_unix_nanos, last_active_unix_nanos, memory_count }` — idempotent on the id you choose; `title` is capped at **256 bytes** (bytes, not characters — a multi-byte label reaches the cap sooner) and a longer one is refused, not truncated |
| `GET` | `/v1/sessions` | `{ limit? }` | `{ space_id, brain_space_id, sessions }` |
| `DELETE` | `/v1/sessions/{id}` | `{ hard? }` | `{ space_id, brain_space_id, session_id, existed, memories_forgotten }` — removes the session after forgetting its memories, softly by default or immediately with `hard` |
| `POST` | `/v1/spaces` | — | `{ space, created, created_at_unix_nanos, last_active_unix_nanos, memory_count, session_count }` — idempotent; also creates the caller's namespace when it does not exist yet |
| `GET` | `/v1/spaces` | `{ limit? }` | `{ spaces, cross_shard_complete }` — `cross_shard_complete` is false when a shard did not answer |
| `GET` | `/v1/spaces/{space}/state` | — | `{ counts, stored_bytes, stats_epoch, receipt }` — counts and store sizes are exact or carry an unknown reason. `{space}` is the caller's own space as `/v1/whoami` names it (`space_id`, or `space` where set); anything else is `404` |
| `GET` | `/v1/spaces/{space}/status` | — | Write settlement for the caller's addressed space, including `accepted_write_lsn`, `settled_through_lsn`, `settled`, pending and failure details, and active `schema_rederivation` progress. LSNs and counters are decimal strings. |
| `DELETE` | `/v1/spaces` | — | `{ space, existed, memories_forgotten }` — **erases the caller's own space** — there is no id to pass |

Memory, statement, entity, relation and graph reads, including
`POST /v1/entities/resolve`, against a space that was never created return
`400` with a message beginning `space not found`. `POST /v1/spaces` creates it.

⚠️ **`DELETE /v1/spaces` erases the caller's whole workspace.** There is no id
to get wrong and no id to get right — it acts on whichever space the credential
resolves to. `whoami` is the way to check which one that is first.

A request carrying a body is refused with `400` rather than served. A body
naming a space would otherwise be dropped and the caller's own space erased
instead, reported as a success. `DELETE /v1/llm-credential` is refused the
same way, for the same reason. A request with no body, or with
`Content-Length: 0`, is unaffected.

### Query introspection

| Method | Path                 | Body / query                  | Returns |
| ------ | -------------------- | ----------------------------- | ------- |
| `POST` | `/v1/query/explain` | `{ text, entity_anchor?, kinds?, predicates?, sessions?, time_range?, as_of_record_time_unix_nanos?, confidence_min?, include_tombstoned?, include_superseded?, limit?, retrievers?, fusion? }` | `{ plan_text, estimated_cost_ms }` — the plan and its estimated cost, **without running the query**. `sessions` names at most **1024** sessions; a longer list is a `400`, so narrow by time or drop the filter instead of enumerating a whole history |
| `POST` | `/v1/query/trace` | `{ text, entity_anchor?, kinds?, predicates?, sessions?, time_range?, as_of_record_time_unix_nanos?, confidence_min?, include_tombstoned?, include_superseded?, limit?, retrievers?, fusion? }` | `{ trace_text, total_latency_ms }` — what each stage actually cost — note this **runs** the query |

### Procedural, direct vectors, change feed

| Method | Path                            | Body / query                                     | Returns |
| ------ | ------------------------------- | ------------------------------------------------ | ------- |
| `POST` | `/v1/procedural/materialize` | `{ sessions?, top_k?, min_confidence?, categories? }` | `{ system_block, statement_ids, total_candidates, trimmed_by_budget }` — the learned standing instructions, with the statement ids behind each line. `sessions` names at most **1024** sessions, same as the query verbs; `trimmed_by_budget` is the one to read before treating the block as complete |
| `POST` | `/v1/memories/vector` | `{ text, vector, model_fingerprint, source_context?, session?, kind?, salience_hint?, deduplicate? }` | `{ memory_id, was_deduplicated, salience, kind, ingested_at, auto_edges_added }` — same shape as `POST /v1/memories` |
| `GET` | `/v1/subscribe` | `{ sessions?, kinds?, memories?, include_history?, from_lsn?, max_inflight? }` | `{ event_type, memory_id, session_id, text, kind, salience, timestamp_unix_nanos, lsn, graph, edge, stage_kind, stage_outcome, stage }` — **Server-Sent Events**: an opening `receipt` event, followed by change events |

`POST /v1/memories/vector` bypasses the edge's own embedding step, so the
vector's dimension must match what `/v1/capabilities` reports as `vector_dim`;
a mismatch is a `400`.

### BYOK LLM credential

The provider key Brain uses for write-time extraction. Per namespace, and
write-only: nothing here returns the key itself.

| Method   | Path                          | Body / query                        | Returns |
| -------- | ----------------------------- | ----------------------------------- | ------- |
| `PUT` | `/v1/llm-credential` | `{ provider, api_key?, model?, base_url? }` | `{ provider, model, base_url, fingerprint, created_at_unix_nanos }` |
| `GET` | `/v1/llm-credential` | — | `{ provider, model, base_url, base_url_allowed, fingerprint, created_at_unix_nanos }` or `404` |
| `GET` | `/v1/llm-credential/defaults` | — | `{ openai, anthropic }` — resolved deployment model names, available before registering a provider key |
| `DELETE` | `/v1/llm-credential` | — | `{ deleted }` |
| `POST` | `/v1/llm-credential/verify` | — | `{ status, provider, valid?, reason? }` — checks the key already stored, or `409 llm_credential.missing` |

With a new key, omit `base_url` or send `null` for the official endpoint
(`https://api.openai.com/v1` or `https://api.anthropic.com/v1`). Supply the
full API prefix for a compatible endpoint, for example
`https://proxy.example.com/inference/v1`. Brain appends
`/chat/completions` or `/messages`. The shared
[provider URL policy](src/provider/base_url.rs) implements decisions-v2 §§1–2,
6–7 and lists the exact destination classes and canonicalization. The
startup flag `BRAIN_LLM_ALLOW_LOCAL_BASE_URL=true` enables the development mode.
The hosted gateway uses the same policy and validates resolved addresses
before opening a provider connection.

A request without `api_key` (omitted or `null`) changes only the model of
the installed credential. Its provider and canonical API prefix — the supplied
`base_url`, or the official endpoint when omitted — must equal the installed
ones; Brain checks and writes in one transaction and keeps the sealed key,
fingerprint and `created_at_unix_nanos`. First-time registration or any change
of provider or API prefix requires a key: a keyless request with no installed
credential or a different provider or prefix returns
`409 llm_credential.base_url_key_required` with an `api_key` entry in
`errors[]`. A supplied empty key is refused as invalid input, not treated as
omitted. GET reports `base_url_allowed: false` for a stored endpoint that the
current URL policy refuses. It removes userinfo, query and fragment from the
display of legacy URLs.

URL refusals return RFC 9457 HTTP 422 problems with a
`llm_credential.base_url_*` code and a matching `base_url` entry in
`errors[]`. The response includes the request ID. The code list is defined by
[`BaseUrlError`](src/provider/base_url.rs).

Saved verification checks the stored credential and returns one of `ok`,
`unauthorized`, `not_found` (endpoint or model), `unreachable`,
`refused_by_policy`, `tls_error`, `timeout` or `rate_limited`, with `valid`
set for `ok` (`true`) and `unauthorized`/`not_found` (`false`). It returns
`409 llm_credential.missing` when the namespace has no stored credential. A
successful response can include Brain's receipt.

Omitting `model` or sending `null` selects the configured default for the
provider. The built-ins are `gpt-6.2-sol` for OpenAI and `claude-haiku-4-5` for
Anthropic. Set `BRAIN_EDGE_OPENAI_DEFAULT_MODEL` or
`BRAIN_EDGE_ANTHROPIC_DEFAULT_MODEL` at startup to override either. The defaults
read requires a tenant credential. The PUT response reports the model stored
by Brain. An unsupported provider returns `422 validation.failed` with
`provider` in `errors`. An engine
store failure returns `502` with code `llm_credential.store_failed`. A
namespace with no created space returns `409 space.not_created`: create a
space first.

⚠️ `PUT` carries a **raw provider key in the request body**. The edge
keeps none of it: the key is forwarded to Brain, which seals it and is the only
holder. Deleting the credential stops every write in the namespace, because
the provider-backed write stages are mandatory rather than optional enrichment.

## Configuration (env)

| Var                             | Default          | Meaning                                            |
| ------------------------------- | ---------------- | -------------------------------------------------- |
| `BRAIN_EDGE_LISTEN`             | `0.0.0.0:8080`   | HTTP listen address                                |
| `BRAIN_ADDR`                    | `127.0.0.1:7878` | Brain address — `ip:port` or a DNS `host:port` (e.g. `brain:7878`), resolved once at startup |
| `BRAIN_EDGE_POOL_SIZE`          | `4`              | Connection-pool width per credential (must be ≥ 1) |
| `BRAIN_EDGE_MAX_CREDENTIALS`    | `256`            | Cap on distinct cached credential pools (LRU-evicted) |
| `BRAIN_EDGE_OPENAI_DEFAULT_MODEL` | `gpt-6.2-sol` | Model for OpenAI registration when `model` is omitted |
| `BRAIN_EDGE_ANTHROPIC_DEFAULT_MODEL` | `claude-haiku-4-5` | Model for Anthropic registration when `model` is omitted |
| `BRAIN_LLM_ALLOW_LOCAL_BASE_URL` | `false` | Enables HTTP and local/private provider destinations for development |
| `BRAIN_EDGE_IDLE_TTL_SECS`      | `900`            | Idle credential pools are swept after this many seconds |
| `BRAIN_EDGE_REQUEST_TIMEOUT_SECS` | `30`           | Per-request timeout; a stalled request returns `408` |
| `BRAIN_EDGE_MAX_BODY_BYTES`     | `1048576`        | Max request body size (1 MiB); larger returns `413` |
| `BRAIN_EDGE_WIRE_LISTEN`        | unset            | Wire-proxy listen address — `ip:port` or `host:port`. **Unset = the wire proxy is off**, HTTP only |
| `BRAIN_EDGE_WIRE_RATE_CAPACITY` | `0`              | Per-credential token-bucket burst on the wire proxy (`0` = no limit) |
| `BRAIN_EDGE_WIRE_RATE_REFILL_PER_SEC` | `0`        | Per-credential refill rate, ops/sec (`0` = no limit) |
| `BRAIN_EDGE_PLANE`              | `both`           | Which plane this process serves — `both`, `data` (memory verbs only; **no key material is reachable in this process**), or `credential` (BYOK management only). An unrecognised value is a hard error, not a silent fallback to `both` |
| `BRAIN_EDGE_BRAIN_TLS`          | unset (off)      | Speak TLS to Brain when `1` or `true`; anything else, including unset, keeps plaintext TCP — which is what a Brain on this host's loopback needs and what every existing deployment uses |
| `BRAIN_EDGE_BRAIN_TLS_ROOT_PEM` | unset            | Path to an additional trusted-root PEM for that connection, on top of the platform roots. Read at startup: an unreadable path is a startup error, not a silent fallback to the platform set |
| `BRAIN_EDGE_BRAIN_TLS_SERVER_NAME` | unset         | TLS server name to verify Brain's certificate against, when it does not match the dial address |
| `BRAIN_EDGE_LOG_FORMAT`         | `text`           | Log encoding — `text` (or unset) for an operator reading by eye, `json` for one JSON object per line. An unrecognised value is a hard startup error: a configured `json` followed by human-readable output leaves an aggregator with nothing parseable and hides the mistake |
| `RUST_LOG`                      | `brain_edge=info`| Log filter                                          |

## What a failing request looks like

Every response carries an **`x-request-id`** header. A caller-supplied one is
echoed, so an id assigned by a load balancer upstream survives the hop;
otherwise the edge mints one. It is set on every response, including the ones
generated before a handler runs — the `413` from the body cap and the `408` from
the timeout.

Requests answered by Brain carry a `brain-server-request-id` response header
(32 lowercase hex characters) and a `receipt` in the JSON body. On SUBSCRIBE,
the receipt is the first SSE event. Send `traceparent` to propagate tracing
and `Idempotency-Key` to identify a repeat of the same operation within a space.

Session POST and DELETE use a fresh native request identity for every HTTP call.
POST returns 201 when it creates the session and 200 when the session ID
already exists. A later HTTP mutation operates on the current session with
that ID. Native CBOR/TCP clients can use a stable request identity to retry
the original mutation.


Errors use `application/problem+json` (RFC 9457). The body carries a URI
`type`, `title`, `status`, the registry `code` clients branch on, `detail`,
`instance` (the matched route template, such as `/v1/memories/{id}/inspect`)
and `trace_id` (the request's `x-request-id`; one is minted and echoed when the
request has none). A `422` adds `errors[]`, one entry naming the field when the
refusal names one. The engine code, expected and actual values, and receipt
appear when available. Branch on `code`, never on `type` or `detail`.

**A `4xx` message describes your request** and is safe to act on. **A `5xx`
message does not**: statuses in that range mean the edge or the engine behind it
is in trouble, and the detail — an OS error, a shard's internal state, a
frame-codec fault — describes the edge's conversation with its database rather
than anything the caller can fix. That detail is written to the log on the same
request line as the `x-request-id`, so quoting that id is enough for an operator
to find it. Every request has such a line, including successful and `4xx` calls.

A `429` or `503` includes `Retry-After` in whole seconds when Brain supplied a
backoff hint.

For `quota.exceeded`, the problem's `resets_at` is the monthly allowance reset
time as a UTC RFC 3339 string. `Retry-After` gives the remaining seconds until
that instant, rounded up, with `0` for an elapsed reset. If the reset is
unknown, `resets_at` is `null` and `Retry-After` is omitted.

A panicking handler returns a `500` problem and the process continues.

These status/code pairs are worth knowing before the first write:

| Status | `code` | What it means |
| ------ | ------ | ------------- |
| `429` | `rate_limited` | The engine is throttling this caller; back off and retry |
| `429` | `quota.exceeded` | The monthly allowance was exhausted |
| `429` | `resource.exhausted` | The engine reported resource exhaustion, such as a stream or transaction ceiling. `engine_code` identifies the native verdict when known |
| `409` | `llm_credential.missing` | The namespace has no provider key. Write-time extraction is mandatory, so every write is refused until `PUT /v1/llm-credential` registers one. Deliberately **not** a `503`: every SDK retries `503`, and this condition cannot heal on its own |
| `409` | `llm_credential.base_url_key_required` | A `PUT /v1/llm-credential` without `api_key` found no installed credential, or one with a different provider or API prefix. Supply the key again; a stored key is never sent to a new destination |
| `403` | `auth.forbidden` | The write named the reserved `brain` namespace. User data needs a namespace of its own; this one is the engine's |
| `400` | `request.invalid` | The operation is unsupported on an exact space. `engine_code` is `exact_space_unsupported` |
| `400` | `scope.space_required` | The forwarded memory request has no resolved space. `engine_code` is `space_required` |
| `400` | `request.invalid` | Message begins `space not found`: a read named a space that was never created. `POST /v1/spaces` creates it |

On an exact space, a nonempty `properties` blob in `POST /v1/relations`
or `POST /v1/relations/{id}/supersede` yields `400` `request.invalid` with
`engine_code` `exact_space_unsupported`. Ordinary engine input validation,
such as invalid evidence on relation creation, yields `400` `request.invalid` with
`engine_code` `invalid_argument`.

Authentication and permission refusals take precedence over these space refusals.

**The wire proxy** is opt-in and separate from the HTTP surface. With
`BRAIN_EDGE_WIRE_LISTEN` set, the edge also accepts raw Brain **wire/CBOR**
connections on that port and splices frames to `BRAIN_ADDR` **byte-for-byte** —
the customer's own HELLO/AUTH included, so Brain authenticates the connection as
that same credential and isolation stays entirely in Brain. What the edge adds on
the path is rate limiting, driven off the 32-byte frame header. A
native `brain-db-sdk` client therefore gets the full wire protocol through the
same process, and the same limits, as the HTTP callers.

Malformed numeric values (e.g. `BRAIN_EDGE_POOL_SIZE=abc`) or a zero where a
positive is required fail startup loudly rather than silently falling back to
the default. On `SIGTERM`/`SIGINT` the server drains in-flight requests before
exiting.

## Run it

```bash
# next to a running brain (wire on :7878)
BRAIN_ADDR=127.0.0.1:7878 cargo run

# then, from any HTTP client:
curl -s localhost:8080/v1/whoami -H "Authorization: Bearer $BRAIN_KEY"
curl -s -X POST localhost:8080/v1/memories \
  -H "Authorization: Bearer $BRAIN_KEY" -H 'content-type: application/json' \
  -d '{"text":"the sky is teal today","source_context":{"created_at":{"value":{"instant":"1668125160000000000"},"precision":"minute","zone":{"offset":0}}}}'
curl -s -X POST localhost:8080/v1/recall \
  -H "Authorization: Bearer $BRAIN_KEY" -H 'content-type: application/json' \
  -d '{"query":"what color is the sky?"}'
```

For a validation request addressed to a space, Brain uses that space when the request omits `scope`.

Schema changes are worth dry-running first — `/v1/schema/validate` reports the
same diagnostics as an upload without persisting anything:

```bash
curl -s -X POST localhost:8080/v1/schema/validate \
  -H "Authorization: Bearer $BRAIN_KEY" -H 'content-type: application/json' \
  -d '{"schema_document":"entity Person { name: string }"}'

# clean? then merge it (additive, versioned)
curl -s -X POST localhost:8080/v1/schema \
  -H "Authorization: Bearer $BRAIN_KEY" -H 'content-type: application/json' \
  -d '{"schema_document":"entity Person { name: string }"}'
```

## Self-host the whole stack

See [`docker-compose.yml`](./docker-compose.yml): it runs `brain` +
`brain-edge`. `docker compose up`, then point the Brain HTTP SDK (or curl) at
`http://localhost:8080`. That's the same code you'd run against the Arc cloud —
just a different URL.

## Self-hosting with Docker

The [`Dockerfile`](./Dockerfile) + [`docker-compose.yml`](./docker-compose.yml)
are a self-host **starter** — read them and adapt to your host before relying on
them.

```bash
# from this directory (brain-edge/)
docker compose up
# then, from any HTTP client:
curl -s localhost:8080/v1/whoami -H "Authorization: Bearer $BRAIN_KEY"
```

**Build it from this directory.** `brain-db-sdk` resolves from crates.io, so the
context is just this crate:

```bash
docker build -t brain-edge:latest .
```

This used to require the arc-labs parent as the context, because `brain-db-sdk`
was a path dependency on a sibling checkout that a context scoped here could not
see. That is no longer the case.

**Env vars:** the full set is in [Configuration (env)](#configuration-env)
above (the single source, defined in [`src/config/mod.rs`](./src/config/mod.rs)).
Under compose, `BRAIN_ADDR` is the Brain **service DNS name** `brain:7878` —
resolved at startup, so no hard-coded IP is needed.

**Caveat — you must provide the `brain` image yourself.** Brain is
Linux-only (glommio/io_uring) and lives in a **separate repo** (`~/Desktop/brain`),
so this compose references it as an `image: brain:latest` placeholder
rather than building it. Build it there first:

```bash
cd ~/Desktop/brain && docker build -t brain:latest .
```

The server also needs `seccomp:unconfined` (io_uring), a bind-mount for the
embedding-model dir plus `BRAIN_EMBED_MODEL_DIR`, and a valid LLM api key — the
rerank / classifier / llm tiers **hard-fail at boot** if their models or key are
missing. See the comments in `docker-compose.yml`.

## Scope

The edge covers the **request/response data plane**: memory (encode, recall,
forget, list, inspect), reasoning (plan, reason), the memory graph, the typed
graph (entities, relations, statements, export), and schema. That is the surface
most integrations need, and it's reachable with nothing but curl.

**What it deliberately does not expose:**

- **Open-ended streams** — `SUBSCRIBE` / `UNSUBSCRIBE`, and the schema *version*
  listing. The rule is flatten it or omit it, never half-expose it: where a verb
  streams but terminates (traverse, list, graph export) the edge folds the frames
  into one JSON body; where it doesn't, it's left off.
- **Transactions** — `TXN_BEGIN` / `TXN_COMMIT` / `TXN_ABORT` are scoped to a
  connection, and HTTP requests don't own one. Handing out a transaction id over
  a pooled connection would be a correctness lie, not a convenience.

For those, and for anything latency-sensitive, use the native `brain-db-sdk`
client — either against `brain` directly, or through this edge's opt-in
[wire proxy](#configuration-env), which gives you the full protocol while still
passing through the edge's rate limiting.
