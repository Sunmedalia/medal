"""Validate declared workspace edges, including optional, target, build and dev dependencies."""

import json
from pathlib import Path
import subprocess
import sys


def violations(packages):
    members = {Path(p["manifest_path"]).parent.resolve(): p["name"] for p in packages}
    member_names = set(members.values())
    for package in packages:
        source = package["name"]
        if source == "medal-cli":
            continue
        allowed = {"medal-core", "medal-protocol"}
        if source == "medal-bootstrap":
            allowed.update({"medal-app", "medal-provider", "medal-store", "medal-tools", "medal-sandbox"})
        elif source == "medal-core":
            allowed = {"medal-protocol"}
        elif source == "medal-protocol":
            allowed = set()
        for dep in package["dependencies"]:
            dep_path = dep.get("path")
            if dep_path:
                target = members.get(Path(dep_path).resolve())
            elif dep["name"] in member_names:
                target = dep["name"]
            else:
                target = None
            if target is not None and target != source and target not in allowed:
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
