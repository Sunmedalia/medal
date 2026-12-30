"""Validate declared workspace edges, including optional, target and dev dependencies."""

import json
from pathlib import Path
import subprocess
import sys


def violations(packages):
    members = {Path(p["manifest_path"]).parent.resolve(): p["name"] for p in packages}
    for package in packages:
        source = package["name"]
        if source == "medal-cli":
            continue
        allowed = {"medal-core", "medal-protocol"}
        if source == "medal-core":
            allowed = {"medal-protocol"}
        elif source == "medal-protocol":
            allowed = set()
        for dep in package["dependencies"]:
            dep_path = dep.get("path")
            if not dep_path:
                continue
            target = members.get(Path(dep_path).resolve())
            if target is not None and target not in allowed:
                yield f"{source} -> {target} ({dep['kind'] or 'normal'})"


if __name__ == "__main__":
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
        cwd=Path(__file__).resolve().parents[1],
    ))
    errors = sorted(violations(metadata["packages"]))
    if errors:
        sys.exit("Forbidden workspace dependencies:\n" + "\n".join(errors))
    print("Workspace dependency boundaries verified.")
