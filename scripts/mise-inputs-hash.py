#!/usr/bin/env python3
"""Hash the part of mise.toml that the given tasks can build differently from.

CI cache keys for the wasm artifacts use this in place of hashing all of
mise.toml, so bumping cargo-nextest or editing an unrelated task doesn't throw
away a 5-12 minute build that every other job waits for.

    scripts/mise-inputs-hash.py build-runtime-shell build-coreutils

Hashed: everything outside [tools] and [tasks] (the toolchain pins in [vars]),
every tool not in UNUSED_TOOLS, and the named tasks with the tasks they depend
on or `mise run`. A new tool is hashed until it's listed below, so this can
only over-invalidate.
"""

import hashlib
import json
import re
import sys
import tomllib

# Tools that check, test or document, and never touch a built artifact.
UNUSED_TOOLS = {
    "actionlint",
    "shellcheck",
    "cargo:cargo-about",
    "cargo:cargo-all-features",
    "cargo:cargo-nextest",
    "cargo:mdbook",
    "cargo:mdbook-langtabs",
}


def inputs(config: dict, names: list[str]) -> dict:
    tasks = {}
    stack = list(names)
    while stack:
        name = stack.pop()
        if name in tasks:
            continue
        if name not in config["tasks"]:
            sys.exit(f"not a task in mise.toml: {name}")
        task = tasks[name] = config["tasks"][name]
        depends = task.get("depends", [])
        stack.extend([depends] if isinstance(depends, str) else depends)
        stack.extend(re.findall(r"^\s*mise run ([\w:-]+)", str(task.get("run", "")), re.M))
    return {
        **config,
        "tools": {k: v for k, v in config["tools"].items() if k not in UNUSED_TOOLS},
        "tasks": tasks,
    }


def main() -> None:
    if len(sys.argv) < 2:
        sys.exit("usage: mise-inputs-hash.py TASK...")
    with open("mise.toml", "rb") as f:
        config = tomllib.load(f)
    data = json.dumps(inputs(config, sys.argv[1:]), sort_keys=True)
    print(hashlib.sha256(data.encode()).hexdigest()[:16])


if __name__ == "__main__":
    main()
