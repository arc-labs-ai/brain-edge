#!/usr/bin/env python3
"""Emit brain-edge's HTTP contract as a machine-readable manifest.

The edge's JSON surface is a contract with three SDK HTTP clients, and until
now nothing connected the two sides — the DTOs here and the clients' types were
independent hand transcriptions of the same JSON, with no artifact in between.
That is the exact setup that produced `session_filter` and `RetrieverWire` on
the wire side, and it has already produced one instance here (`whoami` was
documented as returning `agent_id`; it returns `space_id`).

This emits what the wire side gets from `protocol.json`: every route with its
method, its request body / query type, its response type, and every DTO's
fields with their shapes and serde attributes. The SDKs check themselves
against the vendored copy.

Parsing Rust with regexes is normally a bad idea; it is workable here for the
same reason it is workable for the wire types — the DTOs are deliberately plain
`#[derive(Serialize/Deserialize)]` structs with a closed set of serde
attributes. Anything the parser cannot read lands in `unparsed` rather than
being dropped, because a silent drop is the failure this exists to prevent.

Usage:
    http_manifest.py <brain-edge-src-dir> [--manifest-path <Cargo.toml>] > routes.json

Shared protocol DTOs are read from the Cargo-resolved brain-db-sdk package.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
from collections import deque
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
# A bare Response can carry a DTO or opaque bytes. JSON bodies name the
# DTO at the construction site, either directly or through a local wrapper.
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
# rather than as `text/plain`. `Api` is optional here so a handler written
# either way is still read: the wrapper changes the REFUSAL, not the request
# shape, and the shape is what this manifest is about.
#
# Keeping the optional prefix is not politeness — a manifest that silently
# stops recognising an extractor does not fail, it emits `request_body: null`
# for every route, and the SDK conformance checks then pass against a contract
# that says the API takes no bodies at all.
JSON_ARG = re.compile(r"(?:Api)?Json\((?:\w+)\):\s*(?:Api)?Json<(\w+)>")
QUERY_ARG = re.compile(r"(?:Api)?Query\((?:\w+)\):\s*(?:Api)?Query<(\w+)>")

JSON_VALUE = re.compile(r"\bJson\s*\(")
RESPONSE_HELPER = re.compile(
    r"^fn (\w+)<[^>]+>\(\s*(\w+)\s*:[^)]*\)\s*->\s*Response\s*\{",
    re.M,
)
DTO_VALUE = re.compile(r"\s*(?:\w+::)*([A-Z]\w*)\s*(?:\{|::\s*\w+\s*\()")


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


def parse_handlers(text: str, module: str) -> dict[str, dict]:
    out: dict[str, dict] = {}
    text = strip_line_comments(text)
    wrappers = [
        re.escape(helper[1])
        for helper in RESPONSE_HELPER.finditer(text)
        if re.search(
            rf"{JSON_VALUE.pattern}\s*{re.escape(helper[2])}\s*\)\s*\.into_response\(",
            declaration_body(text, helper.end()),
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
        args = sig.group("args")
        body = JSON_ARG.search(args)
        query = QUERY_ARG.search(args)
        sse = sig.group("resp_sse")
        entry = {
            "request_body": body.group(1) if body else None,
            "query": query.group(1) if query else None,
            "response": sse or sig.group("resp_created") or sig.group("resp_json"),
        }
        handler = f"{module}::{m.group(1)}"
        if sig.group("raw_response"):
            entry["response"] = json_response_type(
                declaration_body(text, sig.end()), constructors, handler
            )
            if entry["response"] is None:
                entry["streaming"] = "passthrough"
        if sse:
            # A streaming route is not a JSON route that happens to be slow:
            # the client needs a reader, `response` is the type of EACH frame
            # rather than of the body, and the body never ends on its own. The
            # SDK checkers have to be able to tell the two apart.
            entry["streaming"] = "sse"
        out[handler] = entry
    return out


# --- DTOs ------------------------------------------------------------------

SERDE_ATTR = re.compile(r"#\[serde\((.*?)\)\]", re.S)
ATTRIBUTE = r'#\[(?:"(?:\\.|[^"\\])*"|[^"\]])*\]'
DECLARATION = re.compile(
    rf"^[ \t]*(?P<attrs>(?:{ATTRIBUTE}\s*)*)"
    r"(?P<visibility>pub(?:\([^)]*\))?\s+)?(?P<kind>struct|enum)\s+"
    r"(?P<name>\w+)(?:<(?P<params>\w+(?:\s*,\s*\w+)*)>)?\s*\{",
    re.M,
)
FIELD = re.compile(
    rf"(?P<attrs>(?:{ATTRIBUTE}\s*)*)(?:pub(?:\([^)]*\))?\s+)?"
    r"(?P<name>\w+)\s*:\s*(?P<type>.+)",
    re.S,
)
RUST_TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|[<>(){}\[\],]')


def strip_line_comments(text: str) -> str:
    out = []
    for line in text.split("\n"):
        in_str = escaped = False
        cut = len(line)
        for i, c in enumerate(line):
            if escaped:
                escaped = False
                continue
            if c == "\\":
                escaped = True
                continue
            if c == '"':
                in_str = not in_str
                continue
            if not in_str and c == "/" and i + 1 < len(line) and line[i + 1] == "/":
                cut = i
                break
        out.append(line[:cut].rstrip())
    return "\n".join(out)


def serde_attrs(attr_text: str) -> dict:
    found: dict = {}
    for m in SERDE_ATTR.finditer(attr_text):
        for part in re.split(r",(?![^()]*\))", m.group(1)):
            part = part.strip()
            if not part:
                continue
            key, _, value = part.partition("=")
            key, value = key.strip(), value.strip().strip('"')
            if key in (
                "default", "skip", "skip_serializing_if", "rename", "alias",
                "flatten", "tag", "rename_all",
            ):
                found[key] = value or True
    return found


def shape(ty: str) -> str:
    """Reduce a Rust type to the JSON shape a client must produce or expect."""
    ty = re.sub(r"\s+", " ", ty).strip().rstrip(",")
    ty = re.sub(r"\b[A-Za-z_][A-Za-z0-9_]*::", "", ty)
    m = re.match(r"^Option<(.+)>$", ty)
    if m:
        return f"opt({shape(m.group(1))})"
    m = re.match(r"^Vec<(.+)>$", ty)
    if m:
        return f"list({shape(m.group(1))})"
    m = re.match(r"^Box<(.+)>$", ty)
    if m:
        return shape(m.group(1))
    m = re.match(r"^(?:BTreeMap|HashMap)<\s*(?:String|&'static str|&str)\s*,\s*(.+)>$", ty)
    if m:
        return f"map(string, {shape(m.group(1))})"
    if ty in ("DecimalU64", "String", "&str", "&'static str"):
        return "string"
    if ty == "bool":
        return "bool"
    if re.match(r"^[ui]\d+$", ty) or ty in ("usize", "isize"):
        return "int"
    if re.match(r"^f\d+$", ty):
        return "float"
    return ty  # a named DTO; resolved by the reader


def declaration_body(text: str, start: int) -> str:
    depth = 1
    for token in RUST_TOKEN.finditer(text, start):
        if token.group() == "{":
            depth += 1
        elif token.group() == "}":
            depth -= 1
            if depth == 0:
                return text[start:token.start()]
    raise ValueError("unbalanced declaration braces")


def split_items(text: str) -> list[str]:
    """Split comma-separated Rust items, including nested types and attributes."""
    items = []
    depth = start = 0
    for token in RUST_TOKEN.finditer(text):
        value = token.group()
        if value in ("<", "(", "{", "["):
            depth += 1
        elif value in (">", ")", "}", "]"):
            depth -= 1
        elif value == "," and depth == 0:
            items.append(text[start:token.start()].strip())
            start = token.end()
        if depth < 0:
            raise ValueError("unbalanced delimiters")
    if depth:
        raise ValueError("unbalanced delimiters")
    items.append(text[start:].strip())
    return [item for item in items if item]


def parse_fields(text: str, bindings: dict[str, str], *, variant: bool = False) -> list[dict]:
    fields = []
    for item in split_items(text):
        field = FIELD.fullmatch(item)
        if field is None:
            raise ValueError(f"unsupported field: {item}")
        ty = re.sub(r"\b\w+\b", lambda m: bindings.get(m.group(), m.group()), field["type"])
        attrs = serde_attrs(field["attrs"])
        entry = {"name": field["name"], "shape": shape(ty)}
        if attrs or not variant:
            entry["serde"] = attrs
        fields.append(entry)
    return fields


def parse_declaration(text: str, mark: re.Match, args: list[str]) -> dict:
    params = split_items(mark["params"] or "")
    if len(params) != len(args):
        raise ValueError(f"expected {len(params)} type arguments, got {len(args)}")
    bindings = dict(zip(params, args))
    body = declaration_body(text, mark.end())
    if mark["kind"] == "struct":
        return {"fields": parse_fields(body, bindings)}

    container = serde_attrs(mark["attrs"])
    variants = []
    for item in split_items(body):
        variant = re.fullmatch(
            rf"(?:{ATTRIBUTE}\s*)*(\w+)(?:\s*\((.*)\)|\s*\{{(.*)\}})?",
            item,
            re.S,
        )
        if variant is None:
            raise ValueError(f"unsupported variant: {item}")
        name, payload, fields = variant.groups()
        entry = {"name": name}
        if payload is not None:
            entry["payload"] = shape(re.sub(
                r"\b\w+\b", lambda m: bindings.get(m.group(), m.group()), payload
            ))
        elif fields is not None or "tag" in container:
            entry["fields"] = parse_fields(fields or "", bindings, variant=True)
        variants.append(entry)
    return {"variants": variants, "serde": container}


def declarations(files: list[Path]) -> dict:
    index = {}
    for path in files:
        text = strip_line_comments(path.read_text())
        for mark in DECLARATION.finditer(text):
            index.setdefault(mark["name"], []).append((path, text, mark))
    return index


def collect_types(src: Path, routes: list[dict], wire_files: list[Path]) -> tuple[dict, dict, list]:
    dto_files = set((src / "dto").glob("*.rs"))
    local = declarations(sorted(src.rglob("*.rs")))
    shared = declarations(wire_files)
    dtos, enums, unparsed = {}, {}, []
    seen = {"string", "bool", "int", "float"}
    pending = deque(
        (name, str(path.relative_to(src)))
        for name, candidates in local.items()
        for path, _, mark in candidates
        if path in dto_files and not mark["params"] and mark["visibility"]
    )
    pending.extend(
        (route[key], route["handler"])
        for route in routes
        for key in ("request_body", "query", "response")
        if route.get(key)
    )
    while pending:
        ty, owner = pending.popleft()
        while wrapper := re.fullmatch(r"(?:opt\(|list\(|map\(string, )(.*)\)", ty):
            ty = wrapper[1]
        if ty in seen:
            continue
        seen.add(ty)
        generic = re.fullmatch(r"(\w+)<(.+)>", ty)
        name = generic[1] if generic else ty
        candidates = local.get(name) or shared.get(name, [])
        preferred = [entry for entry in candidates if entry[0] in dto_files]
        candidates = preferred or candidates
        if len(candidates) != 1:
            problem = "ambiguous declarations" if candidates else "no definition"
            unparsed.append(f"{owner} references `{ty}`: {problem}")
            continue
        path, text, mark = candidates[0]
        try:
            args = split_items(generic[2]) if generic else []
            definition = parse_declaration(text, mark, args)
        except ValueError as error:
            unparsed.append(f"{path.name}: {ty}: {error}")
            continue
        if mark["kind"] == "struct":
            dtos[ty] = definition
            fields = definition["fields"]
        else:
            enums[ty] = definition
            fields = [
                field for variant in definition["variants"] for field in variant.get("fields", [])
            ]
            pending.extend(
                (variant["payload"], f"{ty}.{variant['name']}")
                for variant in definition["variants"] if "payload" in variant
            )
        pending.extend((field["shape"], f"{ty}.{field['name']}") for field in fields)
    return dtos, enums, unparsed


def resolve_sdk(edge_root: Path, manifest_path: Path) -> tuple[Path, str]:
    command = ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(manifest_path)]
    try:
        result = subprocess.run(command, cwd=edge_root, check=True, capture_output=True, text=True)
    except subprocess.CalledProcessError as error:
        raise ValueError(
            f"cargo metadata failed for {manifest_path} (exit {error.returncode}): "
            f"{error.stderr.strip()}"
        ) from error
    except OSError as error:
        raise ValueError(f"could not run cargo metadata for {manifest_path}: {error}") from error

    metadata = json.loads(result.stdout)
    resolution = metadata["resolve"]
    root = next(node for node in resolution["nodes"] if node["id"] == resolution["root"])
    dependencies = {dep["pkg"] for dep in root["deps"]}
    sdk_packages = [
        package for package in metadata["packages"]
        if package["id"] in dependencies and package["name"] == "brain-db-sdk"
    ]
    if len(sdk_packages) != 1:
        raise ValueError(f"{manifest_path}: expected one resolved brain-db-sdk dependency")
    sdk = sdk_packages[0]
    return Path(sdk["manifest_path"]).parent, sdk["version"]


def edge_head(edge_root: Path) -> dict:
    def git(*args: str) -> str:
        command = ["git", "-C", str(edge_root), *args]
        try:
            result = subprocess.run(command, check=True, capture_output=True, text=True)
        except subprocess.CalledProcessError as error:
            raise ValueError(
                f"git {' '.join(args)} failed in brain-edge (exit {error.returncode}): "
                f"{error.stderr.strip()}"
            ) from error
        except OSError as error:
            raise ValueError(f"could not run git {' '.join(args)}: {error}") from error
        return result.stdout.strip()

    return {"commit": git("rev-parse", "HEAD"), "dirty": bool(git("status", "--porcelain"))}


def sdk_location(sdk_root: Path, edge_root: Path, version: str) -> str:
    """Names the SDK package without an absolute path: relative to the brain-edge root
    when it sits in the work tree, otherwise the registry coordinate."""
    if sdk_root.is_relative_to(edge_root.parent):
        return Path(os.path.relpath(sdk_root, edge_root)).as_posix()
    return f"registry:brain-db-sdk@{version}"


def regeneration_command(src: Path, manifest_path: Path, edge_root: Path) -> str:
    """The regeneration command as run from the brain-edge root."""
    command = ["python3", "tools/http_manifest.py", Path(os.path.relpath(src, edge_root)).as_posix()]
    if manifest_path != edge_root / "Cargo.toml":
        if not manifest_path.is_relative_to(edge_root.parent):
            raise ValueError(f"{manifest_path}: --manifest-path must lie inside the work tree")
        command += ["--manifest-path", Path(os.path.relpath(manifest_path, edge_root)).as_posix()]
    return " ".join(command)


def rust_tree_digest(root: Path, files: list[Path]) -> str:
    digest = hashlib.sha256()
    for path in files:
        digest.update(path.relative_to(root).as_posix().encode())
        digest.update(b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def collect(src: Path, manifest_path: Path | None = None) -> dict:
    src = src.resolve()
    edge_root = src.parent
    manifest_path = (manifest_path or edge_root / "Cargo.toml").resolve()
    sdk_root, sdk_version = resolve_sdk(edge_root, manifest_path)
    sdk_root = sdk_root.resolve()
    command = regeneration_command(src, manifest_path, edge_root)
    head = edge_head(edge_root)
    wire_files = sorted((sdk_root / "src" / "wire").rglob("*.rs"))
    if not wire_files:
        raise ValueError(f"{sdk_root}: no Rust sources found in src/wire")

    routes = parse_routes((src / "app" / "mod.rs").read_text())

    handlers: dict = {}
    for f in sorted((src / "app" / "handlers").glob("*.rs")):
        if f.stem == "mod":
            continue
        handlers.update(parse_handlers(f.read_text(), f.stem))

    unparsed = []
    for r in routes:
        sig = handlers.get(r["handler"])
        if sig is None:
            unparsed.append(f"route {r['method']} {r['path']}: handler {r['handler']} not found")
            continue
        r.update(sig)

    dtos, enums, type_errors = collect_types(src, routes, wire_files)
    unparsed.extend(type_errors)
    for route in routes:
        response = route.get("response")
        if response and response not in dtos and response not in enums:
            raise ValueError(f"{route['handler']}: cannot resolve response DTO `{response}`")

    return {
        "routes": sorted(routes, key=lambda r: (r["path"], r["method"])),
        "dtos": dtos,
        "enums": enums,
        "source": {
            "brain_edge": {
                "commit": head["commit"],
                "dirty": head["dirty"],
                "tree": src.relative_to(edge_root.parent).as_posix(),
                "rust_tree_sha256": rust_tree_digest(src, sorted(src.rglob("*.rs"))),
            },
            "brain_db_sdk": {
                "package_root": sdk_location(sdk_root, edge_root, sdk_version),
                "version": sdk_version,
                "wire_tree_sha256": rust_tree_digest(sdk_root, wire_files),
            },
            "command": command,
            "digest_method": "SHA-256 of ordered Rust paths relative to the hashed root, "
            "each followed by NUL and the raw SHA-256 of the file bytes",
        },
        "unparsed": unparsed,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Emit the brain-edge HTTP contract as JSON.")
    parser.add_argument("src", type=Path, help="brain-edge source directory")
    parser.add_argument("--manifest-path", type=Path, help="Cargo manifest (default: next to src)")
    args = parser.parse_args()
    try:
        manifest = collect(args.src, args.manifest_path)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(manifest, indent=1, sort_keys=True))
