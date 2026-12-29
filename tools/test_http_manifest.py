import json
from pathlib import Path
import unittest
from unittest.mock import Mock

from http_manifest import (
    collect,
    load_borrowed,
    parse_declarations,
    parse_handlers,
    resolve_declarations,
)


SOURCE = Path(__file__).resolve().parents[1] / "src"


def named(records):
    return {record["name"]: record for record in records}


class DeclarationFixtures(unittest.TestCase):
    def test_balanced_members_preserve_tags_adapters_and_nested_tuple_types(self):
        dtos, enums, aliases, errors = parse_declarations('''
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
)]
pub enum Frame {
    #[serde(rename = "snapshot")]
    Full {
        #[serde(
            serialize_with = "serialize_nanos",
            deserialize_with = "deserialize_nanos",
        )]
        timestamp: i128,
        values: Vec<(u16, Option<String>)>,
    },
    Empty,
}
#[derive(Serialize)]
#[serde(transparent)]
struct Content(Frame);
#[derive(Serialize)]
pub struct Output {
    private_field: Option<Content>,
    #[serde(skip)]
    cache: Ignored,
}
''')
        self.assertEqual(errors, [])
        resolve_declarations(dtos, enums, aliases, {}, {}, [], errors)
        self.assertEqual(errors, [])
        frame = enums["Frame"]
        self.assertEqual(frame["serde"], {"tag": "kind", "rename_all": "snake_case"})
        self.assertEqual([variant["name"] for variant in frame["variants"]], ["Full", "Empty"])
        full = frame["variants"][0]
        self.assertEqual(full["serde"], {"rename": "snapshot"})
        self.assertEqual(named(full["fields"])["timestamp"]["shape"], "string")
        self.assertEqual(named(full["fields"])["values"]["shape"], "list(tuple(int, opt(string)))")
        self.assertEqual(dtos["Output"]["fields"], [
            {"name": "private_field", "shape": "opt(Frame)", "serde": {}},
        ])

    def test_malformed_attribute_and_unsupported_type_are_diagnostic(self):
        _, _, _, errors = parse_declarations('''
#[derive(Serialize)]
pub enum Broken {
    Row {
        #[serde(default =)]
        id: String,
    },
}
#[derive(Serialize)]
pub struct Unsupported {
    count: [u32; 4],
}
''')
        self.assertEqual(errors, [
            "enum Broken: Serde attribute: unsupported option `default =`",
            "struct Unsupported: unsupported Rust wire type `[u32; 4]`",
        ])

    def test_unknown_references_in_enum_payload_and_borrowed_members_are_diagnostic(self):
        dtos, enums, aliases, errors = parse_declarations('''
#[derive(Serialize)]
pub enum Output {
    Item(Borrowed),
    Pair(u16, UnknownSlot),
}
''')
        borrowed = {"Borrowed": {"fields": [
            {"name": "rows", "shape": "list(tuple(int, UnknownRow))", "serde": {}},
        ]}}
        resolve_declarations(dtos, enums, aliases, borrowed, {}, [], errors)
        self.assertEqual(errors, [
            "Borrowed.rows: references `UnknownRow`, which has no definition in this manifest",
            "Output::Pair: references `UnknownSlot`, which has no definition in this manifest",
        ])

    def test_inconsistent_borrowed_inputs_are_refused(self):
        source = {"revision": "a" * 40, "sha256": "b" * 64, "path": "rust/src/wire/types.rs"}
        fixture = Mock(spec=Path)
        fixture.read_text.return_value = json.dumps({
            "source": source,
            "dtos": {"Borrowed": {"fields": [{"name": "id"}]}},
            "enums": {},
        })
        with self.assertRaisesRegex(ValueError, r"missing wire shape for `Borrowed\.id`"):
            load_borrowed(fixture)
        fixture.read_text.return_value = '{"dtos": {}, "dtos": {}}'
        with self.assertRaisesRegex(ValueError, "duplicate JSON key `dtos`"):
            load_borrowed(fixture)

        dtos = {"Borrowed": {"fields": []}}
        errors = []
        resolve_declarations(dtos, {}, {}, {"Borrowed": {"fields": []}}, {}, [], errors)
        self.assertEqual(errors, ["borrowed declaration `Borrowed` conflicts with a local declaration"])


