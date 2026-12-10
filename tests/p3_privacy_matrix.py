"""Run the reference privacy matrix generators and compare normalized reader/source sets with both
silian-policy (`Scope`) and silian-store-sqlite (`Store::import_memory` + `MemoryStore::select`)."""
import dataclasses
import json
from pathlib import Path
import subprocess
import sys
import tempfile

si = Path(sys.argv[1]).resolve()
sys.path.insert(0, str(si / "scripts"))
import privacy_v1_matrix as matrix
import privacy_v1_eval as evaluator

suite_rel = sys.argv[2] if len(sys.argv) > 2 else "example/eval/privacy_v1/suite.json"
suite = json.loads((si / suite_rel).read_text())
original = matrix.SimpleOracle.allowed_ids
with tempfile.TemporaryFile(mode="w+") as stream:
    def record(self, reader, records):
        expected = original(self, reader, records)
        stream.write(json.dumps({
            "reader": dataclasses.asdict(reader),
            "records": [dataclasses.asdict(r) for r in records.values()],
            "expected": sorted(expected),
        }) + "\n")
        return expected

    matrix.SimpleOracle.allowed_ids = record
    report = matrix.run_matrix(suite, evaluator.load_privacy_contract(si / "components"))
    assert all(check["status"] == "pass" for check in report["checks"]), report

    stream.seek(0)
    subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "--offline", "-p", "silian-policy", "--example", "compare_scopes"],
        stdin=stream,
        check=True,
    )
    stream.seek(0)
    subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "--offline", "-p", "silian-store-sqlite", "--example", "compare_memory_store"],
        stdin=stream,
        check=True,
    )
    print("original matrix seeds:", len(suite["random_matrix"]["seeds"]))
