#!/usr/bin/env python3
"""Emit brain-edge's HTTP contract as a machine-readable manifest.

The manifest records route bindings, JSON shapes, and Serde metadata for
the SDK and Bruno contract checks. The borrowed input pins shared declarations
to their owning Rust sources and names them as they are used by Edge. Unsupported
and unresolved declarations, and handler arguments whose extractor is not
recognised, appear in `unparsed`. Validation rules inside custom adapters
require handler review.

Every route records `request_body_mode`, how its handler treats a body:

    required     `ApiJson<T>`: the body must be JSON of `request_body`
    optional     `OptionalApiJson<T>` (or `Option<Json<T>>`): an empty body is
                 absent; a non-empty one must be JSON of `request_body`
    refused      `NoBody<R>`: a non-empty body is refused with 400
    ignored      no body extractor: any body is discarded unread
    passthrough  the provider's body, forwarded as is

Usage:
    http_manifest.py <brain-edge-src-dir> > routes.json
"""

from __future__ import annotations

import json
import re
import sys
from copy import deepcopy
from pathlib import Path

# --- route table -----------------------------------------------------------

# `.route("/v1/x", get(handlers::a::b).post(handlers::c::d))` — one entry per
# HTTP method on the path. The argument list is scanned with balanced parens
# for both direct registrations and the `define_data_routes!` table.
ROUTE_START = re.compile(r'\.route\(\s*"([^"]+)"\s*,')
METHOD_CALL = re.compile(r"\b(get|post|put|delete|patch|head|options|trace|connect)\s*\(\s*handlers::(\w+)::(\w+)")


# Which `fn *_router()` a `.route(` call sits in. The router split is the
# authentication plane: `data_router` and the tenant half of
# `credential_router` take a tenant credential, while the broker routes take
# a deployment-wide token because BRAIN calls them, not a tenant.
#
# Recorded because a tenant SDK has no business implementing the broker
# surface, and without this the contract checker reports those routes missing
# from all three clients forever — an alarm that can never be silenced
# correctly, which is the kind that gets ignored.
ROUTE_OWNER = re.compile(
    r"^(?:fn (\w+)\s*\(\s*\)\s*->\s*Router|(define_data_routes)!\s*\{)", re.M
)


def plane_of(text: str, pos: int) -> str:
    """The plane a route registered at `pos` belongs to."""
    owners = [(m.start(), m.group(1) or m.group(2)) for m in ROUTE_OWNER.finditer(text)]
    owner = ""
    for start, name in owners:
        if start < pos:
            owner = name
        else:
            break
    if owner != "credential_router":
        return "data"
    # Inside the credential router, the broker's provider paths are the half
    # Brain calls; `/v1/llm-credential*` is the tenant's own.
    return "credential"


def parse_routes(text: str) -> list[dict]:
    out: list[dict] = []
    for m in ROUTE_START.finditer(text):
        depth = 1  # we are inside `.route(` already
        i = m.end()
        while i < len(text) and depth:
            if text[i] == "(":
                depth += 1
            elif text[i] == ")":
                depth -= 1
            i += 1
        args = text[m.end() : i - 1]
        path = m.group(1)
        plane = plane_of(text, m.start())
        # The broker's own paths, which Brain reaches with a deployment token.
        if plane == "credential" and not path.startswith("/v1/"):
            plane = "broker"
        for verb, module, handler in METHOD_CALL.findall(args):
            out.append(
                {
                    "method": verb.upper(),
                    "path": path,
                    "handler": f"{module}::{handler}",
                    "plane": plane,
                }
            )
    return out


# --- handler signatures ----------------------------------------------------