class HandlerRequestFixtures(unittest.TestCase):
    HANDLERS = '''
pub async fn required(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<RequiredBody>,
) -> Result<Json<Out>, ApiError> {
    todo!()
}
pub async fn optional(
    State(state): State<EdgeState>,
    body: Option<Json<OptionalBody>>,
) -> Result<ReceiptJson<Out>, ApiError> {
    todo!()
}
pub async fn bodiless(
    State(state): State<EdgeState>,
    path: Result<Path<String>, PathRejection>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> Result<Json<Out>, ApiError> {
    todo!()
}
pub async fn refused(
    headers: HeaderMap,
    _: NoBody<EraseOwnSpace>,
) -> Result<(StatusCode, Json<Out>), ApiError> {
    todo!()
}
pub async fn unknown(
    State(state): State<EdgeState>,
    body: Bytes,
) -> Result<Json<Out>, ApiError> {
    todo!()
}
'''

    def test_each_body_extractor_records_its_body_and_whether_it_is_required(self):
        handlers, errors = parse_handlers(self.HANDLERS, "fixture")
        requests = {
            name.removeprefix("fixture::"): (entry["request_body"], entry["request_body_mode"], entry["query"])
            for name, entry in handlers.items()
        }
        self.assertEqual(requests, {
            "required": ("RequiredBody", "required", None),
            "optional": ("OptionalBody", "optional", None),
            "bodiless": (None, "ignored", "ListQuery"),
            "refused": (None, "refused", None),
        })
        self.assertEqual(errors, ["handler fixture::unknown: unrecognised extractor `Bytes`"])

    def test_the_optional_api_json_extractor_records_an_optional_body(self):
        handlers, errors = parse_handlers('''
pub async fn provision(
    State(state): State<EdgeState>,
    headers: HeaderMap,
    OptionalApiJson(body): OptionalApiJson<ProvisionBody>,
) -> Result<(StatusCode, ReceiptJson<Out>), ApiError> {
    todo!()
}
pub async fn doubled(
    body: Option<OptionalApiJson<ProvisionBody>>,
) -> Result<Json<Out>, ApiError> {
    todo!()
}
''', "fixture")
        entry = handlers["fixture::provision"]
        self.assertEqual(
            (entry["request_body"], entry["request_body_mode"], entry["query"]),
            ("ProvisionBody", "optional", None),
        )
        self.assertEqual(errors, [
            "handler fixture::doubled: unrecognised extractor `Option<OptionalApiJson<ProvisionBody>>`",
        ])

    def test_a_handler_with_two_bodies_is_diagnostic(self):
        handlers, errors = parse_handlers('''
pub async fn twice(
    ApiJson(a): ApiJson<A>,
    b: Option<Json<B>>,
) -> Result<Json<Out>, ApiError> {
    todo!()
}
''', "fixture")
        self.assertEqual(handlers, {})
        self.assertEqual(errors, ["handler fixture::twice: more than one body extractor"])


