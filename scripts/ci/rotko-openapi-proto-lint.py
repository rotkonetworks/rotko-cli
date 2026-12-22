#!/usr/bin/env python3
"""rotko-openapi-proto-lint: keep rotko-client proto definitions in sync with the
Rotko Cloud OpenAPI spec and verify the committed generated code is fresh.

Conventions follow the repo family's drift checks:
  * terp-rs      scripts/gen/proto/vendor-terp-protos.sh --check   (exit 1 on drift)
  * akash-deploy-rs  just sync-protos-check / just gen-check       (regenerate, then
                     fail if committed generated output changed)
  * o-line       proto/cmd/openapi2proto                           (OpenAPI 3.x -> proto3)

Checks
  1. Every OpenAPI component schema (object) has a proto message, and every
     property exists with a compatible proto type (string/uuid/date-time -> string,
     integer -> int32/int64/uint*, number -> double/float, boolean -> bool,
     array -> repeated, $ref -> message of that name).
  2. Requiredness: OpenAPI `required` properties must not be proto `optional`;
     nullable properties (type [..., "null"]) must be proto `optional`.
  3. Enums: the proto field must carry `// enum: a, b, ...` listing exactly the
     OpenAPI enum values (type-stability of string enums).
  4. Endpoints: every OpenAPI operation's JSON request body and success response
     schema must resolve to a proto message (inline objects map to the page /
     result messages below). Operations the spec leaves untyped are reported.
  5. Freshness: `rotko-proto-gen` is re-run in a scratch copy and must reproduce
     src/gen/rotko.v1.rs, src/gen/mod.rs and proto/rotko.v1.pb byte-for-byte.

Usage
  scripts/ci/rotko-openapi-proto-lint.py                  # fetch live spec
  scripts/ci/rotko-openapi-proto-lint.py --fixture FILE   # offline, local spec
  scripts/ci/rotko-openapi-proto-lint.py --skip-regen     # schema checks only
  scripts/ci/rotko-openapi-proto-lint.py --save-fixture F # save fetched spec

Exit codes: 0 in sync / 1 drift, stale generated code, or fetch failure / 2 usage.
"""
import argparse
import difflib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CRATE = os.path.join(ROOT, "rotko-client")
PROTO = os.path.join(CRATE, "proto", "rotko", "v1", "cloud.proto")
DEFAULT_URL = "https://api.rotko.net/v1/openapi.json"

# OpenAPI component schema -> proto message (when names differ).
SCHEMA_TO_MESSAGE = {"Error": "ErrorBody"}

# Inline (anonymous) response objects -> proto message, keyed by shape.
INLINE_OBJECT_MESSAGES = {
    ("items", "next_page"): {
        "Instance": "InstancePage",
        "Snapshot": "SnapshotPage",
        "Disk": "DiskPage",
        "SshKey": "SshKeyPage",
        "Image": "ImagePage",
        "Vpc": "VpcPage",
    },
    ("ok", "refunded_usd"): "DeleteResult",
    ("ok",): "DeleteResult",
}

SCALARS = {
    "string": {"string"},
    "integer": {"int32", "int64", "uint32", "uint64", "sint32", "sint64", "fixed32", "fixed64"},
    "number": {"double", "float"},
    "boolean": {"bool"},
}


def die(msg, code=1):
    print("rotko-openapi-proto-lint: " + msg, file=sys.stderr)
    sys.exit(code)


# ---------------------------------------------------------------- proto parse
FIELD_RE = re.compile(
    r"^(?:(optional|repeated)\s+)?([\w.]+)\s+(\w+)\s*=\s*(\d+)\s*(?:\[[^\]]*\])?\s*;\s*(?://\s*(.*))?$"
)
ENUM_COMMENT_RE = re.compile(r"enum:\s*([^;]+)")