# `pub async fn name(... ApiJson(body): ApiJson<T> ...) -> Result<Json<R>, ApiError>`,
# and the same with a status code: `-> Result<(StatusCode, Json<R>), ApiError>`,
# which is how a handler reports 201-vs-200 on an idempotent create.
#
# Matched against ONE function at a time rather than against the whole file.
# The previous form was a single `re.S` pattern with a non-greedy `args`, which
# meant a handler whose return type did not match (a `(StatusCode, Json<..>)`
# tuple, or `Response` in llm_proxy) did not simply fail to match: the regex
# ran past its own body and matched the NEXT handler's `-> Result<Json<..>>`,
# silently recording that response type against the wrong function and dropping
# the real one. `POST /v1/spaces` came out claiming it returned
# `ListSpacesResponseDto`, and `GET /v1/spaces` vanished.
#
# Splitting first bounds every match to the function it started in, so a
# signature this cannot read is reported as unparsed — which is what the
# "a non-empty unparsed list is not trustworthy" rule in contract/SOURCE.txt
# depends on being true.
# Three return shapes, in one alternation so a handler is read once:
#
#   -> Result<Json<R>, ApiError>                     a plain JSON response
#   -> Result<(StatusCode, Json<R>), ApiError>       201-vs-200 on an idempotent create
#   -> Result<Sse<SseStream<R>>, ApiError>           a Server-Sent Events stream
#
# The SSE arm is why `SseStream` is generic in its item: a stream's contract is
# the DTO each frame carries, and naming it in the signature is what lets that
# contract be read from here rather than inferred from the handler body. An
# `impl Stream` return, or axum's `.keep_alive()` wrapper, would erase it.
# Four return shapes, in one alternation so a handler is read once:
#
#   -> Result<Json<R>, ApiError>                     a plain JSON response
#   -> Result<(StatusCode, Json<R>), ApiError>       201-vs-200 on an idempotent create
#   -> Result<Sse<SseStream<R>>, ApiError>           a Server-Sent Events stream
#   -> Result<Response, ApiError>                    a JSON DTO or an opaque byte passthrough
#
# `Json` may be written qualified (`axum::response::Json<R>`), which is how
# `llm_proxy::resolve` writes it — that route was reported unparsed purely
# because the path prefix was not allowed for, and it carries an ordinary
# JSON DTO like any other.
#
# A bare `Response` names its JSON DTO at the construction site, either
# directly (`Json(Dto::from(..))`) or through a local wrapper that renders its
# argument with `Json(arg).into_response()`. A `Response` that constructs no
# JSON value is the broker's proxy to OpenAI and Anthropic: those bodies are
# the providers' shapes, not ours, so the route is recorded as a passthrough
# rather than left unparsed.
SIGNATURE = re.compile(
    r"\s*\((?P<args>.*?)\)\s*->\s*Result<\s*"
    r"(?:"
    r"\(\s*StatusCode\s*,\s*(?:\w+::)*(?:Receipt)?Json<(?:\w+::)*(?P<resp_created>\w+)>\s*\)"
    r"|(?:\(\s*HeaderMap\s*,\s*)?(?:Extension<[^>]*>\s*,\s*)?"
    r"Sse<\s*SseStream<\s*(?P<resp_sse>\w+)\s*>\s*>\s*,?\s*\)?"
    r"|(?:\w+::)*(?:Receipt)?Json<(?:\w+::)*(?P<resp_json>\w+)>"
    r"|(?P<raw_response>Response)\s*,\s*ApiError>\s*\{"
    r")",
    re.S,
)
HANDLER_SPLIT = re.compile(r"pub async fn (\w+)")
# The extractors are `ApiJson` / `ApiQuery` (see `src/app/extract.rs`), which
# wrap axum's own so a refused body comes back in this API's error envelope
# rather than as `text/plain`. Plain `Json` / `Query` are read the same way:
# the wrapper changes the REFUSAL, not the request shape, and the shape is what
# this manifest is about. `OptionalApiJson<T>` (and `Option<Json<T>>`) is an
# optional body, `NoBody<R>` a refused one, and `State`, `HeaderMap`, `Path` and `Extension` carry no body.
#
# Every argument is classified by its declared type, so an extractor this does
# not know is reported in `unparsed` rather than read as "no body" — a contract
# that silently drops a body lets the SDK conformance checks pass against it.
EXTRACTOR = re.compile(r"((?:\w+::)*\w+)\s*(?:<(.*)>)?", re.S)
CONTEXT_EXTRACTORS = {"State", "HeaderMap", "Path", "Extension"}

JSON_VALUE = re.compile(r"\bJson\s*\(")
RESPONSE_HELPER = re.compile(
    r"^fn (\w+)<[^>]+>\(\s*(\w+)\s*:[^)]*\)\s*->\s*Response\s*\{",
    re.M,
)
DTO_VALUE = re.compile(r"\s*(?:\w+::)*([A-Z]\w*)\s*(?:\{|::\s*\w+\s*\()")


