"""Unit tests for the pinned multi-language AtlasCodeShard corpus builder."""
from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "hermes-playbox-backend"))

from playbox_atlas.code_shard import AtlasCodeRepoSpec, AtlasCodeShardSpec, build_atlas_code_shard  # noqa: E402


def write_repo(root: Path, name: str, files: dict[str, str]) -> Path:
    repo = root / f"{name}-abcdef123456"
    repo.mkdir()
    (repo / ".complete").write_text("ok")
    for rel, text in files.items():
        p = repo / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
    return repo


class AtlasCodeShardTests(unittest.TestCase):
    def test_disjoint_multilanguage_build_and_arrow_extraction(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            write_repo(root, "tsrepo", {
                "src/eval.ts": "export const alphaThing = (x: number) => x + 1\nexport interface BetaThing { x: number }\n",
                "src/train.ts": "export const trainThing = (x: number) => x * 2\n",
            })
            write_repo(root, "gorepo", {
                "eval.go": "package x\nfunc GoThing() int { return 1 }\ntype GoType struct{}\n",
                "train.go": "package x\nfunc GoTrain() int { return 2 }\n",
            })
            spec = AtlasCodeShardSpec(schema="test", repos=(
                AtlasCodeRepoSpec("tsrepo", "example/tsrepo", "typescript", "abcdef123456"),
                AtlasCodeRepoSpec("gorepo", "example/gorepo", "go", "abcdef123456"),
            ))
            build = build_atlas_code_shard(spec, root, files_per_repo=2, cluster_triple_cap=8)
            self.assertEqual(build.metadata["repos_used"], 2)
            self.assertEqual(build.metadata["train_eval_file_overlap"], [])
            self.assertEqual(len(build.queries), 4)
            self.assertTrue(any("alphaThing" in q["entity"] or "GoThing" in q["entity"] for q in build.queries))
            self.assertTrue(all("repo" in x and "language" in x and "kind" in x for x in build.train_examples))
            path_rows = [q for q in build.queries if q["kind"] == "path"]
            self.assertTrue(all(q["expect"] == q["entity"].split("::", 1)[0] and q["prefix"] == "" for q in path_rows))

    def test_manifest_rejects_duplicate_logical_repo_names(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "shard.json"
            p.write_text(json.dumps({
                "schema": "test",
                "repos": [
                    {"name": "uuid", "github": "uuidjs/uuid", "language": "javascript", "commit": "a" * 40},
                    {"name": "uuid", "github": "google/uuid", "language": "go", "commit": "b" * 40},
                ],
            }))
            with self.assertRaises(ValueError):
                AtlasCodeShardSpec.load(p)


if __name__ == "__main__":
    unittest.main()
