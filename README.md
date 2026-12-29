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

Every 64-bit ID and LSN in requests and responses uses a canonical decimal
string (`"0"` or decimal digits without a leading zero), with JSON numbers
and non-canonical strings refused as `422 validation.failed` in bodies and
non-canonical path or query values refused as `400 request.invalid`, subject
to the filter-list error documented in [Change feed](#change-feed).
Timestamps and counts stay JSON numbers.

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
| Header absent | Delegated `POST /v1/memories`, `POST /v1/memories/{id}/supersede`, `POST /v1/memories/{id}/restore` and `POST /v1/memories/{id}/reextract` return HTTP 400 with problem code `scope.subject_required`. Delegated reads can omit the header. |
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

The `X-Brain-Subject` header names the end user whose rows are being read or
written. A `POST /v1/recall` request may also send a `subject` in its body to
name a graph entity for the lookup.

Self-hosted, the header is not read: the key you authenticate with *is* the
subject there, and erasing a subject means destroying that key's data set.

### Memory, reasoning, identity

| Method   | Path              | Body / query                               | Returns |
| -------- | ----------------- | ------------------------------------------ | ------- |
| `POST`   | `/v1/memories`    | `{ text, source_context?, session?, wait?, allow_duplicates?, client_request_id? }`         | `{ memory_id, was_deduplicated, salience, kind, ingested_at, auto_edges_added, lsn, space_id, session_id, edges_out_count, embedding_model_fp, pending_stages, has_active_schema, processing_lag, trace? }` — optional `session` and returned `memory_id`, `lsn` and `session_id` are decimal strings; `processing_lag` is a JSON number. See [Write acknowledgement](#write-acknowledgement) |
| `GET`    | `/v1/memories`    | `limit?` (1–100, default 50), `cursor?`, `sort?` (`created`), `dir?` (`desc` default \| `asc`), `q?`, `kinds?`, `state?`, `pipeline?`, `speaker?`, `entity?`, `session?`, `ids?`, `ingested_from?`, `ingested_to?` | `{ data, meta }` — memory rows and pagination metadata. Each row carries `ingested_at` (decimal string, Brain ingestion time) and optional `created_at` (the source's creation time at its stated precision); `ingested_from` and `ingested_to` bound ingestion time in Unix nanoseconds |
| `DELETE` | `/v1/memories`    | `{ memory_id, hard? }`                     | `{ memory_id, was_already_forgotten, edges_removed, restore_until }` — `restore_until` is the restore deadline in Unix nanoseconds, `null` when there is none |
| `POST` | `/v1/memories/feedback` | `{ items: [{ memory_id, verdict, statement_id? }] }` — 1–64 items on distinct memories; `verdict` is `used`, `not_used` or `wrong` | `{ recorded, unknown, wrong_claims, recorded_at_unix_nanos }` — see [Feedback and speakers](#feedback-and-speakers) |
| `GET` | `/v1/memories/speakers` | `limit?` (1–100, default 50), `cursor?` | `{ data: [{ name }], meta: { next_cursor? } }` — the speakers live memories name; see [Feedback and speakers](#feedback-and-speakers) |
| `GET` | `/v1/memories/{id}` | — | The memory list row plus `text_len`, `lsn`, `stored_at`, `supersedes?`, `superseded_by?`, `restore_until?`, `pipeline` and `source?` — see [Memory lifecycle writes](#memory-lifecycle-writes) |
| `POST` | `/v1/memories/{id}/supersede` | `{ text, source_context?, session?, client_request_id? }` | `{ memory_id, superseded_id, lsn, pending_stages }` — writes the replacement and retires `{id}` in one transaction |
| `POST` | `/v1/memories/{id}/restore` | — | `{ memory_id, outcome }` — `outcome` is `restored` or `already_active` |
| `POST` | `/v1/memories/{id}/reextract` | — | `{ memory_id, outcome, write_lsn }` — `outcome` is `queued` or `already_extracted` |
| `GET` | `/v1/memories/{id}/inspect` | `section_limit?` (1–200, default 50), `as_of?` (record time in Unix nanoseconds), `include?` (`vector`), `trace?`, `limit?` and per-collection cursors (`trace=true` only) | `{ memory_id, text, sections, pending, vector?, source_context?, assertion_inspect? }` — memory anatomy. Traced inspection adds the source context and one page of the bounded assertion set and derivation receipt per collection |
| `GET` | `/v1/memories/{id}/similar` | `limit?` (1–100, default 10), `min_score?` (finite, 0–1 inclusive), `same_speaker?` (default `false`) | `{ data, meta: { incomplete } }` — live peers ranked by similarity to the stored embedding, excluding the seed. Each row adds `score` to the memory list row. `same_speaker=true` requires equal stored speakers, including two absent speakers |
| `GET` | `/v1/memories/{id}/history` | `limit?` (1–100, default 50), `cursor?` | `{ data, meta: { next_cursor?, truncated_before? } }` — the memory's changes in chronological order (the body contains only `data` and `meta`) |
| `GET` | `/v1/memories/{id}/related` | `group?`, `limit?` (1–100, default 5), `cursor?` (requires `group`) | `{ data: [{ group, count, items, next_cursor? }], meta: {} }` — related memories grouped by relationship. Each item is a memory list row plus `via`, the UUIDs it shares with the anchor memory |
| `POST`   | `/v1/recall`      | `{ query, max_results?, subject?, include_text?, include_graph?, include_edges?, include_trace?, want?, resolved_cell?, claims_cursor?, confidence_threshold?, session_filter?, age_bound_unix_nanos?, as_of_record_time_unix_nanos?, kinds?, speaker?, entity?, state?, salience_floor?, time_window? }` | `{ shape, evidence_complete, relevance, memories, shape_disposition, claims, sets, paths, checked_answer, is_final, cumulative_count, settled_through_lsn, accepted_write_lsn, premise?, degraded?, empty_reason?, emptied_by_state?, cell?, claims_next_cursor?, estimated_remaining?, trace? }` — see [Recall](#recall) |
| `POST`   | `/v1/links`       | `{ source, target, kind, weight? }`        | `{ source, target, kind, weight, created_at_unix_nanos, already_existed }` |
| `DELETE` | `/v1/links`       | `{ source, target, kind }`                 | `{ source, target, kind, removed }` |
| `POST`   | `/v1/plan`        | `{ start:{text\|memory_id}, goal:{…}, max_steps?, strategy? }` | `{ steps: [{ step_index, memory_id, text, transition_kind, confidence, estimated_distance_to_goal }] }` |
| `POST`   | `/v1/reason`      | `{ observation:{text\|memory_id}, depth?, confidence_threshold?, max_inferences? }` | `{ inferences: [{ step_index, claim, supporting_memories, contradicting_memories, confidence, inference_kind }] }` |
| `GET`    | `/v1/whoami`      | —                                          | `{ namespace, space_id, space, brain_space_id, permissions }` |
| `GET`    | `/v1/capabilities`| —                                          | `{ rerank, llm_extractor, classifier_extractor, pattern_extractor, schema_namespaces, vector_dim }` |
| `GET`    | `/health/live`    | —                                          | `200` (process is up) |
| `GET`    | `/health/ready`   | —                                          | `200` when Brain is reachable, else `503` |

The memory write routes (`POST /v1/memories`, `POST /v1/memories/vector` and
`POST /v1/memories/{id}/supersede`) accept optional `source_context` alongside
the utterance in `text`. Source context can carry `created_at`, `creator`,
`submitter`, `audience` entries with `agent` and `primary`, `source` with
`id`, `title` and `part_of`, `attachments` with `text` and `media_type`,
and `lang` and `region`. Supply `created_at` as a civil or instant value
with its precision and optional zone. Omit it when the source time is unknown.

Source context also declares the utterance, each field optional:
`source_kind` (`conversation_turn`, `document`, `email`, `note`, `log`,
`tool_output`, `instructions`, `narrative`, `form`), `creator_kind`
(`person`, `agent`, `service`, `tool`, `device`), `participants` (at most 64
names), `audience_group`, `on_behalf_of` and `organization`. The addressee is
the single primary `audience` member, else the single participant other than
the creator; a segment's `creator` speaks inside its span. Brain binds the
speaker, addressee, reader, speaker group and narrator a fact refers to to
these declared agents, and embeds the memory's meaning with its speaker's
name paired to the text. An unknown kind or a 65th participant is refused
with HTTP 422. Undeclared fields are absent when source context is read back.

Brain assigns `ingested_at` and returns it as a decimal string of Unix
nanoseconds. The write routes reject a client-supplied `ingested_at` with
HTTP 422 (`validation.failed`). On recall, `assertion.time` describes the
assertion that promoted a hit or exchange turn. A known time includes the
bounds, precision and approximation, with a span or anchor when available.

Edge kinds: `caused` · `followed_by` · `derived_from` · `similar_to` · `contradicts` · `supports` · `references` · `part_of` · `supersedes` · `continued_by`.
`supersedes` points from the memory stating a newer value of a fact to the memory whose value it displaced; Brain also derives it when a memory's assertions are published.
`continued_by` points from a memory to the next memory of its thread: the same subject's events, the same fact, or the same relation between the same two entities.

Memory ids are decimal strings (they exceed the JS safe-integer range).

#### Write acknowledgement

`POST /v1/memories` with `wait: "ack"` (the default) answers once the write is
durable, and the memory is readable by text at once. Its meaning (vector
similarity), similarity and temporal links, and extracted facts follow:
`pending_stages` lists that work (`embedding`, `auto_edge`, `temporal_edge`,
`extractor`) and `processing_lag` counts the space's memories still queued for
embedding and extraction when the write was acknowledged. To read the write
fully settled, send `wait: "derived"`, poll `GET /v1/spaces/{space}/status`
until `settled_through_lsn` reaches the returned `lsn`, or follow its stages on
`GET /v1/subscribe`. Then check `failed_writes`, `first_failure` and
`latest_failure`: a write whose derivation failed terminally is settled with its
failure and does not hold `settled_through_lsn` back.

Processing lag is not an error. While a space's lag stays within its
`processing_lag_budget`, writes are admitted at once; above it Brain holds a
write while the space drains, and refuses it only when the lag outlasts the
write's deadline. That refusal is `503 engine.unavailable` with `engine_code`
`overloaded` and a `Retry-After` in whole seconds; retry no sooner.

#### Recall

`query` is a required string. Recall searches the authenticated caller's resolved
`(namespace, space)`. `max_results` defaults to 10, accepts 0 for Brain's server
default and is clamped to 1,000. `include_text` and `include_graph` default to
`true`. `include_edges` and `include_trace` default to `false`.

- `kinds` is an array of memory kinds and defaults to an empty array, which selects
  all kinds. `speaker` filters by stored speaker and `entity` takes a UUID.
- `state` accepts `current` (default), `superseded` and `forgotten`.
  `confidence_threshold` and `salience_floor` are numeric and default to 0.
- `session_filter` takes an array of canonical unsigned 64-bit decimal strings. Omit it
  or pass an empty array to search across sessions in the resolved space.
  `age_bound_unix_nanos` sets a lower event-time cutoff. Use
  `as_of_record_time_unix_nanos` to read as of a record time. Both take unsigned
  Unix nanoseconds and default to absent.
- `subject` names a graph entity. `want` accepts `singular`, `set`, `scalar`
  or `passages`. A shaped claim lookup can supply `resolved_cell` with a UUID
  `subject` and a string `predicate`. Pass the returned lowercase hexadecimal
  `claims_next_cursor` as `claims_cursor` to fetch the next claims page.
- `time_window` says when the asked-about memories were said, in one of two
  forms: a range, `from_unix_nanos` (inclusive) and/or `until_unix_nanos`
  (exclusive), or only `reference_unix_nanos`, the instant the question is asked
  at, against which the dates the cue writes are read (a date without a year is
  its latest occurrence on or before the reference). Each is signed Unix
  nanoseconds. Memories said inside the window rank higher, and so do memories
  evidencing a claim whose own words date what it states inside the window
  (its event time, else the start of its occurred time); none is removed.
  Without a window, dates the cue writes with a year still form one. A window
  naming neither form or both, or a range whose `from_unix_nanos` is not before
  `until_unix_nanos`, is refused 400 `request.invalid`; any other key is refused
  422.

`memories` carries hits in Brain's returned ranking order. `evidence_complete`
is false when the answer rests on more evidence than the response includes.
`settled_through_lsn` and `accepted_write_lsn` are the space's settled
watermark and newest accepted write when the read started, as decimal strings.
Every write at or below `settled_through_lsn` is fully visible to the read
(meaning, links, facts); a memory matched by text can be newer.
`degraded`, when present, names the part of the read pipeline the answer was
read without. `semantic_unavailable`: the embedding endpoint has not verified
the deployment's vector space or is unreachable, so the query was not embedded
and the answer was read from term, entity and structured matches only. A later
recall reads the full pipeline once the endpoint answers. `graph_walk`: the
walk of the query's chain of relations stopped at the deadline before its last
relation, so `paths` includes partial paths stopped at `deadline`.
`semantic_partial`: the semantic lane stopped at the end of its share of the
deadline after scoring part of the space, so a memory it did not reach can be
missing; every returned memory's rank and score are exact.
`semantic_approximate`: the semantic lane's candidates came from the space's
approximate index, so a memory the index did not offer can be missing; every
returned memory was re-read and re-scored exactly. `slots_partial`: binding the
query's subject slots against the space's inventory stopped at its share of the
deadline or its work allowance before every slot was bound, so a memory reached
only through an unbound slot can be missing; every returned memory's rank and
score are exact. A recall that lost more than one part reports the one that
lost the most information, in the order `semantic_unavailable`,
`semantic_partial`, `slots_partial`, `semantic_approximate`, `graph_walk`. It is absent when the recall ran whole.
`sets` lists, for each holder the query binds, what the holder has under the
spans its cue binds, past the hit limit, from the final frame, in plan order.
Each set is `{ holder, spans, members, total, truncation }`. `spans` lists
every span the cue bound for the holder, in cue order, each
`{ readings, relaxed, occurrences? }`: `readings` are the ways the span's words
bound, each `{ label, kind }` with `kind` `relation` (the holder's claims as
subject), `relation_of` (claims whose object is the holder; the members are
their subjects), `class` (the holder's values of one entity class) or `holds`
(everything the holder holds); `relaxed` marks a span the read dropped because
no set satisfies it beside the others; `occurrences`, absent for holdings and
facts, is `{ occurrences, open_ended, possibly_restated }`. Members satisfy
every span not marked `relaxed`. Each member is
`{ claim, role, occurrences, occurrence_total, evidence }`: the claim shaped as
on a hit; `role` `object` when the member is what the holder has, `subject`
when the holder is the claim's object; `occurrences` the earliest
`{ memory_id, session_ordinal, at_unix_nanos }` that fit, out of
`occurrence_total`; and `evidence` either `{ type: "hit", rank }`, the
zero-based rank of the page hit that tells the member, or
`{ type: "quote", memory_id, text }`, a quote of at most 160 UTF-8 bytes from
one of the listed occurrences, `text` null when `include_text` is false.
`at_unix_nanos` is the claim's event time, else when the citing memory
happened as its source says (a zone-less time read as UTC), else `null`.
`total` counts every member found. Sets are bounded by the response's encoded
size, not by a fixed count: an untruncated set lists every member, and
`truncation` is `null`; otherwise it is `budget` when the byte budget was spent
(`total` is exact) or `deadline` when the request deadline stopped the read
(`total` is a lower bound), and covers a member listing fewer occurrences than
its `occurrence_total` too. `sets` is empty when the query binds none.
`checked_answer` is `null` when the final recall frame has no checked
relationship result. A result has one `state`:

| State | Additional fields |
| --- | --- |
| `value` | `row` |
| `list` | `rows` in result order |
| `count` | `count` as an exact unsigned decimal string, and `sources` |
| `absent` | None |
| `ambiguous` | None |
| `incomplete` | `reason` |

Each row has a `value` and `sources`. Each source is an admitted memory ID
encoded as a decimal string, in citation order. A row's `value` has a `type`
and a nested `value`: `claim` carries a typed claim value, `boolean` carries a
JSON boolean, and `statement` carries a typed statement object (the same
shape as [Typed graph](#typed-graph), including nanoseconds for `unix_nanos`).
An incomplete result's `reason` is one of `unbound`, `binding_budget`,
`unavailable`, `deadline`, `row_budget`, `work_budget`, `frontier_budget`,
`page_budget`, `source_unavailable`, `unsupported_projection`,
`premise_unproven`, and `execution`.

`paths` lists the graph paths the query's chain of relations walked from the
subjects it binds, from the final frame: at most six, complete paths before
partial ones, each group by descending `score`; empty when the recall walked no
chain. A path is `{ anchor, edges, answer, completion, score, truncated_steps }`.
`anchor` is `{ entity, operand, ambiguous }`: the entity the path starts from,
the position of the query's subject operand it binds, and whether that subject
named several entities (an answer reached from one is not certain). `edges`
lists at most eight edges crossed in order, each `{ evidence, relation,
direction, from, to, memories }`. `evidence` names the stored row the edge
crossed, tagged by `type`: `{ type: "claim", statement_id }` (a statement
UUID) or `{ type: "assertion_relation", relation_id, from_role, to_role, time
}`, a relation an assertion projects: its relation UUID, the roles
`{ slot, name? }` the edge's `from` and `to` ends fill in that assertion (as on
`/v1/relations`), and the assertion's `time`, shaped as a claim's
`assertion_times[].time`. `relation` is shaped as on a hit claim, `direction`
is `forward` (`from` is the claim's subject) or `backward` (`from` is its
object), `from` an entity `{ id, name, kind }`, `to` a value shaped as a hit
claim's `value`, and `memories` at most two citing memories
`{ memory_id, quote }` in source order (empty for a claim stated directly;
`quote` null when the text could not be read or `include_text` is false).
`completion` is `{ state: "complete" }` or `{ state: "partial", reached, of,
stop }`: a partial path crossed `reached` of the chain's `of` relations, then
stopped at `deadline`, `rows` (the recall's graph row allowance was spent),
`no_edge` (no live claim continues it) or `kind_mismatch` (its last entity is
not of the class asked for; the only stop after every relation). A complete
path's `answer` is the far end of its last edge; a partial path's is null.
`score` is the product of the path's edge weights, how well stored evidence
supports it rather than how similar it is to the query; `truncated_steps`
counts edges read from a relation range with more rows than the walk's share.
`relevance` says whether a `passages` answer found anything that answers the
query, judged against the space's own statistics: `matched` when a hit's
`confidence` reaches 0.5, `no_match` when none does (then `memories` is empty —
unlike an empty space or an over-narrow filter, which answer `unjudged`), and
`unjudged` for every other shape or a space that measured no relevance
populations. Ranking does not change.
`premise`, when present, says whether the entities the query names hold the
facts that answer it, judged by entity id: `state` is `supported` (a matching
fact has a named entity as its subject, bound by a declared or model-derived
resolution), `contradicted` (a stored claim excludes the premise; the absence
of the named subject's claims never does),
`no_evidence` (the memories read are settled and no fact matched), `contested`
(facts affirm and deny it with nothing ordering them) or `unknown` (nothing
bound decides it and the memories read cannot show that nothing matches —
not a "no"). `contradiction`, present exactly when `contradicted`, is
`other_subject` (another subject holds the asked thing under a relation the
schema declares to hold for one subject per object, a relation type of
cardinality one-to-one or one-to-many), `value` (the named subject holds
another value of a one-valued relation) or `denied` (the named subjects' own
claims deny it in more memories than affirm it). `unknown`, present exactly
when `unknown`, is `unresolved` (a matching fact whose subject no reference
resolved), `extraction_pending`, `extraction_failed` or `read_fault` (a memory
ranking above every settled one), or `other_holder` (no named subject holds a
matching fact and other subjects do, under no relation that excludes the named
one). `asked` lists the named entities' UUIDs, and `found` the named entities
holding a matching fact (`supported`), the other subjects whose claim excludes
the named one (`contradicted` by `other_subject`), the disagreeing entities
(`contested`) or the other subjects holding the asked fact (`unknown` with
`other_holder`). `claims` lists `{ statement, memory, subject, basis }` the
judgement rests on — `basis` is `{ basis: "declared", agent }`,
`{ basis: "composer", label }` (model-derived; `label` nullable) or
`{ basis: "unrecorded" }`; for `unknown` it is empty except the other
subjects' claims under `other_holder` — and `memories` lists each memory read, strongest
first, as `{ memory, extraction, unresolved }` with `extraction` `settled`,
`pending`, `failed` or `read_fault`. Memory ids are decimal strings. `premise`
is absent for a cell, event or scalar answer and for a query that names no
known entity.
Each hit carries:

- Decimal strings `memory_id` and `session_id`, a nullable numeric
  `session_ordinal`, and a nullable `space_id`.
- `text`, nullable `creator`, `kind`, `confidence`, `salience_now` and
  `salience_initial`. `confidence` is calibrated relevance in `[0, 1]`, not a
  cosine: how strongly the hit answers the query against the space's own
  populations of answering and unrelated pairs, with 0.5 the decision point
  `relevance` applies and `0` when nothing was judged. `lifecycle`, `counts` and `pipeline` use the state objects
  described in the memory read and lifecycle sections below.
- Decimal string `ingested_at` (Brain ingestion time), optional `created_at`
  (the source's creation time at its stated precision) and `assertion` (the
  promoting assertion's `id` and nullable `time`), nullable numeric
  `consolidated_at_unix_nanos`, decimal string `lsn`, numeric `flags`, and numeric
  `edges_in_count` and `edges_out_count`. `graph` is present when enrichment is
  returned. `edges` is nullable.
- `fused_score` is the reciprocal-rank fusion score. `rerank_score` is the
  cross-encoder's raw score, or null when the hit was unscored. The HTTP
  projection sets `score` to `rerank_score` when present and to `fused_score`
  otherwise. `similarity_score` is the semantic lane's cosine, or 0 for hits
  found outside that lane. `contributing_retrievers` names the lanes that found
  the hit (`semantic`, `lexical`, `graph`, `statement`).
- `claims` lists at most six claims the memory evidences that helped
  retrieve it, each attributed to its holder; it is empty when none did. A
  claim is `{ holder, subject_text, relation, value, polarity, modality, kind,
  event_at_unix_nanos, assertion_times, currency, sources }`: `holder` is null or the entity
  `{ id, name, kind }` (UUID, nullable canonical name, nullable open kind such
  as `person`); `subject_text` is the subject as the memory spells it;
  `relation` is `{ class, label }` with `class` `holding`, `property` (with
  `cardinality` `one` or `many`), `sense` or `declared`; `value` is tagged by
  `type`: `entity` (`entity`, `classes`, at most two), `literal` (`text`),
  `quantity` (decimal strings `value` and nullable `high`, nullable `unit`) or
  `time` (`stated`, ISO 8601 / EDTF); `kind` is `event` or `state`;
  `event_at_unix_nanos` is nullable; `assertion_times` lists, for at most
  three supporting assertions, `{ assertion_id, citation, time,
  recorded_at_unix_nanos }` (empty when none was projected): the assertion
  `{ memory_id, generation, ordinal }` (decimal-string memory id and
  generation), the half-open byte range `{ start, end }` it occupies in its
  memory's text, when Brain recorded it, and `time` tagged by `state`:
  `{ state: "unknown", axis }` or `{ state: "stated", axis, start, end,
  precision, approximate, anchor }`, with `axis` `occurred`, `valid` or
  `recorded`; `start` and `end` each `{ known: <point> }`,
  `{ uncertain: <point> }`, `"open"`, `"unknown"` or `"unresolved"`, a point
  being `{ instant: "<decimal Unix nanoseconds>" }` or `{ civil: { year,
  month, day, hour, minute, second, nanosecond } }`; `precision` as on
  `source_context.created_at`; and `anchor` tagged by `type`: `absolute`,
  `source_created` or `source_recorded` (`at`, a point or null) or
  `assertion` (`ordinal` of another assertion of the same derivation,
  `relation` `before`, `after`, `during`, `starts`, `ends` or `until`);
  `currency` is `current`, `ended`,
  `superseded` or `contested`; `sources` is `{ count, first }`, `first`
  listing exactly `min(count, 3)` citing `{ memory_id, session_ordinal }`.
  `matched_question` is null or `{ ordinal, source, text, answer_range }`: the
  stored answered question that brought the hit into the recall, its numeric
  ordinal among the memory's stored questions, source `hyde` or `turn`, and
  `answer_range: { start, end }`, the byte range of the memory text that
  answers it.
- `attachments`, present only when the memory has any, lists what its
  source's attachments are described as (`{ text, media_type }`, as supplied in
  `source_context.attachments` on write), in the order supplied. Recall
  searches the descriptions with the memory's text.
- `exchange` contains one to three turns in session order, each with
  `memory_id` (decimal string), `text`, `ingested_at` (decimal string),
  optional `created_at`, `assertion` and `attachments`, nullable `creator` and
  `matched`. Exactly one turn is matched and its ID equals the hit ID. Exchange
  text is null, and its `attachments` are omitted, when `include_text` is false.

With `include_trace: true`, the returned trace contains `matched_questions`
with one `{ memory_id, question }` entry for each hit with a matched question.
The ID is a decimal string and `question` is the hit's `matched_question`
object. Each `retrievers` entry names its retriever family (`name`) and its
`lane` (`memory_lexical`, `semantic`, `statement_lexical`,
`statement_vector`, `hype`, `typed_graph`, …); the answered-question lane is
`hype`. The trace also includes `space_reads`, `filter_chain`,
`rerank`, `total_latency_ms`, `fusion`, `assembly`, `resolution`, `embed`,
`diagnostics` and `occurrence: { seeds, admissions, reached, visited, cap, hop }`.
Each `space_reads` entry is `{ space_id, tip, coverage, strategy,
frames_opened, rows_visited, rows_scored, rows_dropped_dead, hits,
latency_micros, planned }`: `rows_visited` counts the rows the read took from
the space (every row an exact scan visited, or every candidate an index probe
re-read), and `planned`, null when the read was not planned from the space's
statistics, is `{ path, regime, ef, rows, estimate_micros, share_micros,
index_wanted }` with `path` `exact`, `ann` (the approximate index probed, every
candidate re-scored exactly) or `exact_bounded` (rows scored exactly until the
read's share of the deadline ends), and `regime` naming which rows feed the
path: `unfiltered` (every row), `scan_filtered` (an exact scan whose filter
drops excluded rows), `over_matches` (only the counted matches, scored
exactly; `rows` is the match count), `match_aware` (the index probes only lists
holding admitted rows; `rows` is the match count) or `deepened` (the index
probe deepened by the filter's inverse selectivity, its re-read post-filtered).
`diagnostics.omitted_evidence` names the parts of the evidence (`claims`,
`sets`) a read fault left out; it is empty when the response carries every
claim and set the recall read.

`diagnostics.relevance` appears when the read recorded a passage relevance
judgement. It carries `verdict` (`unjudged`, `matched`, or `no_match`),
the nullable `memory_scale`, `question_scale`, and `statement_scale`, and
`hits` in recall rank order. Each scale is `{ answering, other, floor }`.
The first two fields count the measured cosine populations. The nullable
`floor` is the least measured cosine whose confidence reaches one half.
Each hit carries a decimal `memory_id`, nullable evidence fields `cosine`,
`memory`, `question_cosine`, `question`, `statement_cosine`, `statement`, and
`terms`, plus boolean `structured` and numeric `confidence`. A `no_match`
trace can carry judged hits even when the response's `memories` is empty.

`diagnostics.multihop` appears when the read recorded multihop diagnostics.
Its `identity` carries `build_id`, `query_id`, `namespace_id`, `space_id`,
`generation_id`, `records_frontier`, and an optional `overlay` with
`transaction_id` and `frontier`. The optional `slots`, `clauses`, `lanes`,
`dispositions`, `ranks`, `coverage`, and `hydration` sections each carry
`{ observed, rows, truncated }`. The rows sample slot resolutions, retrieval
clauses, lane budgets, candidate dispositions, ranks, coverage decisions,
and hydration outcomes respectively. Memory IDs, including window anchors,
evidence memory IDs, and witness memory IDs, are decimal strings. UUIDs are
strings and `query_id` is a 32-digit hexadecimal string.

`walk`, present only when the recall planned a chain of relations, is
`{ depths, refused, cycles_skipped, witness_rejects, stop, reads, elapsed_us,
slowest_read_us, paths }`: one `{ rows_allowed, rows_read, states_expanded,
pruned, truncated }` per depth reached; the claims read and not stepped by
reason `{ superseded, denied, modality, unbound, not_admitted, out_of_window }`;
edges skipped because their far entity was already on the path; steps refused
because the bridge entity's spellings do not nest; `stop`, null or
`{ reason, depth }` with a `completion` stop reason and the one-based depth
whose read was not made; range reads; the walk's and its slowest read's
microseconds; and one `{ complete, reserved }` per path in response order,
`reserved` counting page places the path's evidence memories took that no lane
had filled.
`embed` is `{ cue_latency_ms, query_latency_ms, query_reused_cue,
query_hedge_fired, query_hedge_won, semantic_unavailable }`;
`semantic_unavailable` is true when the query went unembedded because the
embedding endpoint has not verified the vector space or is unreachable, so the
semantic lane did not run.
`reached` counts the distinct memories the occurrence walk and the second hop
reached, lane-found ones included; `admissions` counts the reached memories no
direct lane found, admitted below every lane candidate. `hop` is
`{ reads, hubs_skipped, steps_rejected_by_witness, paths }`, each path
`{ seed, r1, entity, r2, target, path_score, depth, admitted }`, strongest
first: `seed` and `target` are decimal memory ID strings, `entity` the bridge
entity's UUID, `r1`/`r2` the statements binding it (UUIDs, `null` when the seed
or target binds it by mention or a witnessed spelling only), `depth` is always
2, and `admitted` is false when a direct lane had already found the target.
`filter_chain.before` counts every fused candidate, and the `after_*` counts
follow the steps in order: `salience` (the recall's salience floor), `type`,
`temporal`, `confidence`, `tombstone`, `supersession`, `as_of`, `summary`
(a consolidated memory withheld because every source it derives from ranks
ahead of it) and `limit`. Every fused candidate is either returned or named in
exactly one `dropped_by_*` list; each list holds at most 64 ids and the counts
are exact. The
`visited` count includes rejected entries. `cap` is the first traversal cap
hit, or null. A space read reports `coverage: "unavailable"` when Brain has
no resident coverage measurement.

An invalid `kinds`, `entity` or `state` filter returns `400 request.invalid`.
An undeclared request field returns `422 validation.failed`. Recall returns
Problems as `application/problem+json` and reports retry waits in
`Retry-After` for `429 rate_limited` and `503 engine.unavailable` when
Brain supplies a retry delay.

#### Memory read responses

The list defaults to `state=current` and also accepts `superseded` and
`forgotten`. `pipeline` accepts `settled`, `processing` and `failed`. Pass
`entity` as a UUID, `session` as a canonical unsigned 64-bit decimal string,
`kinds` as comma-separated
memory kinds and `ids` as up to 100 comma-separated decimal memory IDs.
`ingested_from` and `ingested_to` bound Brain ingestion time, in Unix
nanoseconds and ascending range order.

List rows carry the decimal string `memory_id`, `text`, `kind`, nullable
`speaker`, `space_id`, decimal string `session_id`, nullable numeric `session_ordinal`,
decimal string `ingested_at`, optional `created_at`, `lifecycle`, `salience_now`,
`salience_initial`, `counts` and `pipeline`. When present, `source` contains
optional `client_request_id` (the caller-supplied request ID) and `key_id`
(the authenticated Brain principal's key UUID).

`counts` is `{ state: "exact", value: { statements, entities, people, relations, links_in, links_out } }`
or `{ state: "unknown", reason }`. `people` counts the entities of the
built-in Person type or of the `person` kind and is included in `entities`.
`pipeline` is `{ state: "settled" }`, `{ state: "processing", stage? }`,
`{ state: "failed", stage, cause }` or `{ state: "unknown", reason }`, with
snake_case stage and cause names. Similar rows share this shape.

`meta.total` carries `exactness` (`exact`, `estimate` or `unknown`) and a
numeric `value` when exact or estimated. A page can be short and still have
`meta.next_cursor`. Pass that opaque hex token back with the same filters.
The cursor is omitted when the scan is exhausted. `meta.scanned_through`,
when present, gives the ingestion time reached when the visit budget stopped
the page.

Inspect always includes the `links` section. `statements`, `entities`,
`relations`, `questions`, `keywords`, `indexing` and `exchange` are included
when available. Each section has `{ items, total, truncated }`, with `total`
null when an exact count is unavailable. `exchange` items are recall's
exchange turns, text and `attachments` included. `pending` names sections still
being processed. Request `include=vector` to include the `vector` field.

`trace=true` adds `source_context` and `assertion_inspect`: one page of the
memory's current assertions and of each derivation-receipt collection.
`limit` bounds the rows per collection. Each page returns an opaque cursor;
pass it back under the collection's name (`assertions`, `detect_findings`,
`compose_used`, `compose_unused`, `compose_outcomes`, `admit_outcomes`,
`admit_downgrades`, `admit_diagnostics`) to resume that collection. `limit` or
a cursor without `trace=true` is `400 request.invalid`.
An assertion row's `property` is `null` or `{ name, values }`: the property of
the subject whose value the object states, with `values` `one` (a later value
replaces an earlier one) or `many` (values accumulate). A time's optional
`explanation` carries `precision`, `anchor` and `reference`: `said_at` or
`ingested_at`, the clock relative expressions resolved against, or `null` when
the cited segments state different said-at times. Time values are EDTF and
include time of day (`2026-03-02T09:30`, with `Z` or an offset, and in
intervals) and yearless dates (`XXXX-03-02`). A repeating time carries `rule`,
a canonical RFC 5545 recurrence rule (`FREQ=MONTHLY;BYDAY=1MO`); its `value` is
then never one calendar day, only `null`, a time of day, a month or year, or
the period the rule holds over (`2027-01-04/..`). `rule` is absent for a time
that does not repeat. Entity sections carry each
entity's open `kind` (nullable). A failed compose receipt names its cause:
`deferred`, `deadline`, `provider` (a permanent provider refusal, such as a
rejected key; terminal on the first failure), `unavailable` (a transient
provider failure, retried until the stage ends `retry_exhausted`),
`invalid_output`, `limit_exceeded` or `declined` (the provider served the call but
the reply held no composition; the memory settles with no facts from that
window). A compose refusal is `{ reason, path, detail }`: its `reason`, the
candidate `path`, and `detail`, present on every refusal and `null` for every
reason but `invalid_reference`. An `invalid_reference` refusal's `detail` is
`{ kind: "role", relation, slot, label, words, cause }` for a referring role
whose name or description cannot designate its referent (`cause` `uncited`:
words spelled nowhere the role may cite them from) or
`{ kind: "link", relation, cause }` for a fact link naming no fact (`cause`
`no_window_fact` or `no_prior_fact`); `relation` and `words` are present and
`null` when the composer gave none. A completed compose stage also carries
`opened` `{ rows, total, returned }`, at most 64 rows in every receipt form and
never paged by inspect cursors: each row
`{ ordinal, path, slot, label, key, words, cause }` is a referring role a decoded
fact kept open, with `key` `name`, `description` or `null` (kept as its words),
`words` the key's words else the role's words (`null` when it has none), and
`cause` `no_agent`, `no_identity`, `contradicted`, `no_referent` or
`no_members`. Time faults are admission diagnostics (`time_invalid_edtf`,
`time_precision_mismatch`, `time_duration_mismatch`,
`time_actual_after_created_at`, `time_unsplit_range`,
`time_year_from_reference`, `time_invalid_recurrence` for a proposed rule that
is not RFC 5545, dropped while the time keeps its value, and
`time_recurring_point` for one calendar day given for a repeating time, dropped
while the time keeps its rule), not compose refusals. An admit outcome's
`disposition` is `{ admitted: id }` or `{ dropped: reason }`; the reason
`self_relation` drops a fact whose two entity-valued roles bind the same entity
from the same cited words, and it counts in the space's `refused_facts`; a
reason outside the closed set is refused as an engine error. A participant value given
without a quote that names nothing the memory or its source says is left out
with the admission diagnostic `ungrounded_value` at `facts[i].roles[j].value`.
A fact another affirmed fact links to with `corrects` or `instead_of` is the
replaced value: composed `positive`, it is kept `negative` with the diagnostic
`replaced_value_denied` at `facts[i].polarity`. Each role and circumstance filler
carries `reference`: `null` when the composer labels no words for it, else
`{ span, label, resolution }` — `span` the cited words (`null` for an implied
subject), `label` `speaker`, `addressee`, `reader`, `speaker_group`,
`narrator`, `named`, `pro_form` or `described`, and `resolution`
`{ basis: "declared", agent }` (`creator`, `segment_creator`, `audience`,
`audience_group`, `organization`, `source`), `{ basis: "composer" }`,
`{ basis: "identity", rule: "short_form" }` or `{ basis: "generic" }` (no
individual is meant: the cited words refer to a kind or make a generic
mention). An
assertion's `modality` is `asked` when the source asks whether it holds and
states nothing about it. A fact's text is the memory's derivation text: the
stored text, then each nonblank attachment description after a blank line, so a
span may point past the stored text into a description. An `attribution` item's
`basis` is `stated`, `observed`, `reported`, `recorded`, `inferred` or `shared`;
a fact quoted from an attachment description is held by the creator with basis
`shared`. A quantity's `bound` is `exact`, `approximate`, `at_least` or
`at_most`: how its stated amount bounds the value. An assertion's `predicate`
carries `symmetric`, true when the relation holds the same with its
participants swapped (`friend`, `married to`). Inspect `statements` items and
statement reads carry `polarity`: `negative` is a value the subject does not
hold (denied or replaced), never the value it has. Recall `claims` items,
hit and set-member `claims` items and graph-enrichment `statements` items, inspect
`relations` items, `GET /v1/graph` edge `statement` objects and
`statement_created` change events carry `polarity` too. A `negative` claim is
never a member of a `singular`, `set` or `contested` answer, and a cell
holding only denials answers empty. The compose refusal `unsourced_denial` at
`facts[i].polarity` refuses a `negative` fact of a consolidated memory whose
values no source statement denies. The compose refusal `speech_act` at
`facts[i]` refuses a fact that is only the turn's speech act; it is stored as
neither statement nor edge. A role that refers to the speaker,
addressee, reader, speaker group or narrator binds to the agent the source
context declares; with none declared the role is kept open with `cause`
`no_agent` in the compose stage's `opened` rows. A role labelled as such an
agent that also carries a name or a description keeps the fact: the label
decides who the role is, and the extra field is ignored with the admission
diagnostic `agent_designation_ignored` at `facts[i].roles[j].name` or
`facts[i].roles[j].description`. A role's claim that its words name another
filler of its fact is dropped and the fact kept with the admission diagnostic
`same_as_malformed` (it names no single filler, or its words are not quoted or
not name-sized) or `same_as_no_entity` (it names a filler that bound no
entity), both at `facts[i].roles[j].same_as`.

History entries carry `at` (record time in Unix nanoseconds, a JSON number),
`change` and, when present, `object_id` (UUID), `by_memory` (decimal memory ID)
and `actor` (UUID). `change` is one of `stored`, `fact_added`,
`fact_superseded`, `fact_retracted`, `relation_added`, `relation_superseded`,
`linked`, `unlinked`, `superseded`, `forgotten`, `restored` and `reextracted`.
`meta.next_cursor` is an opaque hex token, omitted when the history is
exhausted. `meta.truncated_before`, when present, is the Unix-nanosecond time
before which older entries are no longer kept.

Related reads return one entry per group. `group` is one of `shared_entity`,
`shared_relation`, `contradicts`, `supersedes`, `superseded_by` and
`same_exchange`. Without `group`, every group is returned with up to `limit`
items each; with `group`, only that group. A related memory appears once per
group; `via` lists every entity or relation-pair UUID it shares with the anchor
memory in a `shared_entity` or `shared_relation` group and is empty in the
others. `count` is a JSON number: the number of distinct related memories when
`count_exact` is `true`, otherwise the group's evidence pair count, an upper
bound on them. A group's `next_cursor` is an opaque hex token, omitted when the
group is exhausted; pass it back with the same `group` to read the next page.

#### Memory lifecycle writes

A memory is `current`, `superseded` or `forgotten`; `lifecycle` on the list row
and detail reports which, as `{ state: "current" }`,
`{ state: "superseded", superseded_by }` or
`{ state: "forgotten", forgotten_at, restore_until? }`. Supersede, restore and
reextract act on the credential's resolved `(namespace, space)`, take the
decimal memory ID in the path, need `X-Brain-Subject` when delegated, and
forward `Idempotency-Key`. Each returns `200` with only its documented
resource fields. Refusals use `application/problem+json` with the matched route
template as `instance`, for example `/v1/memories/{id}/supersede`. A memory that
is missing or belongs to another space receives `404 resource.not_found`.

**Write source.** `POST /v1/memories` and `POST /v1/memories/{id}/supersede`
accept an optional `client_request_id`: an opaque caller ID of 1–128 UTF-8
bytes, stored with the memory. An empty or longer value is
`400 request.invalid` naming the field, and nothing is written. The memory
then reports `source` on its list row and detail, with `client_request_id`
when one was supplied and `key_id`, the UUID of the Brain key that wrote it.
Absent fields are omitted, and `source` is omitted when the memory has no
recorded source. The session stays on the row's `session_id` and
`session_ordinal`. `client_request_id` is attribution, not deduplication: send
`Idempotency-Key` to make a retry safe.

For encode and supersede, the credential resolver's request ID hook can supply
a host ID after body validation. A host ID replaces the body ID. If the hook
returns no ID, the edge forwards the body value.

**Detail.** `GET /v1/memories/{id}` returns the list row's fields plus
`text_len`, `lsn` (decimal string) and `stored_at` (Brain ingestion time in
Unix nanoseconds), `supersedes` and `superseded_by` (decimal memory IDs, each
omitted when absent), `restore_until` (present only on a softly forgotten
memory with a deadline), `pipeline` (null when unknown) and `source`.
`pipeline` is `{ settled, halted, stages }`: `settled` is true when the write's
attempt completed all required work, `halted` when it ended with nothing
outstanding and a failed stage, which only an operator repair continues. Each
stage is `{ stage, state, attempt, at }`, with `cause` on a failed stage. The detail
is read from one snapshot. A path ID that is not a decimal memory ID is
`400 request.invalid`, a missing memory `404 resource.not_found`.

**Supersede.** `POST /v1/memories/{id}/supersede` writes `text` as a new
memory and marks `{id}` superseded by it, in one durable transaction. The body
accepts optional `source_context` (the same object `POST /v1/memories` takes),
`client_request_id` and `session`. Send `session` as a canonical unsigned 64-bit decimal string such
as `"9007199254740993"`. Omit it to use session `"0"`. Any invalid `session`
receives `422 validation.failed` on `session`. Unknown fields are refused. The
result names the new `memory_id`, the replaced `superseded_id` and the commit
`lsn`, all decimal strings, plus the `pending_stages` still to run (`embedding`,
`auto_edge`, `temporal_edge`, `extractor`). The default `state=current` list no longer
returns the predecessor; `state=superseded` does. Of two concurrent
supersedes of one memory, one commits and the other gets
`409 memory.already_superseded`. A replay with the same `Idempotency-Key`
returns the committed result. Requires the ENCODE and FORGET permissions.

**Forget and restore.** `DELETE /v1/memories` forgets softly by default and
returns `restore_until`, the Unix-nanosecond deadline before which the memory
can be restored. A hard forget returns `restore_until: null` and cannot be
undone. The window is Brain's `[memory] forget_grace`, 604800 seconds (seven
days) unless configured
([brain-db spec](../brain-db/spec/15_background_workers/03_substrate_sweepers.md)).
`POST /v1/memories/{id}/restore` takes no body. Before the deadline it returns
`outcome: "restored"`, and the memory is current again; on a memory that is
already current it returns `already_active` and changes nothing. At or after
the deadline it is `409 memory.restore_window_closed`, whether or not the rows
have been reclaimed, and a hard-forgotten memory is `409 memory.hard_forgotten`.
Requires the FORGET permission.

**Reextract.** `POST /v1/memories/{id}/reextract` takes no body and retries
extraction for one memory. It returns `queued` with the `write_lsn` of the
queued retry (an existing one when a retry is already queued) or
`already_extracted` with the memory's write LSN, a decimal string. Follow the
retry on the [change feed](#change-feed). A forgotten memory is
`409 memory.forgotten`. Requires the ENCODE permission.

A replay of restore or reextract with the same `Idempotency-Key` returns the
first answer, including `already_active`, `already_extracted` and an already
queued `queued`, and changes nothing. The same key with a different request is
`409 resource.conflict`.

| Route | Route-specific status and code |
| ----- | ------------------------------ |
| Supersede | `400 request.malformed` for an invalid memory ID or a body that is not JSON. `422 validation.failed` for a missing `text`, an unknown field, or any invalid `session`. `400 request.invalid` for an invalid `client_request_id`. `409 memory.already_superseded`, `409 memory.forgotten` |
| Restore | `400 request.malformed` for an invalid memory ID. `409 memory.hard_forgotten`, `409 memory.restore_window_closed` |
| Reextract | `400 request.malformed` for an invalid memory ID. `409 memory.forgotten` |
| Encode | `400 request.invalid` for `client_request_id` |

### Feedback and speakers

`POST /v1/memories/feedback` records what the caller did with memories a
recall returned: `used`, `not_used` or `wrong`. A verdict feeds Brain's
ranking; it changes no memory and no claim. `wrong` answers with
`wrong_claims`, the statement UUIDs the memory evidences, for the caller to
supersede or retract. `recorded` counts the verdicts applied; `unknown` names,
as decimal ids, the memories the space does not hold, whose verdicts were not
recorded. An empty list, more than 64 items or a memory named twice is
`400 request.invalid` naming `items`; a malformed `memory_id` or
`statement_id` is `400 request.invalid` naming `items[i].memory_id` or
`items[i].statement_id`; an unknown `verdict` or field is
`422 validation.failed`. A delegated call needs `X-Brain-Subject`, as the
memory writes do. Requires the ENCODE permission. A replay with the same
`Idempotency-Key` counts once and answers the first `recorded_at_unix_nanos`.

`GET /v1/memories/speakers` pages through the speaker names the space's live
memories carry. Each `name` is exactly what `GET /v1/memories?speaker=`
accepts. The order is stable and carries no meaning; a page can hold fewer
than `limit` names and still carry `next_cursor`. `next_cursor` is absent on
the last page. A `limit` outside 1–100 or a cursor that is not hex is
`400 request.invalid`. Requires the same permission as `GET /v1/memories`.

Each lifecycle problem also carries `lifecycle_reason` (`already_superseded`,
`forgotten`, `hard_forgotten` or `restore_window_closed`) and the native
`engine_code`. A lifecycle conflict carries no `Retry-After`: retrying
unchanged gets the same answer. A `409` without `lifecycle_reason` keeps its
generic code, such as `resource.conflict` for an idempotency conflict, and a
missing memory stays `404` and an unavailable engine `503` even when Brain names
a lifecycle reason.

### Typed graph

The entity/relation/statement layer Brain builds from your memories. Entity,
relation and statement ids are **UUID strings**.

| Method | Path                             | Body / query                                                                 | Returns |
| ------ | -------------------------------- | ---------------------------------------------------------------------------- | ------- |
| `POST` | `/v1/entities`                   | `{ entity_type_id, canonical_name, aliases? }`                               | `{ entity_id }` — in a created space, the id of an existing entity when one already has that name. `X-Brain-Subject` is optional: without it the entity is owned by the tenant (`mention_count` 0). `aliases` holds at most 8 names, each non-blank and at most 256 bytes, deduplicated after normalising; a breach is `400` `request.invalid` with a problem detail naming `aliases` |
| `GET`  | `/v1/entities`                   | `type_id?` (omitted or `0` = every type), `kind?` (an open kind; omitted = every kind), `prefix?`, `mention_count_min?`, `include_tombstoned?`, `include_merged?`, `limit?` (≤1000, default 100), `cursor?` | `{ entities: [...], count, next_cursor? }` — keyset-paged in ascending `(entity_type_id, entity_id)` order; `next_cursor` is an opaque hex token bound to the caller's space, omitted when the listing is exhausted |
| `POST` | `/v1/entities/resolve`           | `{ candidate_name, resolution_context?, type_hint?, allow_create? }`         | `{ outcome (resolved\|created\|ambiguous\|not_found), tier, confidence, entity_id, candidate_ids }` — `allow_create` is refused in a created space ¹ |
| `GET`  | `/v1/entities/{id}`              | —                                                                            | `{ entity_id, entity_type_id, kind, canonical_name, aliases, mention_count, created_at_unix_nanos, … }` — `entity_type_id` is the declared type `GET /v1/entity-types` lists, `null` for an entity of open type; `kind` is the open, coarse kind (`person`, `organization`, `place`, `thing` or a user detection label) of the labelled evidence that created the entity, `null` without one; `canonical_name`, `created_at_unix_nanos` and `updated_at_unix_nanos` are `null` when every subject who named the entity has been erased: the row, its type and its edges survive, the readable spelling does not |
| `POST` | `/v1/entities/{id}/traverse`     | `{ direction? (outgoing\|incoming\|both), relation_types?, labels?, max_depth? (≤5, default 3), max_nodes? (≤1000 entities reached, default 100), as_of_unix_nanos? \| valid_from_unix_nanos?, valid_to_unix_nanos?, include_superseded?, include_qualified? }` | `{ paths: [{ steps: [...] }], nodes: [{ entity_id, name, kind }], total_paths, truncated }` — steps are in walk order (`from` left, `to` reached) with `direction` `forward`\|`reverse` against the stored edge, and carry the relation's identity and evidence; a directed relation is walked only `forward` on an outgoing walk and only `reverse` on an incoming one, a symmetric one either way; without `include_qualified` (default `false`) the walk follows `positive` relations of `actual` modality and `positive` `intended` or `scheduled` ones whose `valid_from` has come by `as_of_unix_nanos`, else by the time of the read; with it, every relation whatever its polarity and modality, each step reporting its `polarity`, `modality` and `recurrence`; `truncated` is true when `max_nodes` or an expansion cap cut the walk, and `total_paths` is then a lower bound |
| `GET`  | `/v1/entities/{id}/relations`    | `direction?` (`from`\|`to`), `type?`, `label?`, `as_of_unix_nanos?` \| `valid_from_unix_nanos?`, `valid_to_unix_nanos?`, `include_superseded?`, `include_tombstoned?`, `limit?` | `{ relations: [...], count }` — `label` matches an open label's wording (case and punctuation aside); the validity parameters keep edges valid at an instant or overlapping `[valid_from, valid_to)` |
| `GET`  | `/v1/relations/{id}`             | `follow_supersession?` (default `true`)                                      | the relation, or the head of its supersession chain |
| `GET`  | `/v1/statements`                 | `subject?`, `predicate?`, `kind?`, `min_confidence?`, `only_current?` (default `true`), `include_tombstoned?`, `limit?` | `{ statements: [...], count }` |
| `GET`  | `/v1/statements/{id}`            | `follow_supersession?` (default `true`)                                      | the statement, or the head of its supersession chain, with `evidence` as an array of decimal memory ID strings and `polarity` `positive`\|`negative` |
| `PUT`  | `/v1/entities/{id}`              | `{ canonical_name, aliases?, attributes? }`                                  | the updated entity — a **wholesale** replace: an omitted `aliases` clears them |
| `POST` | `/v1/entities/{id}/rename`       | `{ new_canonical_name }`                                     | the updated entity — retains the replaced canonical spelling as an alias |
| `POST` | `/v1/entities/{id}/merge`        | `{ merged, confidence?, reason? }`                                           | `{ audit_id, grace_period_seconds }` — folds `merged` into `{id}`; not symmetric |
| `POST` | `/v1/entities/{id}/unmerge`      | —                                                                            | `{ restored_entity_id }` — pass the **absorbed** id, not the survivor's |
| `DELETE` | `/v1/entities/{id}`            | `reason?`                                                                    | `{ tombstoned_at_unix_nanos }` |
| `POST` | `/v1/statements`                 | `{ kind, subject, predicate, object, confidence?, event_at_unix_nanos?, valid_from_unix_nanos?, valid_to_unix_nanos?, extractor_id?, schema_version?, session_id?, evidence? }` | `{ statement_id, auto_superseded, chain_root }` — `session_id` is a canonical decimal string. An `evidence` memory id that is not active in the space is `400` `request.invalid` on field `evidence`, not `404` |
| `POST` | `/v1/statements/{id}/supersede`  | `{ statement }`                                                              | `{ new_statement_id, chain_root, version }` — keeps both and the link between them |
| `POST` | `/v1/statements/{id}/retract`    | `reason?`, `message?`                                                        | `{ retracted_at_unix_nanos, will_zero_at_unix_nanos }` — the **content** does not survive |
| `DELETE` | `/v1/statements/{id}`          | `reason?`, `message?`                                                        | `{ tombstoned_at_unix_nanos }` — soft; the row survives for audit |
| `GET`  | `/v1/statements/{id}/history`    | `limit?`, `cursor?`                                                          | `{ items, chain_root, total_versions, next_cursor }` — the supersession chain, oldest first |
| `POST` | `/v1/relations`                  | `{ relation_type, definition?, from_entity, to_entity, confidence?, valid_from_unix_nanos?, valid_to_unix_nanos?, extractor_id?, session_id?, evidence?, properties? }` | `{ relation_id }` — `session_id` is a canonical decimal string. In a created space, `evidence` must name 1–8 active memories and `properties` must be empty. An evidence id that is not an active memory of the space is `400` `request.invalid` (`engine_code` `invalid_argument`, problem detail `evidence memory not found: memory N is not active in this space`), not `404` |
| `POST` | `/v1/relations/{id}/supersede`   | `{ relation }`                                                               | `{ new_relation_id, version }` — `properties` is replaced, not merged; in a created space it must be empty |
| `DELETE` | `/v1/relations/{id}`           | `reason?`                                                                    | `{ tombstoned_at_unix_nanos }` — traversals stop crossing it |
| `GET`  | `/v1/graph`                      | `limit?` (≤500 rows, default 200), `cursor?`, `include_statements?`, `include_memories?`, `include_memory_edges?`, `include_tombstoned?`, `as_of_unix_nanos?` \| `valid_from_unix_nanos?`, `valid_to_unix_nanos?` | `{ nodes, edges, next_cursor? }` — a paged node/edge export: at most `limit` rows per page and no row on two pages. Entity nodes carry `entity_kind` and `type_qname` (null for open types); `relation` edges carry the relation identity; every fact is its own `fact` edge labelled with its readable predicate and carrying `statement { statement_id, predicate, state, polarity }`; contested claims are included with their state; a fact whose object is its own subject is a statement node, never a self-loop |

`GET /v1/entities`, `GET /v1/entities/{id}/relations`, `POST /v1/entities/{id}/traverse`
and `GET /v1/graph` refuse a query parameter or body field they do not take with
`422` `validation.failed`, rather than answering as though it had filtered. A
validity filter is either `as_of_unix_nanos` or a `valid_from_unix_nanos` /
`valid_to_unix_nanos` window; both together, or a window whose start is not before
its end, is `400`.

Statement detail, list and history rows carry `event_at_unix_nanos`,
`valid_from_unix_nanos` and `valid_to_unix_nanos`, each `null` when the claim
states no such instant or bound, and `assertion_times`, the time each
supporting assertion states, shaped as a recall claim's `assertion_times`
(empty when no assertion projected the claim). Memory inspect `statements` and
`relations` items carry `valid_from` and `valid_to` (each nullable) and
`assertion_times` the same way.

Statement detail, list and history rows carry `event_time`: when an event
happened as its source states it, in its single ISO 8601 / EDTF form
(`"T10:05"`, `"T10:05/T10:19"`, `"2026-12-21"`), whether or not it names an
instant; `null` for a claim that is no event or states no time. A literal
object is `{ "kind": "value", "value": { "type", "value" } }`, where `type` is
`text`, `integer`, `float`, `bool`, `unix_nanos`, `blob` or `time`; a `time`
value is a stated time in the same form (`{ "type": "time", "value": "T09:30" }`),
or for a repeating time its RFC 5545 rule, never one of its occurrences
(`{ "type": "time", "value": "FREQ=MONTHLY;BYDAY=1MO" }`).
A recall `claims` row with a literal object carries the same typed value as
`object_value`, so a caller compares values by type, never by `object_label`.

For relation writes, `relation_type` can name an active schema declaration or
supply the wording of an open relation. When that wording has no matching
declaration, Brain requires its `definition` and records it as
`brain:related_to`. A labelled edge is directed: it keeps the endpoint order its
label reads, and the same label in the other direction is a separate relation.
An explicit `brain:related_to` without a definition is a symmetric association.

Relation detail, both list directions, traversal steps and graph-export
`relation` edges name a relation by one identity: `relation_id`,
`relation_type`, `open_label`, `symmetric` and `evidence`. `open_label` is
`null` on a declared relation type, else `{ text, definition, role,
source_role, predicate_id }`: `role` is `{ slot, name? }`, the part the target
plays in the fact that projected the relation, `source_role` the part the
source plays in it, and `predicate_id` the canonical predicate it states; all
three are `null` on a directly written edge. Projected edges between the
same endpoints stating the same predicate in the same role are one relation,
whatever words stated them. A `symmetric` relation (a `participant` role, or an
unlabelled association) is listed from both endpoints and traversed either way;
a directed one is listed from `from_entity` and arrives at `to_entity`.
`evidence` is `{ count, sources, assertion_times }`: `count` distinct memories
stand behind the relation, `sources` lists the first 32 of them in evidence
order, each `{ memory_id, assertion_id }` with the decimal memory ID and the
assertion that projected the relation, `null` for a directly written one, and
`assertion_times` lists the time each projecting assertion states, shaped as
a recall claim's `assertion_times` (empty for a directly written relation).

Every relation row has one shape: the identity, `polarity`, `modality`,
`recurrence`, `from_entity`, `from_name`, `from_kind`, `to_entity`, `to_name`,
`to_kind` and `record` — `confidence`,
`valid_from_unix_nanos`, `valid_to_unix_nanos`, `properties`, `version`,
`superseded_by`, `supersedes`, `chain_root`, `extractor_id`,
`extracted_at_unix_nanos`, `tombstoned_at_unix_nanos` and `tombstoned`. A
projected relation's validity is its statement's: a state holds over its
resolved time, a stated property value from when it was stated until replaced.
`from_name`/`to_name` are each endpoint's canonical name and
`from_kind`/`to_kind` its open kind, read by Brain with the row (`null` when
unknown). A statement row likewise carries `subject_name`, `subject_kind`,
`object_name` and `object_kind` (`null` for a non-entity subject or object).
Every statement route refuses a query parameter it does not take with `422`.
`slot` is one of `object`, `recipient`, `participant`, `origin`,
`destination`, `location` and `qualifier`; a role's name is a qualifier's
label (always present for `qualifier`) or the bound schema role.

`POST /v1/entities/resolve` reports `tier` `fuzzy` with confidence 0.9 when the
candidate is a short form of exactly one entity's name or alias that keeps a
word written as a name — its words a strict subset, such as `Acme` for
`Acme Corp`, `T-12` for `Sensor T-12` or `Chen` for `Maria Chen`. A short form
of several entities, or one made only of common words (lowercase, no digit:
`warehouse` for `warehouse B`), is `ambiguous` with up to 8 `candidate_ids`,
which may be one, and a null `entity_id`: `ambiguous` means the candidate names
no one entity on its own. When nothing names the candidate as written, its
leading words that at least half of the space's memories use are set aside
(`the patient` → `patient`): an exact name or alias of the rest resolves at
`fuzzy` with confidence 0.9, a looser match is `ambiguous`.

`include_memory_edges` requires `include_memories`; asking for it alone returns
`400` rather than a relayed wire error, because the edges' endpoints wouldn't be
in the page.

¹ **In a space created with `POST /v1/spaces`**, entities are created by
extraction, `POST /v1/entities` and `POST /v1/relations`. `POST /v1/entities/resolve`
with `allow_create` is refused with `400` `request.invalid`, `engine_code`
`exact_space_unsupported` and a message containing
`ENTITY_RESOLVE is not supported on an exact space`. Entity update, rename, merge,
unmerge and delete, relation supersede and delete, and statement supersede, retract
and delete commit in the space; retract, as everywhere, needs the `RESOLVE`
capability. In that space, `POST /v1/entities` returns the id of
the existing entity when one already has the same name, so creating the same name
twice yields one entity.

Predicates and relation types are always `namespace:name` — `acme:prefers`,
never `prefers`. A bare name is rejected. Supersede rather than delete when
something changed: `DELETE` keeps the row for audit but loses the history of
having believed it, and `retract` destroys the content outright.

### Schema

| Method | Path                  | Body / query                                  | Returns |
| ------ | --------------------- | --------------------------------------------- | ------- |
| `GET`  | `/v1/schema`          | `namespace?`, `version?` (`0`/omitted = active) | `{ namespace, schema_version, schema_document, uploaded_at_unix_nanos }` |
| `POST` | `/v1/schema`          | `{ schema_document, dry_run? }` | `{ namespace, schema_version, validation_errors }` |
| `POST` | `/v1/schema/validate` | `{ schema_document, scope? }`                          | `{ namespace, would_be_version, validation_errors }` — never touches storage |
| `PUT`  | `/v1/schema`          | `{ schema_document, force_drop_existing }`     | `{ namespace, schema_version, dropped_count, validation_errors }` |
| `GET`  | `/v1/schemas`         | `limit?`, `cursor?`                            | `{ namespace, items, total, next_cursor }` — the version history, as opposed to `/v1/schema`'s one active document |
| `DELETE` | `/v1/schema/{kind}/{name}` | `force?`                                  | `{ namespace, schema_version, target_kind, target_name, dropped, live_rows, validation_errors }` |
| `GET`  | `/v1/entity-types`    | `limit?` (1–1000, default 50), `cursor?`       | `{ data, meta: { next_cursor? } }` — one cursor page of the entity types this caller can use, ascending by qname, each with the `entity_type_id` that `POST /v1/entities` takes in its body and `GET /v1/entities` takes as the `type_id` query parameter, its `<namespace>:<Name>` qname, and whether a schema declared it or extraction coined it. |
| `GET`  | `/v1/extractors`      | `limit?` (1–1000, default 50), `cursor?`       | `{ data, meta: { next_cursor? } }` — one cursor page of what reads a new memory and what it may produce, ascending by `<namespace>:<name>` |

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
| `POST` | `/v1/sessions` | `{ session_id, title? }` | `{ space_id, brain_space_id, session_id, created, created_at_unix_nanos, last_active_unix_nanos, memory_count }` — `session_id` is a canonical decimal string in both directions. Creation is idempotent on the ID you choose; `title` is capped at **256 bytes** (bytes, not characters — a multi-byte label reaches the cap sooner) and a longer one is refused, not truncated |
| `GET` | `/v1/sessions` | `limit?` (1–1000, default 50), `cursor?` | `{ data, meta: { space_id, next_cursor? } }` — one cursor page, most recently active first; each `session_id` is a canonical decimal string |
| `GET` | `/v1/sessions/{id}` | Canonical unsigned 64-bit decimal session ID | `{ session_id, title?, memory_count, created_at, last_active }` — `session_id` is a decimal string. `memory_count` and the Unix-nanosecond timestamps are JSON numbers |
| `DELETE` | `/v1/sessions/{id}` | `{ hard? }` | `{ space_id, brain_space_id, session_id, existed, memories_forgotten }` — the path ID and returned `session_id` use canonical decimal strings. Removes the session after forgetting its memories, softly by default or immediately with `hard` |
| `POST` | `/v1/spaces` | — | `{ space, created, created_at_unix_nanos, last_active_unix_nanos, memory_count, session_count }` — idempotent; also creates the caller's namespace when it does not exist yet |
| `GET` | `/v1/spaces` | `limit?` (1–1000, default 50), `cursor?` | `{ data, meta: { next_cursor?, cross_shard_complete } }` — one cursor page; `cross_shard_complete` is false when a shard did not answer |
| `GET` | `/v1/spaces/{space}/state` | — | `{ counts, by_kind, stored_bytes, stats_epoch }` — space census and logical storage sizes |
| `GET` | `/v1/spaces/{space}/status` | — | `{ accepted_write_lsn, settled_through_lsn, settled, quiescent, embedding_pending, extraction_pending, entity_resolution_pending, statement_indexing_pending, lexical_publication_pending, statement_vectors_queued, statement_vectors_in_flight, links_pending, auto_edges_pending, temporal_edges_pending, consolidation_pending, failed_writes, open_references, ambiguous_references, unkeyed_references, refused_facts, first_failure, latest_failure, schema_rederivation, processing_lag, processing_lag_budget }` — write settlement and pipeline counters, plus the active schema generation's `schema_rederivation` progress. `quiescent` is true when every write is settled and no derivation stage has work queued or in flight, consolidation and schema re-derivation included; only work started by a later write or schema change makes it false again. `links_pending` counts memories queued for their similarity and temporal links; `consolidation_pending` counts memories queued for consolidation, including those a running pass holds until it commits. `open_references` counts open entities waiting under the identity keys their referring roles carried (each resolves whenever identity arrives for one of its keys), `ambiguous_references` counts open references with a review proposal pending against the confirmed entities holding their key, `unkeyed_references` counts referring roles kept as their words because they carry no key any identity could resolve (they never become entities and close only when the memory is republished without them or forgotten), and `refused_facts` counts facts refused when they were composed, such as a malformed extraction or a fact admission drops as a `self_relation`; none of the four holds back `settled` or `quiescent`, and refused facts are not failed writes. `processing_lag` counts memories queued for embedding and extraction; `processing_lag_budget` is the lag the space may reach before new writes wait for it to drain. LSNs and `schema_rederivation` counters are decimal strings; pipeline counters are JSON numbers |
| `DELETE` | `/v1/spaces` | — | `{ space, existed, memories_forgotten }` — **erases the caller's own space** — there is no id to pass |

`GET /v1/sessions`, `GET /v1/spaces`, `GET /v1/entity-types` and
`GET /v1/extractors` page by cursor: send a page's `meta.next_cursor` back as
`cursor` for the next one. A page may hold fewer than `limit` rows, even none,
and still carry `next_cursor`; the list ends when `next_cursor` is absent. A
`limit` outside 1–1000, a non-integer `limit`, or a `cursor` that is empty or
not hex is `400 request.invalid` naming the parameter; an unknown query
parameter is `422 validation.failed`.

The census wraps each of `counts`, `by_kind` and `stored_bytes` in
`{ state: "exact", value }` or `{ state: "unknown", reason }`. The unknown
reason is `rebuilding` or `unavailable`. `counts` covers `memories`, `entities`,
`relations`, `sessions`, `statements` and `forgotten` (soft-forgotten memories
still within the restore window). `by_kind` covers `episodic`, `semantic` and
`consolidated`. Each cardinality inside an exact wrapper has
`{ exactness: "exact", value }` with a JSON number or `{ exactness: "unindexed" }`.
The exact `stored_bytes` value contains numeric `records`, `vectors`, `lexical`
and `graph` sizes.

Space status returns counts as JSON numbers and `settled` as a boolean.
`accepted_write_lsn`, `settled_through_lsn` and each failure's `write_lsn` are
decimal strings. `first_failure` and `latest_failure` are null or
`{ write_lsn, member, stage, cause, at_unix_nanos, memory_id }`. `member` is
numeric. Stage and cause names use snake_case, such as `embedding`,
`statement_indexing` and `retry_exhausted`. `at_unix_nanos` is the failure time as a JSON number
in nanoseconds since the Unix epoch. `memory_id` is a decimal string. Each
field is explicitly null when its value is unavailable.

`settled` is true when no write has outstanding work, even when
`failed_writes` is above zero, and only queued or running work holds
`settled_through_lsn` back. A terminal failure is settled with its failure: it
stays reported in `failed_writes`, `first_failure` and `latest_failure` and is
not retried unless the memory is repaired.

#### Scope and errors for memory, session and space reads

The memory list, inspect, similar, history, related, single-session read,
census and status operate on the credential's resolved `(namespace, space)`. For census and
status, `{space}` must match the caller's `space_id` or its `space` slug as
reported by `/v1/whoami`. Each read returns `200` on success and uses
`application/problem+json` for API errors.

On success, inspect, census and status add a top-level `receipt` object and,
when tracing is enabled, a hex `trace_id`. Memory list, history, similar,
related and single-session reads return bare JSON bodies.

| Read | Route-specific status and code |
| ---- | ------------------------------ |
| Memory list | `400 request.invalid` for invalid filters, limits or cursors. `400 request.malformed` for a query that cannot be decoded |
| Inspect | `400 request.malformed` for an invalid memory ID or a query that cannot be decoded. `400 request.invalid` for a refused `section_limit`, `include` or `as_of`. `404 resource.not_found` for a missing memory |
| Similar | `400 request.invalid` for an invalid decimal memory ID, limit or score outside the accepted range. `400 request.malformed` for a query that cannot be decoded. `404 resource.not_found` for a missing seed memory |
| History | `400 request.invalid` for an invalid decimal memory ID, limit or cursor. `400 request.malformed` for a query that cannot be decoded or an unknown query parameter. `404 resource.not_found` for a missing memory |
| Related | `400 request.invalid` for an invalid decimal memory ID, limit, cursor or unknown `group`, and for a `cursor` without `group`. `400 request.malformed` for a query that cannot be decoded or an unknown query parameter. `404 resource.not_found` for a missing memory |
| Single session | `400 request.invalid` for an invalid session ID. `404 resource.not_found` for a missing session |
| Census and status | `404 resource.not_found` when `{space}` does not name the caller's space |

Shared problems include `400 scope.space_required` when scope is missing,
`401 auth.missing_key` or `401 auth.invalid_key`, `403 auth.forbidden`,
`429 rate_limited` and `503 engine.unavailable`.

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
| `GET` | `/v1/subscribe` | `sessions?`, `kinds?`, `memories?`, `include_history?` (default `false`), `from_cursor?`, `max_inflight?` (default 256) | **Server-Sent Events**: an opening `receipt` event, then change events, then a `closed` event — see [Change feed](#change-feed) |

`POST /v1/memories/vector` bypasses the edge's own embedding step, so the
vector's dimension must match what `/v1/capabilities` reports as `vector_dim`;
a mismatch is a `400`.

#### Change feed

`GET /v1/subscribe` streams the caller's own space only. `sessions`, `kinds`
and `memories` are comma-separated lists of canonical decimal session IDs,
memory kind names and decimal memory IDs. An empty list means no filter.
`include_history=true`
replays history before following the live feed.

A journal cursor is `<generation UUID>:<position>`. `from_cursor` starts the
feed after that cursor. On reconnect, the `Last-Event-ID` header takes
precedence over a `from_cursor` still in the URL. A malformed cursor in either
place is `400 request.invalid` naming `Last-Event-ID` or `from_cursor`. A
malformed filter list is `400 request.malformed`.

| SSE event | Frame `id` | `data` |
| --------- | ---------- | ------ |
| `receipt` | — | `{ receipt }` — first frame of every feed |
| `lifecycle` | journal cursor | `{ memory_id?, position, write_lsn, member, attempt, state }` |
| `superseded` | journal cursor | `{ memory_id, superseded_by }` |
| `forgotten` | journal cursor | `{ memory_id, mode }` — mode `soft` or `hard` |
| `restored` | journal cursor | `{ memory_id }` |
| `lagged` | journal cursor | `{ first_missed, last_missed }` — journal positions the reader missed |
| `live_lagged` | journal cursor already reached | `{ missed }` — live business events the reader lost by falling behind the live feed; the journal lost nothing and the live feed has no replay, so refetch the affected state |
| `closed` | — | `{ final_cursor, reason }` — the last forwarded journal cursor (or `null`) and `unsubscribed`, `ended` or `error` |
| unnamed (`message`) | — | `{ event_type, memory_id?, session_id, text, kind, salience, timestamp_unix_nanos, lsn, graph?, edge? }` — a change event |

An event carrying an engine value outside the feed's contract (a statement
kind, edge kind, edge end kind or edge origin the engine does not define) is
an engine fault: it is not forwarded, and the feed ends with `closed` reason
`error`, as when an event cannot be decoded. The value is never sent.

Memory IDs, `session_id`, `lsn`, `position`, `write_lsn`, `attempt`,
`first_missed`, `last_missed`, `missed` and `superseded_by` are decimal strings. `member` is a JSON number. A lifecycle
`state` is tagged by `state`: `accepted`, `repair_started`, `settled`,
`history_changed` (with numeric `ordinal`), `failed` (with `stage` and `cause`:
a stage failed and independent stages may still drain), `halted` (with `stage`
and `cause`: the attempt ended with nothing outstanding and that failure
recorded, sent once; only an operator repair continues the write),
or `queued`, `started`, `retrying`, `skipped`, `completed` (adding numeric
`count`) and `replaced` (adding `replacement`), each carrying an `obligation`
`{ stage, item, token }` with a UUID `item` and decimal `token`. Stage and cause
names are snake_case, such as `statement_indexing` and `retry_exhausted`.

A write's attempt ends with exactly one `settled` or `halted` event; a
`failed` event alone does not end it. A client waiting for a write matches
lifecycle events by `write_lsn`, the `lsn` the write returned. The feed
carries no per-stage completion events.

A comment frame is sent every 15 seconds on a quiet feed. Closing the HTTP
connection ends the native subscription.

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
(32 lowercase hex characters). On `GET /v1/subscribe`, the receipt is the
first SSE event. Send `traceparent`
to propagate tracing and `Idempotency-Key` to identify a repeat of the same
operation within a space.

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
| `503` | `engine.unavailable` | With `engine_code` `overloaded` on a write: the space's processing lag stayed above its budget past the write's deadline. Retry after `Retry-After` |
| `502` | `engine.operator_intervention` | The space's storage failed its repair check (`engine_code` `unrecoverable_internal`). Every call in it, the first included, is refused until an operator restarts its shard. No `Retry-After`; do not retry |
| `502` | `engine.operator_intervention` | The embedding endpoint answers in another vector space than the deployment's vectors (`engine_code` `vector_space_mismatch`), so a semantic read is refused until an operator points the deployment back at its endpoint and restarts it. No `Retry-After`; do not retry |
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
forget, list, inspect, supersede, restore, reextract), reasoning (plan, reason), the memory graph, the typed
graph (entities, relations, statements, export), and schema. That is the surface
most integrations need, and it's reachable with nothing but curl. The
`SUBSCRIBE` change feed is available as SSE at `GET /v1/subscribe`.

**What it deliberately does not expose:**

- **Explicit unsubscribe and schema version listing** — `UNSUBSCRIBE` has no
  HTTP route. Close the SSE connection to end the subscription. Schema version
  listing also has no HTTP route.
- **Transactions** — `TXN_BEGIN` / `TXN_COMMIT` / `TXN_ABORT` are scoped to a
  connection, and HTTP requests don't own one. Handing out a transaction id over
  a pooled connection would be a correctness lie, not a convenience.

For those, and for anything latency-sensitive, use the native `brain-db-sdk`
client — either against `brain` directly, or through this edge's opt-in
[wire proxy](#configuration-env), which gives you the full protocol while still
passing through the edge's rate limiting.