def block_body(text: str, start: int) -> str:
    """The body of the block whose `{` ends just before `start`."""
    body, _ = group(text[start - 1:])
    return body


def json_response_type(body: str, constructors: re.Pattern, handler: str) -> str | None:
    types = set()
    for constructor in constructors.finditer(body):
        dto = DTO_VALUE.match(body, constructor.end())
        if dto is None:
            raise ValueError(f"{handler}: cannot resolve JSON response DTO")
        types.add(dto[1])
    if len(types) > 1:
        raise ValueError(f"{handler}: multiple JSON response DTOs: {', '.join(sorted(types))}")
    return next(iter(types), None)


def extractor(ty: str) -> tuple[str, str]:
    """The extractor's bare name and its generic argument text."""
    match = EXTRACTOR.fullmatch(ty.strip())
    if match is None:
        raise ValueError(f"unrecognised extractor `{ty.strip()}`")
    return match[1].rpartition("::")[2], (match[2] or "").strip()


def dto_name(ty: str) -> str:
    name, args = extractor(ty)
    if args:
        raise ValueError(f"unsupported generic request type `{ty.strip()}`")
    return name


def request_shape(args: str) -> dict:
    """The request body and query a handler's arguments accept."""
    found = {"request_body": None, "request_body_mode": "ignored", "query": None}
    claimed = set()
    for arg in parts(args):
        _, colon, ty = arg.partition(":")
        if not colon:
            raise ValueError(f"unrecognised argument `{arg}`")
        name, inner = extractor(ty)
        if name == "Result":
            # `Result<E, Rejection>` lets the handler phrase E's refusal; the
            # request shape is E's.
            name, inner = extractor(parts(inner)[0])
        optional = name == "Option"
        if optional:
            name, inner = extractor(inner)
        if name in CONTEXT_EXTRACTORS and not optional:
            continue
        if name in ("Json", "ApiJson", "OptionalApiJson", "NoBody"):
            kind = "body"
        elif name in ("Query", "ApiQuery") and not optional:
            kind = "query"
        else:
            raise ValueError(f"unrecognised extractor `{ty.strip()}`")
        if kind in claimed:
            raise ValueError(f"more than one {kind} extractor")
        claimed.add(kind)
        if kind == "query":
            found["query"] = dto_name(inner)
        elif name in ("NoBody", "OptionalApiJson") and optional:
            raise ValueError(f"unrecognised extractor `{ty.strip()}`")
        elif name == "NoBody":
            found["request_body_mode"] = "refused"
        else:
            found["request_body"] = dto_name(inner)
            absent_allowed = optional or name == "OptionalApiJson"
            found["request_body_mode"] = "optional" if absent_allowed else "required"
    return found


def parse_handlers(text: str, module: str) -> tuple[dict[str, dict], list[str]]:
    out: dict[str, dict] = {}
    errors: list[str] = []
    text = strip_line_comments(text)
    wrappers = [
        re.escape(helper[1])
        for helper in RESPONSE_HELPER.finditer(text)
        if re.search(
            rf"{JSON_VALUE.pattern}\s*{re.escape(helper[2])}\s*\)\s*\.into_response\(",
            block_body(text, helper.end()),
        )
    ]
    constructors = re.compile("|".join([JSON_VALUE.pattern] + [
        rf"\bOk\s*\(\s*(?:\w+::)*{wrapper}\s*\(" for wrapper in wrappers
    ]))
    marks = list(HANDLER_SPLIT.finditer(text))
    for i, m in enumerate(marks):
        # Everything up to the next `pub async fn`, so a match can never
        # borrow the following function's return type.
        end = marks[i + 1].start() if i + 1 < len(marks) else len(text)
        sig = SIGNATURE.match(text, m.end(), end)
        if sig is None:
            continue
        handler = f"{module}::{m.group(1)}"
        try:
            entry = request_shape(sig.group("args"))
        except ValueError as error:
            errors.append(f"handler {handler}: {error}")
            continue
        sse = sig.group("resp_sse")
        entry["response"] = sse or sig.group("resp_created") or sig.group("resp_json")
        if sig.group("raw_response"):
            entry["response"] = json_response_type(
                block_body(text, sig.end()), constructors, handler
            )
            if entry["response"] is None:
                # No DTO either way: the request body is whatever the provider
                # takes and the response is whatever it returns.
                entry["request_body"] = None
                entry["request_body_mode"] = "passthrough"
                entry["streaming"] = "passthrough"
        if sse:
            # A streaming route is not a JSON route that happens to be slow:
            # the client needs a reader, `response` is the type of EACH frame
            # rather than of the body, and the body never ends on its own. The
            # SDK checkers have to be able to tell the two apart.
            entry["streaming"] = "sse"
        out[handler] = entry
    return out, errors