def parse_proto(path):
    messages, enums = {}, {}
    stack = []
    pending_comments = []
    with open(path, encoding="utf-8") as fh:
        for lineno, raw in enumerate(fh, 1):
            line = raw.strip()
            if not line:
                pending_comments = []
                continue
            if line.startswith("//"):
                pending_comments.append(line[2:].strip())
                continue
            code, _, trailing = line.partition("//")
            code = code.strip()
            m = re.match(r"^message\s+(\w+)\s*\{", code)
            if m:
                name = m.group(1)
                messages[name] = {"fields": {}, "line": lineno}
                stack.append(("message", name))
                pending_comments = []
                continue
            m = re.match(r"^enum\s+(\w+)\s*\{", code)
            if m:
                enums[m.group(1)] = []
                stack.append(("enum", m.group(1)))
                pending_comments = []
                continue
            if code.startswith("}"):
                if stack:
                    stack.pop()
                pending_comments = []
                continue
            if stack and stack[-1][0] == "enum":
                m = re.match(r"^(\w+)\s*=", code)
                if m:
                    enums[stack[-1][1]].append(m.group(1))
                continue
            if stack and stack[-1][0] == "message" and len([s for s in stack if s[0] == "message"]) == 1:
                m = FIELD_RE.match(code + (" // " + trailing.strip() if trailing.strip() else ""))
                if m:
                    label, ftype, fname, tag, comment = m.groups()
                    comments = " ".join(pending_comments + ([trailing.strip()] if trailing.strip() else []))
                    em = ENUM_COMMENT_RE.search(comments)
                    enum_vals = None
                    if em:
                        enum_vals = [v.strip() for v in em.group(1).split(",") if v.strip()]
                    messages[stack[-1][1]]["fields"][fname] = {
                        "type": ftype,
                        "label": label or "",
                        "tag": int(tag),
                        "enum": enum_vals,
                        "line": lineno,
                    }
            pending_comments = []
    return messages, enums


# -------------------------------------------------------------- openapi utils
def resolve_ref(spec, node):
    seen = 0
    while isinstance(node, dict) and "$ref" in node and seen < 20:
        ref = node["$ref"]
        if not ref.startswith("#/"):
            return node
        cur = spec
        for part in ref[2:].split("/"):
            cur = cur[part.replace("~1", "/").replace("~0", "~")]
        node = cur
        seen += 1
    return node


def ref_name(node):
    if isinstance(node, dict) and "$ref" in node:
        return node["$ref"].rsplit("/", 1)[-1]
    return None


def norm_types(schema):
    t = schema.get("type")
    if t is None:
        return [], False
    if isinstance(t, list):
        return [x for x in t if x != "null"], "null" in t
    return [t], False


def message_for_schema(name):
    return SCHEMA_TO_MESSAGE.get(name, name)


def inline_message(spec, schema):
    props = schema.get("properties", {})
    keys = tuple(sorted(props.keys()))
    for shape, target in INLINE_OBJECT_MESSAGES.items():
        if keys == tuple(sorted(shape)):
            if isinstance(target, dict):
                items = props.get("items", {})
                item_ref = ref_name(items.get("items", {}))
                return target.get(item_ref)
            return target
    return None


