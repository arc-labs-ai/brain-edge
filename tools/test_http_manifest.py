import json
from pathlib import Path
import unittest
from unittest.mock import Mock

from http_manifest import collect, load_borrowed, parse_declarations, resolve_declarations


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


class CurrentEdgeDeclarations(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = collect(SOURCE)
        cls.dtos = cls.manifest["dtos"]
        cls.enums = cls.manifest["enums"]

    def test_routes_and_declaration_closure(self):
        self.assertEqual(self.manifest["unparsed"], [])
        routes = {(r["method"], r["path"], r["plane"]) for r in self.manifest["routes"]}
        self.assertEqual(len(routes), 59)
        self.assertEqual(len(self.manifest["routes"]), len(routes))
        self.assertIn(("POST", "/v1/memories/vector", "data"), routes)
        self.assertIn(("GET", "/v1/llm-credential", "credential"), routes)
        self.assertEqual(collect(SOURCE), self.manifest)

    def test_source_time_and_locale_metadata(self):
        source_time = self.enums["SourceTimeDto"]
        self.assertEqual(source_time["serde"], {"deny_unknown_fields": True, "rename_all": "snake_case"})
        self.assertEqual([variant["name"] for variant in source_time["variants"]], ["Civil", "Instant"])
        instant = named(source_time["variants"])["Instant"]
        fields = named(instant["fields"])
        self.assertEqual(fields["nanos"]["shape"], "string")
        self.assertEqual(fields["nanos"]["serde"], {
            "serialize_with": "serialize_nanos", "deserialize_with": "deserialize_nanos",
        })
        self.assertEqual(fields["precision"]["shape"], "TimePrecisionDto")
        self.assertEqual(fields["zone"]["shape"], "opt(int)")
        self.assertEqual(fields["zone"]["serde"], {
            "default": True, "deserialize_with": "deserialize_zone", "skip_serializing_if": "Option::is_none",
        })
        locale = named(self.dtos["SourceContextDto"]["fields"])["locale"]
        self.assertEqual(locale["shape"], "opt(string)")
        self.assertEqual(locale["serde"], {
            "default": True, "deserialize_with": "deserialize_locale", "skip_serializing_if": "Option::is_none",
        })
        self.assertEqual(named(self.enums["TimePointDto"]["variants"])["Instant"]["payload"], "string")

    def test_private_validity_flattened_guards_and_slot_tuple(self):
        assertion_time = named(self.dtos["AssertionTimeDto"]["fields"])
        self.assertEqual(assertion_time["validity"]["shape"], "opt(EventTimeDto)")
        self.assertFalse(assertion_time["validity"]["serde"])
        self.assertEqual(named(self.dtos["SlotsDto"]["fields"])["values"]["shape"],
                         "list(tuple(int, SlotValueDto))")
        for name in ("EncodeBody", "EncodeVectorBody"):
            with self.subTest(name=name):
                dto = self.dtos[name]
                self.assertNotIn("_other", named(dto["fields"]))
                self.assertEqual(dto["flattened"], [
                    {"flatten": True, "deserialize_with": "reject_retired_source_fields"},
                ])
        relation = named(self.dtos["SupersedeRelationBody"]["fields"])["relation"]
        self.assertEqual(relation["shape"], "CreateRelationBody")
        self.assertEqual(relation["serde"], {"flatten": True})

    def test_borrowed_receipt_and_integer_enum_have_concrete_shapes(self):
        completed = named(self.enums["DetectReceiptView"]["variants"])["Completed"]
        findings = named(completed["fields"])["findings"]["shape"]
        self.assertEqual(findings, "ReceiptRows<DetectedSpanView>")
        rows = named(self.dtos[findings]["fields"])["rows"]
        self.assertEqual(rows["shape"], "list(DetectedSpanView)")
        self.assertEqual(named(self.dtos["DetectedSpanView"]["fields"])["span"]["shape"], "Span")
        stage = self.enums["LifecycleStage"]
        self.assertEqual(stage["shape"], "int")
        self.assertEqual(named(stage["variants"])["Extraction"]["value"], 0)