# --- DTO declarations -----------------------------------------------------

TOKEN = re.compile(r'"(?:[^"\\]|\\.)*"|->|[<>(){}\[\],]')
LINE_TOKEN = re.compile(r'"(?:[^"\\\n]|\\.)*"|//[^\n]*')
CLOSER = dict(zip("<({[", ">)}]"))
IDENT = r"[A-Za-z_][A-Za-z_0-9]*"
RUST_PATH = re.compile(rf"(?:{IDENT}::)*({IDENT})$")
HEADER = re.compile(rf"^#\[|^(?:pub\s+)?(struct|enum)\s+({IDENT})\b", re.M)
SERDE_DERIVE = re.compile(r"derive\s*\(.*\b(?:Serialize|Deserialize)\b", re.S)
FIELD = re.compile(rf"(?:pub\s+)?({IDENT})\s*:\s*(.+)", re.S)
SERDE_FLAG = {"default", "flatten", "deny_unknown_fields", "skip", "transparent", "untagged",
              "skip_serializing", "skip_deserializing"}
SERDE_VALUE = {"default", "skip_serializing_if", "rename", "alias", "tag", "content",
               "rename_all", "remote", "with", "serialize_with", "deserialize_with"}
SCALARS = {"string", "bool", "int", "float"}
BORROWED_WIRE = Path(__file__).with_name("http_borrowed_wire.json")


def strip_line_comments(text: str) -> str:
    return LINE_TOKEN.sub(lambda match: match[0] if match[0].startswith('"') else "", text)


def separators(text: str, stack: list[str]):
    for token in TOKEN.finditer(text):
        mark = token[0]
        if mark in CLOSER:
            stack.append(CLOSER[mark])
        elif mark in CLOSER.values():
            if not stack or mark != stack.pop():
                raise ValueError(f"unexpected `{mark}`")
            if not stack:
                yield token
        elif mark == "," and not stack:
            yield token
    if stack:
        raise ValueError(f"missing `{stack[-1]}`")


def group(text: str) -> tuple[str, str]:
    end = next(separators(text[1:], [CLOSER[text[0]]])).start() + 1
    return text[1:end], text[end + 1:].lstrip()


def parts(text: str) -> list[str]:
    items = []
    start = 0
    for token in separators(text, []):
        if token[0] == ",":
            items.append(text[start:token.start()].strip())
            start = token.end()
    if tail := text[start:].strip():
        items.append(tail)
    return items


def attributes(text: str) -> tuple[list[str], str]:
    attrs = []
    while text.startswith("#["):
        attr, text = group(text[1:])
        attrs.append(attr.strip())
    return attrs, text


def serde_attrs(attrs: list[str]) -> dict:
    found = {}
    for attr in attrs:
        if not re.match(r"serde\b", attr):
            continue
        try:
            opts = attr[5:].strip()
            if not opts.startswith("("):
                raise ValueError("expected `(…)`")
            body, tail = group(opts)
            if tail or not body.strip():
                raise ValueError("expected Serde options")
            for part in parts(body):
                key, eq, value = (piece.strip() for piece in part.partition("="))
                if key in found:
                    raise ValueError(f"duplicate `{key}`")
                if eq and key in SERDE_VALUE and re.fullmatch(r'"(?:[^"\\]|\\.)*"', value):
                    found[key] = json.loads(value)
                elif not eq and key in SERDE_FLAG:
                    found[key] = True
                else:
                    raise ValueError(f"unsupported option `{part}`")
        except ValueError as error:
            raise ValueError(f"Serde attribute: {error}") from error
    return found