class CurrentEdgeDeclarations(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = collect(SOURCE)
        cls.dtos = cls.manifest["dtos"]
        cls.enums = cls.manifest["enums"]

    def test_routes_and_declaration_closure(self):
        self.assertEqual(self.manifest["unparsed"], [])
        routes = {(r["method"], r["path"], r["plane"]) for r in self.manifest["routes"]}
        self.assertEqual(len(routes), 70)
        self.assertEqual(len(self.manifest["routes"]), len(routes))
        self.assertIn(("POST", "/v1/memories/vector", "data"), routes)
        self.assertIn(("GET", "/v1/llm-credential", "credential"), routes)
        self.assertIn(("GET", "/v1/llm-credential/defaults", "credential"), routes)
        self.assertIn(("POST", "/v1/memories/{id}/supersede", "data"), routes)
        self.assertIn(("GET", "/v1/memories/{id}/history", "data"), routes)
        self.assertIn(("POST", "/v1/memories/feedback", "data"), routes)
        self.assertIn(("GET", "/v1/memories/speakers", "data"), routes)
        self.assertEqual(collect(SOURCE), self.manifest)

    def test_optional_and_refused_bodies_are_recorded_as_the_handlers_accept_them(self):
        requests = {
            (r["method"], r["path"]): (r["request_body"], r["request_body_mode"])
            for r in self.manifest["routes"]
        }
        self.assertEqual(requests[("POST", "/v1/spaces")], ("CreateSpaceBody", "optional"))
        self.assertEqual(
            requests[("POST", "/v1/procedural/materialize")],
            ("MaterializeProceduralBody", "optional"),
        )
        self.assertEqual(requests[("DELETE", "/v1/spaces")], (None, "refused"))
        self.assertEqual(requests[("DELETE", "/v1/llm-credential")], (None, "refused"))
        self.assertEqual(requests[("POST", "/v1/memories")], ("EncodeBody", "required"))
        self.assertEqual(requests[("GET", "/v1/spaces")], (None, "ignored"))
        for name in ("CreateSpaceBody", "MaterializeProceduralBody"):
            self.assertIn(name, self.dtos)

    def test_response_helpers_name_their_json_dto(self):
        responses = {
            (r["method"], r["path"]): (r["response"], r.get("streaming"))
            for r in self.manifest["routes"]
        }
        # The cursor lists answer a bare `{data, meta}` page.
        pages = {
            (r["path"], r["query"], r["response"])
            for r in self.manifest["routes"]
            if r["method"] == "GET"
        }
        for page in (
            ("/v1/sessions", "ListSessionsQuery", "ListSessionsResponseDto"),
            ("/v1/spaces", "ListSpacesQuery", "ListSpacesResponseDto"),
            ("/v1/entity-types", "ListEntityTypesQuery", "ListEntityTypesResponseDto"),
            ("/v1/extractors", "ListExtractorsQuery", "ListExtractorsResponseDto"),
        ):
            self.assertIn(page, pages)
        self.assertEqual(
            responses[("POST", "/v1/memories/{id}/supersede")],
            ("MemorySupersedeResponseDto", None),
        )
        self.assertEqual(
            responses[("GET", "/v1/memories/{id}/related")],
            ("MemoryRelatedPageDto", None),
        )

    def test_a_halted_write_is_a_lifecycle_state_and_a_pipeline_detail_flag(self):
        variants = named(self.enums["LifecycleStateDto"]["variants"])
        for name in ("Failed", "Halted"):
            with self.subTest(name=name):
                self.assertEqual(
                    {field["name"]: field["shape"] for field in variants[name]["fields"]},
                    {"stage": "string", "cause": "string"},
                )
        detail = named(self.dtos["MemoryPipelineDetailWire"]["fields"])
        self.assertEqual(list(detail), ["settled", "halted", "stages"])
        self.assertEqual(detail["halted"]["shape"], "bool")

    def test_memory_writes_describe_source_and_keep_blocked_keys_out_of_inputs(self):
        source = self.dtos["SourceContextDto"]
        self.assertTrue(source["serde"]["deny_unknown_fields"])
        fields = named(source["fields"])
        self.assertEqual(set(fields), {
            "created_at", "creator", "submitter", "audience", "source", "attachments",
            "lang", "region", "segments", "source_kind", "creator_kind", "participants",
            "audience_group", "on_behalf_of", "organization",
        })
        self.assertEqual(fields["creator"]["shape"], "opt(string)")
        self.assertEqual(fields["source_kind"]["shape"], "opt(SourceKindDto)")
        self.assertEqual(fields["creator_kind"]["shape"], "opt(AgentKindDto)")
        self.assertEqual(fields["participants"]["shape"], "list(string)")
        for name in ("audience_group", "on_behalf_of", "organization"):
            self.assertEqual(fields[name]["shape"], "opt(string)")
        self.assertEqual(fields["submitter"]["shape"], "opt(string)")
        self.assertEqual(fields["lang"]["shape"], "opt(string)")
        self.assertEqual(fields["region"]["shape"], "opt(string)")
        created_at_name = fields["created_at"]["shape"].removeprefix("opt(").removesuffix(")")
        created_at = named(self.dtos[created_at_name]["fields"])
        self.assertEqual(set(created_at), {"value", "precision", "zone"})
        time_point = self.enums[created_at["value"]["shape"]]
        self.assertEqual(named(time_point["variants"])["Instant"]["payload"], "string")

        for name in ("EncodeBody", "EncodeVectorBody"):
            with self.subTest(name=name):
                dto = self.dtos[name]
                inputs = named(dto["fields"])
                self.assertEqual(inputs["source_context"]["shape"], "opt(SourceContextDto)")
                for blocked in ("_other", "ingested_at", "created_at_unix_nanos", "said_at"):
                    self.assertNotIn(blocked, inputs)
                self.assertEqual(dto["flattened"], [
                    {"flatten": True, "deserialize_with": "reject_retired_source_fields"},
                ])

    def test_recorded_memory_and_assertion_fields_have_concrete_shapes(self):
        record = named(self.dtos["StageRecordDto"]["fields"])
        self.assertEqual(record["ingested_at"]["shape"], "string")
        source_clock = named(self.dtos["SourceContextDto"]["fields"])["created_at"]
        self.assertEqual(record["created_at"]["shape"], source_clock["shape"])
        inspect = named(self.dtos["MemoryInspectDto"]["fields"])
        self.assertEqual(inspect["source_context"]["shape"], "opt(SourceContextDto)")
        self.assertEqual(inspect["assertion_inspect"]["shape"], "opt(AssertionInspectDto)")
        row = named(self.dtos["AssertionInspectRowDto"]["fields"])
        self.assertEqual(row["text"]["shape"], "string")
        time_name = row["time"]["shape"].removeprefix("opt(").removesuffix(")")
        time = named(self.dtos[time_name]["fields"])
        self.assertEqual(
            set(time),
            {
                "text",
                "span",
                "value",
                "precision",
                "zone",
                "approximate",
                "anchor",
                "explanation",
                "rule",
            },
        )
        anchor_name = time["anchor"]["shape"].removeprefix("opt(").removesuffix(")")
        anchor = named(self.dtos[anchor_name]["fields"])
        link_name = row["links"]["shape"].removeprefix("list(").removesuffix(")")
        link = named(self.dtos[link_name]["fields"])
        self.assertEqual(link["target"]["shape"], row["assertion_id"]["shape"])
        self.assertEqual(anchor["target"]["shape"], row["assertion_id"]["shape"])
        identity = named(self.dtos[row["assertion_id"]["shape"]]["fields"])
        self.assertEqual({name: field["shape"] for name, field in identity.items()}, {
            "memory_id": "string", "generation": "string", "ordinal": "int",
        })

    def test_inspect_uses_typed_pages_for_assertions_and_each_receipt_collection(self):
        view = named(self.dtos["AssertionInspectDto"]["fields"])
        self.assertEqual(set(view), {"assertions", "receipt"})
        pages = {"InspectPageDto<AssertionInspectRowDto>": "AssertionInspectRowDto"}
        self.assertEqual(view["assertions"]["shape"], next(iter(pages)))
        for stage in ("Detect", "Compose", "Admit"):
            completed = named(self.enums[f"Inspect{stage}ReceiptDto"]["variants"])["Completed"]
            for field in completed["fields"]:
                page = field["shape"]
                if stage == "Compose" and field["name"] == "opened":
                    # The opened referring roles are bounded rows with their
                    # total and are never paged.
                    self.assertEqual(page, "ReceiptRows<OpenedRoleView>")
                    continue
                self.assertTrue(page.startswith("InspectPageDto<"))
                pages[page] = page.removeprefix("InspectPageDto<").removesuffix(">")
        for page, row in pages.items():
            fields = named(self.dtos[page]["fields"])
            self.assertEqual({name: field["shape"] for name, field in fields.items()}, {
                "rows": f"list({row})", "total": "int", "next": "opt(string)",
            })
            self.assertEqual(fields["next"]["serde"], {"skip_serializing_if": "Option::is_none"})

    def test_superseding_relation_preserves_flattened_body_shape(self):
        relation = named(self.dtos["SupersedeRelationBody"]["fields"])["relation"]
        self.assertEqual(relation["shape"], "CreateRelationBody")
        self.assertEqual(relation["serde"], {"flatten": True})

    def test_borrowed_receipts_and_status_failures_have_concrete_shapes(self):
        completed = named(self.enums["DetectReceiptDto"]["variants"])["Completed"]
        findings = named(completed["fields"])["findings"]["shape"]
        self.assertEqual(findings, "ReceiptRows<DetectedSpanView>")
        rows = named(self.dtos[findings]["fields"])["rows"]
        self.assertEqual(rows["shape"], "list(DetectedSpanView)")
        self.assertEqual(named(self.dtos["DetectedSpanView"]["fields"])["span"]["shape"], "Span")
        admit = named(self.enums["AdmitReceiptDto"]["variants"])["Completed"]
        diagnostics = named(admit["fields"])["diagnostics"]["shape"]
        self.assertEqual(diagnostics, "ReceiptRows<AdmissionDiagnostic>")
        self.assertEqual(
            named(self.dtos[diagnostics]["fields"])["rows"]["shape"],
            "list(AdmissionDiagnostic)",
        )
        failure = named(self.dtos["SpaceStatusFailureDto"]["fields"])
        self.assertEqual(failure["stage"]["shape"], "string")
        self.assertEqual(failure["cause"]["shape"], "string")

    def test_borrowed_want_matches_pinned_sdk_discriminants(self):
        want = self.enums["WantWire"]
        self.assertEqual(want["shape"], "int")
        self.assertEqual(want["serde"], {})
        self.assertEqual(want["variants"], [
            {"name": "Singular", "value": 0},
            {"name": "Set", "value": 1},
            {"name": "Scalar", "value": 2},
            {"name": "Passages", "value": 3},
            {"name": "Checked", "value": 4},
            {"name": "CheckedList", "value": 5},
            {"name": "CheckedCount", "value": 6},
        ])

    def test_borrowed_reference_resolution_matches_pinned_sdk(self):
        resolution = self.enums["ReferenceResolutionView"]
        self.assertEqual(resolution["serde"], {
            "deny_unknown_fields": True,
            "rename_all": "snake_case",
            "tag": "basis",
        })
        variants = named(resolution["variants"])
        self.assertEqual(set(variants), {"Declared", "Composer", "Identity", "Generic"})
        self.assertEqual(variants["Generic"], {"name": "Generic"})
        self.assertEqual(named(variants["Declared"]["fields"])["agent"]["shape"], "DeclaredAgentView")
        self.assertEqual(named(variants["Identity"]["fields"])["rule"]["shape"], "IdentityRuleView")

    def test_borrowed_generic_enum_is_specialised_per_use(self):
        row = named(self.dtos["MemoryListItemDto"]["fields"])
        self.assertEqual(row["counts"]["shape"], "Known<MemoryRowCounts>")
        known = named(self.enums["Known<MemoryRowCounts>"]["variants"])
        self.assertEqual(named(known["Exact"]["fields"])["value"]["shape"], "MemoryRowCounts")
        self.assertEqual(named(known["Unknown"]["fields"])["reason"]["shape"], "UnknownReason")
        self.assertNotIn("Known", self.enums)


if __name__ == "__main__":
    unittest.main()
