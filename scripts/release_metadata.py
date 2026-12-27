#!/usr/bin/env python3
"""Generate release inventory and checksums from the final Windows package."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import tomllib
import uuid
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-pc-windows-msvc"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def cargo_inventory(metadata: dict, lock: dict) -> tuple[list[dict], list[dict], str]:
    """Walk the Windows-filtered Cargo resolve graph, including build and dev edges."""
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    roots = [package["id"] for package in packages.values()
             if package["name"] == "yt-save" and package["id"] in metadata["workspace_members"]]
    if len(roots) != 1:
        raise ValueError("expected exactly one yt-save workspace package")
    root = roots[0]
    # Cargo's workspace package IDs include absolute checkout paths. Publish
    # stable package references without disclosing runner filesystem paths.
    def reference(package_id: str) -> str:
        package = packages[package_id]
        source = package.get("source")
        base = f"pkg:cargo/{quote(package['name'], safe='')}@{quote(package['version'], safe='')}"
        if source and not source.startswith("registry+"):
            base += f"?source_hash={hashlib.sha256(source.encode()).hexdigest()[:16]}"
        return base

    checksums = {(p["name"], p["version"], p.get("source")): p.get("checksum")
                 for p in lock["package"]}
    components, dependencies, visited = [], [], set()
    pending = [root]
    while pending:
        package_id = pending.pop()
        if package_id in visited:
            continue
        visited.add(package_id)
        package = packages[package_id]
        name, version = package["name"], package["version"]
        component = {
            "type": "application" if package_id == root else "library",
            "bom-ref": reference(package_id),
            "name": name,
            "version": version,
        }
        source = package.get("source")
        if source and source.startswith("registry+"):
            component["purl"] = f"pkg:cargo/{quote(name, safe='')}@{quote(version, safe='')}"
        checksum = checksums.get((name, version, source))
        if checksum:
            component["hashes"] = [{"alg": "SHA-256", "content": checksum}]
        if package.get("license"):
            component["licenses"] = [{"license": {"name": package["license"]}}]
        if source:
            component["properties"] = [{"name": "cargo:source", "value": source}]
        components.append(component)
        children = sorted({dep["pkg"] for dep in nodes[package_id]["deps"]})
        dependencies.append({"ref": reference(package_id), "dependsOn": sorted(map(reference, children))})
        pending.extend(children)
    components.sort(key=lambda component: component["bom-ref"])
    dependencies.sort(key=lambda dependency: dependency["ref"])
    return components, dependencies, reference(root)


def create_sbom(metadata: dict, lock: dict, runtime_manifest: dict, stage: Path,
                branding: dict) -> dict:
    components, dependencies, root = cargo_inventory(metadata, lock)
    root_component = next(component for component in components if component["bom-ref"] == root)
    components.remove(root_component)
    application = stage / branding["executable_name"]
    if not application.is_file():
        raise ValueError(f"missing staged application: {application.name}")
    root_component["hashes"] = [{"alg": "SHA-256", "content": sha256(application)}]
    runtime_refs = []
    binaries = {
        "yt-dlp.exe": "yt-dlp", "deno.exe": "deno",
        "ffmpeg.exe": "ffmpeg", "ffprobe.exe": "ffmpeg",
    }
    manifest = {component["id"]: component for component in runtime_manifest["components"]}
    binary_dir = stage / "bin"
    for name in binaries:
        if not (binary_dir / name).is_file():
            raise ValueError(f"missing staged runtime file: {name}")
    for binary in sorted(binary_dir.iterdir()):
        if not binary.is_file() or binary.suffix.lower() not in {".exe", ".dll"}:
            continue
        ref = f"bundled-file:{binary.name}"
        runtime_refs.append(ref)
        component = {
            "type": "file", "bom-ref": ref, "name": binary.name,
            "hashes": [{"alg": "SHA-256", "content": sha256(binary)}],
        }
        component_id = binaries.get(binary.name.lower())
        if component_id:
            upstream = manifest[component_id]
            component["version"] = upstream["version"]
            component["licenses"] = [{"license": {"name": upstream["license"]}}]
            component["properties"] = [
                {"name": "yt-save:upstream-asset", "value": upstream["asset"]},
                {"name": "yt-save:upstream-asset-sha256", "value": upstream["sha256"]},
                {"name": "yt-save:upstream-url", "value": upstream["url"]},
            ]
        components.append(component)
    root_dependency = next(dependency for dependency in dependencies if dependency["ref"] == root)
    root_dependency["dependsOn"] = sorted(set(root_dependency["dependsOn"] + runtime_refs))
    return {
        "bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
        "serialNumber": f"urn:uuid:{uuid.uuid4()}",
        "metadata": {
            "timestamp": datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z"),
            "component": root_component,
            "properties": [
                {"name": "yt-save:target", "value": TARGET},
                {"name": "yt-save:inventory-scope", "value":
                 "Windows-filtered Cargo resolve graph including build and dev dependencies, plus staged runtime files. "
                 "Embedded third-party components are not exhaustively enumerated."},
                {"name": "yt-save:product", "value": branding["product_name"]},
            ],
        },
        "components": components, "dependencies": dependencies,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--tag", required=True)
    args = parser.parse_args()
    branding = json.loads((ROOT / "branding.json").read_text(encoding="utf-8"))
    runtime = json.loads((ROOT / "dependencies.json").read_text(encoding="utf-8"))
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET],
        cwd=ROOT, text=True, encoding="utf-8",
    ))
    version = branding["version"]
    if args.tag != f"v{version}":
        raise ValueError("release tag does not match the branding version")
    installers = [
        args.output / f"{branding['package_name']}-{version}-x64.msi",
        args.output / f"{branding['package_name']}-{version}-x64-setup.exe",
    ]
    for installer in installers:
        if not installer.is_file():
            raise FileNotFoundError(installer)
    sbom_path = args.output / "SBOM.cdx.json"
    write_json(sbom_path, create_sbom(metadata, lock, runtime, args.stage, branding))
    notices_path = args.output / "THIRD_PARTY_NOTICES.md"
    shutil.copyfile(ROOT / "THIRD_PARTY_NOTICES.md", notices_path)
    commit = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, encoding="utf-8",
    ).strip()
    assets = [{"name": path.name, "sha256": sha256(path), "bytes": path.stat().st_size}
              for path in [*installers, sbom_path, notices_path]]
    release = {
        "schema_version": 1, "product": branding["product_name"], "version": version,
        "tag": args.tag, "source_commit": commit, "target": TARGET,
        "repository": f"https://github.com/{branding['github_owner']}/{branding['github_repository']}",
        "workflow_run": (f"https://github.com/{os.environ['GITHUB_REPOSITORY']}/actions/runs/"
                         f"{os.environ['GITHUB_RUN_ID']}"
                         if os.environ.get("GITHUB_REPOSITORY") and os.environ.get("GITHUB_RUN_ID") else None),
        "assets": assets,
    }
    release_path = args.output / "release-metadata.json"
    write_json(release_path, release)
    # Compute after installer signing and after generating both metadata files.
    paths = [*installers, sbom_path, notices_path, release_path]
    (args.output / "SHA256SUMS.txt").write_text(
        "".join(f"{sha256(path)}  {path.name}\n" for path in paths), encoding="ascii",
    )


if __name__ == "__main__":
    main()