def rust_shape(ty: str) -> str:
    ty = re.sub(r"\s+", " ", ty.strip())
    if ty.startswith("("):
        body, tail = group(ty)
        if not tail:
            args = parts(body)
            if len(args) == 1 and not body.rstrip().endswith(","):
                return rust_shape(args[0])
            if args:
                return f"tuple({', '.join(map(rust_shape, args))})"
    if "<" in ty:
        base, _, raw = ty.partition("<")
        path = RUST_PATH.fullmatch(base.strip())
        body, tail = group("<" + raw)
        if path and not tail:
            name = path[1]
            args = [rust_shape(arg) for arg in parts(body)]
            if name in ("Option", "Vec", "Box") and len(args) == 1:
                wrapper = {"Option": "opt", "Vec": "list", "Box": None}[name]
                return f"{wrapper}({args[0]})" if wrapper else args[0]
            if name in ("BTreeMap", "HashMap") and len(args) == 2 and args[0] == "string":
                return f"map(string, {args[1]})"
            return f"{name}<{', '.join(args)}>"
    path = RUST_PATH.fullmatch(ty)
    if path:
        ty = path[1]
    if ty in ("DecimalU64", "String", "str", "&str", "&'static str"):
        return "string"
    if ty == "bool":
        return ty
    if re.fullmatch(r"[ui](?:8|16|32|64|128|size)", ty):
        return "int"
    if ty in ("f32", "f64"):
        return "float"
    if path:
        return ty
    raise ValueError(f"unsupported Rust wire type `{ty}`")


def field_shape(ty: str, serde: dict) -> str:
    shape = rust_shape(ty)
    if adapter := serde.get("with"):
        if not re.fullmatch(IDENT, adapter) or "serialize_with" in serde or "deserialize_with" in serde:
            raise ValueError(f"unsupported Serde adapter `{adapter}`")
        return adapter
    serialize = serde.get("serialize_with")
    deserialize = serde.get("deserialize_with")
    if serialize:
        if serialize == "serialize_nanos" and ty.strip() == "i128" and deserialize in (None, "deserialize_nanos"):
            return "string"
        raise ValueError(f"unsupported Serde serializer `{serialize}` for `{ty}`")
    if (deserialize, shape) == ("deserialize_civil", "CivilDateTime"):
        return "CivilDateTimeDto"
    source_adapters = {
        ("deserialize_created_at", "opt(CreatedAtDto)"),
        ("deserialize_lang", "opt(string)"),
        ("deserialize_source_rows::<_, _, 16>", "list(Attachment)"),
        ("deserialize_source_rows::<_, _, 64>", "list(string)"),
        ("deserialize_source_rows::<_, _, 4096>", "list(Audience)"),
        ("deserialize_source_rows::<_, _, 4096>", "list(SegmentSourceDto)"),
    }
    if deserialize and (deserialize, shape) not in source_adapters:
        raise ValueError(f"unsupported Serde deserializer `{deserialize}` for `{ty}`")
    return shape


def fields(body: str) -> dict:
    result = {"fields": []}
    names = set()
    for item in parts(body):
        attrs, field = attributes(item)
        serde = serde_attrs(attrs)
        match = FIELD.fullmatch(field)
        if not match:
            raise ValueError(f"unsupported field `{field}`")
        name, ty = match.groups()
        if serde.get("skip"):
            continue
        if serde.get("flatten") and serde.get("deserialize_with") == "reject_retired_source_fields":
            if rust_shape(ty) != "RemainingWriteFields":
                raise ValueError(f"unsupported flattened guard type `{ty}`")
            result.setdefault("flattened", []).append(serde)
            continue
        if not serde.get("flatten"):
            wire_name = serde.get("rename", name)
            if wire_name in names:
                raise ValueError(f"duplicate field `{wire_name}`")
            names.add(wire_name)
        result["fields"].append({"name": name, "shape": field_shape(ty, serde), "serde": serde})
    return result


def payloads(body: str) -> list[tuple[str, dict]]:
    result = []
    for item in parts(body):
        attrs, ty = attributes(item)
        serde = serde_attrs(attrs)
        if serde.get("skip"):
            raise ValueError("skipped tuple members are unsupported")
        result.append((field_shape(ty, serde), serde))
    return result


