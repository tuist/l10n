#!/usr/bin/env python3
"""Import a provenance-bound Cargo resolution; compilation belongs to Struo.

Struo 1.0.0 requires explicit snapshots for registry resolution. Cargo vendor,
metadata and tree only prepare sources/selection; no Cargo build is invoked.
Run from the repository root. --clear removes temporary manifest targets.
"""

import argparse
import json
import pathlib
import re
import subprocess
import tomllib


def capture(*args):
    return subprocess.check_output(args, text=True)


def selected_metadata(platform):
    metadata = json.loads(capture(
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--filter-platform", platform,
    ))
    # Cargo metadata unifies features across host and target. Preserve Cargo's
    # actual per-platform/build-dependency feature selections in the snapshot.
    tree = capture(
        "cargo", "tree", "--locked", "--workspace", "--edges", "normal,build,dev",
        "--prefix", "indent", "--charset", "ascii", "--format", "{p}|{f}",
        "--target", platform,
    )
    versions = {p["id"]: p["name"] + "@" + p["version"] for p in metadata["packages"]}
    features, edges, host_features, host_edges = {}, set(), {}, set()
    ancestors, host_context, sections = [], [], []
    for line in tree.splitlines():
        item = line.lstrip("|`- ")
        depth = (len(line) - len(item)) // 4
        if item in ("[build-dependencies]", "[dev-dependencies]"):
            sections = sections[:depth] + [item]
            continue
        package, separator, flags = item.partition("|")
        words = package.split(" ")
        if not separator or len(words) < 2:
            continue
        flags = flags.removesuffix(" (*)")
        key = words[0] + "@" + words[1].removeprefix("v")
        ancestors = ancestors[:depth] + [key]
        host = len(words) > 2 and words[2] == "(proc-macro)"
        if depth:
            edge = (ancestors[depth - 1], key)
            edges.add(edge)
            host = host or host_context[depth - 1] or (
                len(sections) >= depth and sections[depth - 1] == "[build-dependencies]"
            )
            if host:
                host_edges.add(edge)
        host_context = host_context[:depth] + [host]
        sections = sections[:depth]
        features.setdefault(key, set()).update(filter(None, flags.split(",")))
        if host:
            host_features.setdefault(key, set()).update(filter(None, flags.split(",")))
    for node in metadata["resolve"]["nodes"]:
        key = versions[node["id"]]
        node["features"] = sorted(features.get(key, []))
        node["deps"] = [d for d in node["deps"] if (key, versions[d["pkg"]]) in edges]
        if key in host_features:
            node["struo_host"] = {
                "features": sorted(host_features[key]),
                "deps": [d for d in node["deps"] if (key, versions[d["pkg"]]) in host_edges],
            }
    metadata["packages"] = [p for p in metadata["packages"] if versions[p["id"]] in features]
    return metadata


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", help="Rust target triple (defaults to compiler host)")
    parser.add_argument("--version", help="L10N_VERSION (defaults to Cargo package version)")
    parser.add_argument("--clear", action="store_true", help="Remove the generated manifest block")
    args = parser.parse_args()
    manifest = pathlib.Path("struo.toml")
    marker = "# l10n generated targets start\n"
    original = manifest.read_text().split(marker, 1)[0]
    if args.clear:
        manifest.write_text(original)
        return
    package = tomllib.loads(pathlib.Path("Cargo.toml").read_text())["package"]
    version = args.version or package["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?", version):
        parser.error("--version must be a semantic version")
    if args.target and not re.fullmatch(r"[A-Za-z0-9_.-]+", args.target):
        parser.error("--target must be a Rust target triple")
    host = next(line.split(": ", 1)[1] for line in capture("rustc", "-vV").splitlines()
                if line.startswith("host: "))
    root = pathlib.Path(".struo-rust")
    root.mkdir(exist_ok=True)
    subprocess.run(["cargo", "vendor", "--locked", "--versioned-dirs", str(root / "vendor")],
                   check=True, stdout=subprocess.DEVNULL)
    target = args.target or ""
    inputs = {name: pathlib.Path(name).read_bytes().decode() for name in ("Cargo.toml", "Cargo.lock")}
    host_metadata = selected_metadata(host)
    target_metadata = selected_metadata(target) if target and target != host else host_metadata
    for is_host, metadata, name in (
        (False, target_metadata, "metadata.json"),
        (True, host_metadata, "host-metadata.json"),
    ):
        snapshot = dict(metadata)
        snapshot["struo_snapshot"] = {
            "inputs": inputs,
            "selection": {
                "features": [], "all_features": False, "no_default_features": False,
                "target": target, "host": is_host,
                "host_triple": host if is_host or not target else "",
            },
        }
        (root / name).write_text(json.dumps(snapshot))
    quote = json.dumps
    flags = ["-C", "opt-level=3", "-C", "codegen-units=1"] if target else []
    graph = [
        '# Generated by scripts/prepare-graph.py. Do not edit.',
        '[[target]]', 'name = "cargo_dependencies"', 'kind = "cargo_dependencies"',
        'srcs = ["Cargo.toml", "Cargo.lock", ".struo-rust/metadata.json", ".struo-rust/host-metadata.json"]',
        '[target.attrs]', 'manifest = "Cargo.toml"', 'lockfile = "Cargo.lock"',
        'vendor_dir = ".struo-rust/vendor"',
        'metadata_file = ".struo-rust/metadata.json"',
        'host_metadata_file = ".struo-rust/host-metadata.json"',
        f'dep_rustc_flags = {quote(flags)}',
    ]
    if target:
        graph.append(f'target = {quote(target)}')

    def crate(name, kind, crate_root, sources, binary=False):
        graph.extend([
            '', '[[target]]', f'name = {quote(name)}', f'kind = {quote(kind)}',
            'deps = ["cargo_dependencies"]', f'srcs = {quote(sources)}',
        ])
        if binary:
            graph.extend(['[target.dependencies]', 'bin_deps = ["l10n"]'])
        graph.extend([
            '[target.attrs]', f'crate_name = {quote(name)}',
            f'crate_root = {quote(crate_root)}', 'edition = "2021"',
            'cargo_package = "l10n"', f'rustc_flags = {quote(flags)}',
        ])
        if target:
            graph.append(f'target = {quote(target)}')
        graph.extend(['[target.attrs.rustc_env]', f'L10N_VERSION = {quote(version)}'])

    crate("l10n", "rust_binary", "src/main.rs", ["src/**/*.rs"])
    # Release builds need only production code. Host builds expose every test
    # file separately so Struo can cache and report their outcomes independently.
    if not target:
        crate("l10n_unit_tests", "rust_test", "src/main.rs", ["src/**/*.rs"])
        for test in sorted(pathlib.Path("tests").glob("*.rs")):
            crate("integration_" + test.stem, "rust_test", test.as_posix(),
                  ["tests/**/*.rs", "tests/fixtures/**"], binary=True)
    manifest.write_text(original + marker + "\n".join(graph) + "\n")


if __name__ == "__main__":
    main()