# ------------------------------------------------------------------- checks
def check_object(spec, schema_label, schema, msg_name, messages, enums, problems):
    msg = messages.get(msg_name)
    if msg is None:
        problems.append("%s: no proto message '%s' in cloud.proto" % (schema_label, msg_name))
        return
    required = set(schema.get("required", []) or [])
    props = schema.get("properties", {}) or {}
    for pname, pschema in props.items():
        field = msg["fields"].get(pname)
        if field is None:
            problems.append(
                "%s.%s: missing in proto message %s (cloud.proto:%d)"
                % (schema_label, pname, msg_name, msg["line"])
            )
            continue
        where = "%s.%s -> %s.%s (cloud.proto:%d)" % (schema_label, pname, msg_name, pname, field["line"])
        rname = ref_name(pschema)
        resolved = resolve_ref(spec, pschema)
        nullable = False
        if rname:
            target = message_for_schema(rname)
            rtypes, _ = norm_types(resolved)
            if resolved.get("type") == "object" or "properties" in resolved:
                if field["type"].split(".")[-1] != target:
                    problems.append("%s: type mismatch, OpenAPI $ref %s expects message %s, proto has %s"
                                    % (where, rname, target, field["type"]))
            elif "string" in rtypes:
                if field["type"] != "string":
                    problems.append("%s: type mismatch, OpenAPI %s (string) expects proto string, proto has %s"
                                    % (where, rname, field["type"]))
        else:
            types, nullable = norm_types(resolved)
            if not types:
                pass
            elif types[0] == "array":
                if field["label"] != "repeated":
                    problems.append("%s: OpenAPI array expects proto repeated, proto label is '%s'"
                                    % (where, field["label"] or "singular"))
                items = resolved.get("items", {})
                iref = ref_name(items)
                if iref:
                    target = message_for_schema(iref)
                    if field["type"].split(".")[-1] != target and field["type"] != "string":
                        problems.append("%s: array item $ref %s expects %s, proto has %s"
                                        % (where, iref, target, field["type"]))
                else:
                    itypes, _ = norm_types(resolve_ref(spec, items))
                    if itypes and field["type"] not in SCALARS.get(itypes[0], set()):
                        problems.append("%s: array item type %s incompatible with proto %s"
                                        % (where, itypes[0], field["type"]))
            elif types[0] == "object":
                if field["type"] in SCALARS["string"] or field["type"] in sum(SCALARS.values(), set()):
                    problems.append("%s: OpenAPI object cannot map to scalar proto %s" % (where, field["type"]))
            else:
                allowed = SCALARS.get(types[0])
                if allowed is not None and field["type"] not in allowed:
                    problems.append("%s: type mismatch, OpenAPI %s%s expects proto %s, proto has %s"
                                    % (where, types[0],
                                       ("/" + resolved["format"]) if resolved.get("format") else "",
                                       "/".join(sorted(allowed)), field["type"]))
        if pname in required and field["label"] == "optional":
            problems.append("%s: requiredness mismatch, OpenAPI marks it required but proto field is optional" % where)
        if nullable and field["label"] != "optional":
            problems.append("%s: requiredness mismatch, OpenAPI allows null but proto field is not optional" % where)
        enum_vals = resolved.get("enum")
        if enum_vals:
            want = sorted(str(v) for v in enum_vals)
            have = field["enum"]
            if have is None and field["type"] in enums:
                have = enums[field["type"]]
            if have is None:
                problems.append("%s: enum not recorded; add '// enum: %s' on the proto field" % (where, ", ".join(enum_vals)))
            elif sorted(have) != want:
                problems.append("%s: enum drift, OpenAPI %s vs proto %s" % (where, want, sorted(have)))
    for fname in msg["fields"]:
        if fname not in props:
            print("note: %s.%s has no counterpart in OpenAPI schema %s (client-side or extension field)"
                  % (msg_name, fname, schema_label))


def op_schema_message(spec, schema, messages):
    if schema is None:
        return None, "untyped"
    rname = ref_name(schema)
    if rname:
        return message_for_schema(rname), "ref"
    resolved = resolve_ref(spec, schema)
    types, _ = norm_types(resolved)
    if resolved.get("type") == "array" or "array" in types:
        return None, "array"
    if "properties" in resolved:
        m = inline_message(spec, resolved)
        return m, "inline" if m else "inline-unmapped"
    return None, "scalar"


def check_endpoints(spec, messages, problems):
    untyped = []
    checked = 0
    for path, ops in sorted(spec.get("paths", {}).items()):
        for method, op in sorted(ops.items()):
            if method.lower() not in ("get", "post", "put", "patch", "delete"):
                continue
            label = "%s %s" % (method.upper(), path)
            body = (op.get("requestBody") or {}).get("content", {})
            for ctype, media in body.items():
                if "json" not in ctype:
                    continue
                m, kind = op_schema_message(spec, media.get("schema"), messages)
                if kind in ("inline-unmapped",) or (m and m not in messages):
                    problems.append("%s request: no proto message for body schema (%s)" % (label, m or kind))
                elif m:
                    checked += 1
            for code, resp in sorted((op.get("responses") or {}).items()):
                if not str(code).startswith("2"):
                    continue
                resp = resolve_ref(spec, resp)
                content = resp.get("content") or {}
                json_media = [v for k, v in content.items() if "json" in k]
                if not json_media:
                    untyped.append("%s -> %s (no JSON body)" % (label, code))
                    continue
                m, kind = op_schema_message(spec, json_media[0].get("schema"), messages)
                if kind == "untyped":
                    untyped.append("%s -> %s (untyped)" % (label, code))
                elif kind == "inline-unmapped" or (m and m not in messages):
                    problems.append("%s -> %s response: no proto message for inline schema (%s)" % (label, code, m or kind))
                elif m:
                    checked += 1
    return checked, untyped