def variants(body: str, container: dict) -> list[dict]:
    result = []
    for item in parts(body):
        attrs, item = attributes(item)
        serde = serde_attrs(attrs)
        match = re.fullmatch(rf"({IDENT})\s*(.*)", item, re.S)
        if not match:
            raise ValueError(f"unsupported variant `{item}`")
        if serde.get("skip"):
            continue
        name, extra = match.groups()
        variant = {"name": name}
        if serde:
            variant["serde"] = serde
        if extra.startswith(("{", "(")):
            members, tail = group(extra)
            if tail:
                raise ValueError(f"unsupported variant `{item}`")
            if extra.startswith("{"):
                variant.update(fields(members))
            else:
                payload = payloads(members)
                if not payload:
                    raise ValueError(f"empty tuple variant `{name}`")
                shapes, metadata = zip(*payload)
                if len(shapes) > 1 and "tag" in container and "content" not in container:
                    raise ValueError(f"internally tagged tuple variant `{name}`")
                variant["payload"] = shapes[0] if len(shapes) == 1 else f"tuple({', '.join(shapes)})"
                if any(metadata):
                    variant["payload_serde"] = metadata[0] if len(shapes) == 1 else list(metadata)
        elif extra:
            raise ValueError(f"unsupported variant `{item}`")
        result.append(variant)
    return result


def parse_declarations(text: str) -> tuple[dict, dict, dict, list[str]]:
    text = strip_line_comments(text)
    dtos, enums, aliases = {}, {}, {}
    unparsed = []
    pending = []
    end = 0
    for mark in HEADER.finditer(text):
        if mark.start() < end:
            continue
        if text[end:mark.start()].strip():
            pending = []
        if mark[0] == "#[":
            try:
                attr, _ = group(text[mark.start() + 1:])
                pending.append(attr.strip())
                end = mark.start() + len(attr) + 3
            except ValueError as error:
                line = text.count("\n", 0, mark.start()) + 1
                unparsed.append(f"attribute at line {line}: {error}")
                pending = []
            continue
        kind, name = mark.groups()
        attrs, pending = pending, []
        end = mark.end()
        if not any(SERDE_DERIVE.match(attr) for attr in attrs):
            continue
        try:
            serde = serde_attrs(attrs)
            header = text[end:].lstrip()
            params = []
            if header.startswith("<"):
                raw, header = group(header)
                params = parts(raw)
                if not params or len(params) != len(set(params)) or any(
                    re.fullmatch(IDENT, param) is None for param in params
                ):
                    raise ValueError("expected plain type parameters")
            if not header.startswith(("{", "(")):
                raise ValueError("expected named fields or a transparent newtype")
            body, tail = group(header)
            end = len(text) - len(tail)
            if name in dtos or name in enums or name in aliases:
                raise ValueError("duplicate declaration")
            if kind == "enum" and header.startswith("{"):
                enums[name] = {"variants": variants(body, serde), "serde": serde}
                if params:
                    enums[name]["parameters"] = params
            elif kind == "struct" and header.startswith("{") and not serde.get("transparent"):
                dtos[name] = fields(body)
                if serde:
                    dtos[name]["serde"] = serde
                if params:
                    dtos[name]["parameters"] = params
            elif kind == "struct" and header.startswith("(") and serde.get("transparent"):
                [(shape, _)] = payloads(body)
                aliases[name] = shape
            else:
                raise ValueError("unsupported declaration")
        except ValueError as error:
            unparsed.append(f"{kind} {name}: {error}")
    return dtos, enums, aliases, unparsed


# --- Manifest closure -----------------------------------------------------


def unique_keys(pairs: list[tuple[str, object]]) -> dict:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key `{key}`")
        result[key] = value
    return result


