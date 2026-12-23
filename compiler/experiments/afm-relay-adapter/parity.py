#!/usr/bin/env python3
"""Byte-for-byte output parity against the shipped compiler at the SAME SHA."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

parser = argparse.ArgumentParser()
parser.add_argument("--adapter", required=True, type=Path)
cli_options = parser.add_mutually_exclusive_group(required=True)
cli_options.add_argument("--cli", type=Path, help="matching relay-bin executable")
cli_options.add_argument("--cli-manifest", type=Path, help="matching DotSlash CLI manifest")
parser.add_argument("--output", required=True, type=Path)
args = parser.parse_args()
adapter = args.adapter.resolve()
cli = (args.cli_manifest or args.cli).resolve()
cli_command = ["dotslash", str(cli)] if args.cli_manifest else [str(cli)]
args.output.parent.mkdir(parents=True, exist_ok=True)
env = dict(os.environ, TEST="1", AFM_RELAY_VALIDATE_ONLY="1", RUST_DISABLE_DEVMETRICS="true")
GOOD = "const q = graphql`query DemoQuery { viewer { id name } }`;"

def setup(folder, cli_mode):
    (folder / "src").mkdir(parents=True)
    (folder / "mocks").mkdir()
    (folder / "src/Demo.ts").write_text(GOOD)
    (folder / "schema.graphql").write_text("type Query { viewer: User } type User { id: ID! name: String }")
    config = {"sources":{"src":"demo"},"excludes":["**/node_modules/**"],"noSourceControl":True,"projects":{"demo":{"schema":"schema.graphql","language":"typescript","extraArtifactsOutput":"mocks","persist":{"file":str(folder / "persisted.json"),"algorithm":"SHA256"}}}}
    if cli_mode:
        config["header"] = ["parity programmatic override"]
    (folder / "relay.config.json").write_text(json.dumps(config))

def snapshot(folder):
    paths = list((folder / "src").rglob("*.graphql.ts")) + list((folder / "mocks").glob("*.json")) + [folder / "persisted.json"]
    return {str(p.relative_to(folder)):p.read_bytes() for p in paths if p.exists()}

def run(folder, direct, validate=False, expected=0):
    config = str(folder / "relay.config.json")
    command = [str(adapter), config, "--extra-header", "parity programmatic override"] if direct else cli_command + [config, "--noWatchman", "--output", "quiet-with-errors"]
    if validate: command.append("--validate")
    result = subprocess.run(command, env=env, capture_output=True, timeout=30)
    assert result.returncode == expected, (command, result.returncode, result.stderr.decode()[-1500:])
    if direct:
        events = [json.loads(line) for line in result.stdout.splitlines()]
        terminal = [event for event in events if event["event"] == "finished"]
        assert len(terminal) == 1
        assert terminal[0]["outcome"] == ("Success" if expected == 0 else "Failure")
        if expected: assert any(event["event"] == "failed" for event in events)
    return result

records = []
with tempfile.TemporaryDirectory(prefix="relay-cli-parity-") as temporary:
    direct, legacy = (Path(temporary) / name for name in ("direct", "cli"))
    setup(direct, False); setup(legacy, True)
    def compare(stage, validate=False, expected=0):
        run(legacy, False, validate, expected); output = run(direct, True, validate, expected)
        left, right = snapshot(direct), snapshot(legacy)
        assert left == right, (stage, left.keys(), right.keys())
        records.append({"stage":stage,"exit":expected,"files":{p:hashlib.sha256(data).hexdigest() for p,data in left.items()}})
        if stage == "initial": (args.output.parent / "sample-events.jsonl").write_bytes(output.stdout)
        if stage == "invalid input": (args.output.parent / "sample-failure-events.jsonl").write_bytes(output.stdout)
    compare("initial")
    compare("no-op regeneration")
    compare("validation", validate=True)
    for folder in (direct, legacy):
        (folder / "src/Other.ts").write_text("const q = graphql`query OtherQuery { viewer { id } }`;")
    compare("source added")
    for folder in (direct, legacy): (folder / "src/Other.ts").unlink()
    compare("source removed")
    assert not (direct / "mocks/OtherQuery.json").exists()
    for folder in (direct, legacy): (folder / "src/Demo.ts").write_text("const q = graphql`query DemoQuery { missingField }`;")
    compare("invalid input", expected=1)
    for folder in (direct, legacy): (folder / "src/Demo.ts").write_text(GOOD)
    compare("recovered")
    compare("recovered validation", validate=True)
args.output.write_text(json.dumps({"adapter_sha256":hashlib.sha256(adapter.read_bytes()).hexdigest(),"cli_input_name":cli.name,"stages":records},indent=2)+"\n")
print(f"Passed {len(records)} CLI/library parity stages")
