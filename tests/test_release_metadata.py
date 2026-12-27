import importlib.util
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "release_metadata", Path(__file__).resolve().parents[1] / "scripts" / "release_metadata.py"
)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ReleaseMetadataTests(unittest.TestCase):
    def test_inventory_includes_graph_and_actual_staged_file_hashes(self):
        metadata = {
            "workspace_members": ["app"],
            "packages": [
                {"id": "app", "name": "yt-save", "version": "1.0.0", "source": None},
                {"id": "dep", "name": "example", "version": "2.0.0",
                 "source": "registry+example", "license": "MIT"},
            ],
            "resolve": {"nodes": [
                {"id": "app", "deps": [{"pkg": "dep"}]},
                {"id": "dep", "deps": []},
            ]},
        }
        lock = {"package": [
            {"name": "example", "version": "2.0.0", "source": "registry+example",
             "checksum": "a" * 64},
        ]}
        runtime = {"components": [
            {"id": name, "version": "1", "license": "test", "asset": "archive",
             "sha256": "b" * 64, "url": "https://example.test/archive"}
            for name in ("yt-dlp", "deno", "ffmpeg")
        ]}
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory)
            (stage / "bin").mkdir()
            (stage / "yt-save.exe").write_bytes(b"application")
            for name in ("yt-dlp.exe", "deno.exe", "ffmpeg.exe", "ffprobe.exe", "codec.dll"):
                (stage / "bin" / name).write_bytes(name.encode())
            branding = {"product_name": "Test", "executable_name": "yt-save.exe"}
            sbom = MODULE.create_sbom(metadata, lock, runtime, stage, branding)
            refs = {c["bom-ref"]: c for c in sbom["components"]}
            self.assertEqual(refs["pkg:cargo/example@2.0.0"]["hashes"][0]["content"], "a" * 64)
            self.assertEqual(refs["bundled-file:codec.dll"]["hashes"][0]["content"],
                             MODULE.sha256(stage / "bin" / "codec.dll"))
            root = next(d for d in sbom["dependencies"] if d["ref"] == "pkg:cargo/yt-save@1.0.0")
            self.assertIn("bundled-file:ffprobe.exe", root["dependsOn"])
            (stage / "bin" / "deno.exe").unlink()
            with self.assertRaises(ValueError):
                MODULE.create_sbom(metadata, lock, runtime, stage, branding)


if __name__ == "__main__":
    unittest.main()