def load_borrowed(path: Path) -> tuple[dict, dict]:
    data = json.loads(path.read_text(), object_pairs_hook=unique_keys)
    source = data["source"]
    sources = data.get("sources", {})
    for name, origin in [("sdk", source), *sources.items()]:
        prefix = r"rust/src" if name == "sdk" else r"crates/brain-[a-z-]+/src"
        if (not re.fullmatch(r"[a-f0-9]{40}", origin["revision"])
                or not re.fullmatch(r"[a-f0-9]{64}", origin["sha256"])
                or not re.fullmatch(rf"{prefix}/[\w/-]+\.rs", origin["path"])):
            raise ValueError(f"invalid pinned source `{name}`")
    dtos, enums = data["dtos"], data["enums"]
    if set(dtos) & set(enums):
        raise ValueError("a borrowed declaration is both a DTO and an enum")
    for group, members_key, extra in ((dtos, "fields", {"parameters"}),
                                      (enums, "variants", {"shape", "parameters"})):
        for name, entry in group.items():
            if (not re.fullmatch(IDENT, name) or name in SCALARS or not isinstance(entry, dict)
                    or set(entry) - (extra | {members_key, "serde", "source"})
                    or entry.get("shape") not in (None, "int")):
                raise ValueError(f"invalid declaration for `{name}`")
            if "source" in entry and entry.pop("source") not in sources:
                raise ValueError(f"unknown pinned source for `{name}`")
            validate_members(name, entry, members_key)
    return dtos, enums


def validate_members(owner: str, entry: dict, members_key: str) -> None:
    members = entry.get(members_key)
    if not isinstance(members, list) or not members:
        raise ValueError(f"invalid {members_key} for borrowed declaration `{owner}`")
    names = set()
    values = set()
    for member in members:
        if not isinstance(member, dict) or not isinstance(member.get("name"), str):
            raise ValueError(f"invalid {members_key} for borrowed declaration `{owner}`")
        name = member["name"]
        if not re.fullmatch(IDENT, name) or name in names:
            raise ValueError(f"invalid or duplicate member `{owner}.{name}`")
        names.add(name)
        if members_key == "fields" and not isinstance(member.get("shape"), str):
            raise ValueError(f"missing wire shape for `{owner}.{name}`")
        if members_key == "variants":
            if "payload" in member and (not isinstance(member["payload"], str) or "fields" in member):
                raise ValueError(f"invalid payload for `{owner}::{name}`")
            if "fields" in member:
                validate_members(f"{owner}::{name}", member, "fields")
            if entry.get("shape") == "int":
                value = member.get("value")
                if type(value) is not int or value in values or "payload" in member or "fields" in member:
                    raise ValueError(f"invalid wire discriminant for `{owner}::{name}`")
                values.add(value)
            elif "value" in member:
                raise ValueError(f"unexpected wire discriminant for `{owner}::{name}`")