def regen_check(problems):
    tmp = tempfile.mkdtemp(prefix="rotko-proto-lint-")
    try:
        for fname in ("Cargo.toml", "Cargo.lock"):
            src_f = os.path.join(ROOT, fname)
            if os.path.exists(src_f):
                shutil.copy2(src_f, os.path.join(tmp, fname))
        src_dir = os.path.join(ROOT, "src")
        if os.path.isdir(src_dir):
            shutil.copytree(src_dir, os.path.join(tmp, "src"))
        dst = os.path.join(tmp, "rotko-client")
        shutil.copytree(CRATE, dst, ignore=shutil.ignore_patterns("target"))
        env = dict(os.environ)
        if not shutil.which("protoc", path=env.get("PATH", "")):
            for cand in ("/opt/homebrew/bin", "/usr/local/bin"):
                if os.path.exists(os.path.join(cand, "protoc")):
                    env["PATH"] = cand + os.pathsep + env.get("PATH", "")
                    break
        cmd = ["cargo", "run", "--quiet", "--offline", "--locked",
               "--manifest-path", os.path.join(dst, "Cargo.toml"),
               "--features", "proto-gen", "--bin", "rotko-proto-gen"]
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
        if proc.returncode != 0:
            cmd.remove("--offline")
            proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
        if proc.returncode != 0:
            problems.append("rotko-proto-gen failed:\n" + proc.stderr.strip())
            return
        for rel in ("src/gen/rotko.v1.rs", "src/gen/mod.rs", "proto/rotko.v1.pb"):
            a = os.path.join(CRATE, rel)
            b = os.path.join(dst, rel)
            if not os.path.exists(b):
                problems.append("regeneration did not produce rotko-client/%s" % rel)
                continue
            ab, bb = open(a, "rb").read(), open(b, "rb").read()
            if ab != bb:
                if rel.endswith(".pb"):
                    problems.append("stale generated descriptor rotko-client/%s differs from rotko-proto-gen output" % rel)
                else:
                    diff = difflib.unified_diff(ab.decode().splitlines(), bb.decode().splitlines(),
                                                "committed rotko-client/" + rel, "regenerated " + rel, lineterm="")
                    problems.append("stale generated code rotko-client/%s:\n%s" % (rel, "\n".join(diff)))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="Lint rotko-client proto definitions against the Rotko OpenAPI spec.")
    ap.add_argument("--fixture", help="local OpenAPI JSON file instead of fetching the live spec")
    ap.add_argument("--url", default=DEFAULT_URL)
    ap.add_argument("--save-fixture", help="write the fetched spec to this path")
    ap.add_argument("--skip-regen", action="store_true", help="skip the rotko-proto-gen freshness check")
    args = ap.parse_args()

    if args.fixture:
        with open(args.fixture, encoding="utf-8") as fh:
            spec = json.load(fh)
        source = args.fixture
    else:
        try:
            req = urllib.request.Request(args.url, headers={"User-Agent": "rotko-openapi-proto-lint"})
            with urllib.request.urlopen(req, timeout=30) as resp:
                raw = resp.read()
            spec = json.loads(raw)
        except Exception as exc:  # noqa: BLE001
            die("could not fetch %s: %s (use --fixture for offline runs)" % (args.url, exc))
        source = args.url
        if args.save_fixture:
            with open(args.save_fixture, "wb") as fh:
                fh.write(raw)

    messages, enums = parse_proto(PROTO)
    problems = []
    schemas = spec.get("components", {}).get("schemas", {})
    n_obj = 0
    for name, schema in sorted(schemas.items()):
        schema = resolve_ref(spec, schema)
        if schema.get("type") == "object" or "properties" in schema:
            n_obj += 1
            check_object(spec, name, schema, message_for_schema(name), messages, enums, problems)
    checked_ops, untyped = check_endpoints(spec, messages, problems)
    if not args.skip_regen:
        regen_check(problems)

    print("spec: %s (openapi %s, %s %s)" % (source, spec.get("openapi"), spec.get("info", {}).get("title"),
                                           spec.get("info", {}).get("version")))
    print("checked: %d object schemas, %d typed request/response bindings, %d proto messages"
          % (n_obj, checked_ops, len(messages)))
    for u in untyped:
        print("note: endpoint left untyped by the spec: " + u)
    if problems:
        print("")
        print("rotko proto drift: %d problem(s)" % len(problems), file=sys.stderr)
        for p in problems:
            print("  - " + p, file=sys.stderr)
        sys.exit(1)
    print("ok: rotko-client proto definitions are in sync and type-stable with the OpenAPI spec"
          + ("" if args.skip_regen else ", and generated code is fresh"))


if __name__ == "__main__":
    main()