def resolve_declarations(dtos: dict, enums: dict, aliases: dict, borrowed_dtos: dict,
                         borrowed_enums: dict, routes: list, unparsed: list) -> None:
    local = dtos | enums
    borrowed = borrowed_dtos | borrowed_enums
    for name in sorted(set(borrowed) & (local.keys() | aliases.keys())):
        unparsed.append(f"borrowed declaration `{name}` conflicts with a local declaration")
    enum_templates = {name for name, entry in enums.items() if entry.get("parameters")}
    templates = {
        name: (enums if name in enum_templates else dtos).pop(name)
        for name, entry in local.items() if entry.get("parameters")
    }
    definitions = borrowed | templates
    seen = set()

    def resolve(shape: str, bindings: dict, expanding: frozenset) -> str:
        if shape in bindings:
            return bindings[shape]
        if shape in SCALARS:
            return shape
        wrapper = re.fullmatch(r"(opt|list|map|tuple)\((.*)\)", shape)
        if wrapper:
            kind, body = wrapper.groups()
            args = parts(body)
            if ((kind in ("opt", "list") and len(args) != 1)
                    or (kind == "map" and (len(args) != 2 or args[0] != "string"))
                    or (kind == "tuple" and not args)):
                raise ValueError(f"invalid shape `{shape}`")
            return f"{kind}({', '.join(resolve(arg, bindings, expanding) for arg in args)})"
        generic = re.fullmatch(rf"({IDENT})<(.*)>", shape)
        if generic:
            name = generic[1]
            args = [resolve(arg, bindings, expanding) for arg in parts(generic[2])]
        elif re.fullmatch(IDENT, shape):
            name, args = shape, []
        else:
            raise ValueError(f"unsupported wire shape `{shape}`")
        if name in aliases and not args:
            if name in expanding:
                raise ValueError(f"cyclic transparent declaration `{name}`")
            return resolve(aliases[name], {}, expanding | {name})
        if name in local and name not in templates and not args:
            return name
        if name not in definitions:
            raise ValueError(f"references `{name}`, which has no definition in this manifest")
        entry = definitions[name]
        params = entry.get("parameters", [])
        if (not isinstance(params, list) or len(params) != len(args)
                or any(not isinstance(param, str) or not re.fullmatch(IDENT, param) for param in params)
                or len(params) != len(set(params))):
            raise ValueError(f"inconsistent type parameters for declaration `{name}`")
        concrete = f"{name}<{', '.join(args)}>" if args else name
        if concrete not in seen:
            if name in expanding:
                raise ValueError(f"cyclic specializations of declaration `{name}`")
            seen.add(concrete)
            result = deepcopy(entry)
            result.pop("parameters", None)
            is_enum = name in borrowed_enums or name in enum_templates
            target = enums if is_enum else dtos
            target[concrete] = result
            walk(concrete, result, dict(zip(params, args)), expanding | {name})
        return concrete

    def shape_at(owner: str, entry: dict, key: str, bindings: dict, expanding: frozenset) -> None:
        try:
            entry[key] = resolve(entry[key], bindings, expanding)
        except (KeyError, TypeError, ValueError) as error:
            unparsed.append(f"{owner}: {error}")

    def walk(owner: str, entry: dict, bindings: dict, expanding: frozenset) -> None:
        for field in entry.get("fields", []):
            shape_at(f"{owner}.{field['name']}", field, "shape", bindings, expanding)
        for variant in entry.get("variants", []):
            variant_name = f"{owner}::{variant['name']}"
            if "payload" in variant:
                shape_at(variant_name, variant, "payload", bindings, expanding)
            walk(variant_name, variant, bindings, expanding)

    for name, entry in local.items():
        if name not in templates:
            walk(name, entry, {}, frozenset())
    for route in routes:
        for key in ("request_body", "query", "response"):
            if route.get(key):
                shape_at(f"route {route['method']} {route['path']} {key}", route, key, {}, frozenset())


def collect(src: Path, borrowed_wire: Path = BORROWED_WIRE) -> dict:
    routes = parse_routes((src / "app" / "mod.rs").read_text())
    handlers = {}
    unparsed = []
    for f in sorted((src / "app" / "handlers").glob("*.rs")):
        if f.stem != "mod":
            file_handlers, errors = parse_handlers(f.read_text(), f.stem)
            handlers.update(file_handlers)
            unparsed.extend(f"{f.name}: {error}" for error in errors)

    dtos, enums, aliases = {}, {}, {}
    for f in sorted((src / "dto").glob("*.rs")):
        file_dtos, file_enums, file_aliases, errors = parse_declarations(f.read_text())
        for name in sorted((file_dtos.keys() | file_enums.keys() | file_aliases.keys())
                           & (dtos.keys() | enums.keys() | aliases.keys())):
            unparsed.append(f"{f.name}: duplicate declaration `{name}`")
        dtos.update(file_dtos)
        enums.update(file_enums)
        aliases.update(file_aliases)
        unparsed.extend(f"{f.name}: {error}" for error in errors)

    for route in routes:
        sig = handlers.get(route["handler"])
        if sig is None:
            unparsed.append(f"route {route['method']} {route['path']}: handler {route['handler']} not found")
        else:
            route.update(sig)

    try:
        borrowed_dtos, borrowed_enums = load_borrowed(borrowed_wire)
    except (OSError, AttributeError, TypeError, KeyError, ValueError) as error:
        unparsed.append(f"{borrowed_wire.name}: {error}")
        borrowed_dtos, borrowed_enums = {}, {}
    resolve_declarations(dtos, enums, aliases, borrowed_dtos, borrowed_enums, routes, unparsed)
    return {
        "routes": sorted(routes, key=lambda route: (route["path"], route["method"])),
        "dtos": dtos,
        "enums": enums,
        "unparsed": unparsed,
    }


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    print(json.dumps(collect(Path(sys.argv[1]).expanduser()), indent=1, sort_keys=True))
