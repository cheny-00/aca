#!/usr/bin/env python3
"""Which module references which, inside each crate of this workspace.

    scripts/deps.py                        every crate: each module's size, what it references, cycles
    scripts/deps.py --edge CRATE FROM TO   the places where module FROM references module TO
    scripts/deps.py --check                aca-core against the layers below; exit 1 on an upward reference

A reference is `crate::x` (or `x::` after a `use crate::{x, …}`) in code: test modules and comment lines don't count.
A directory module (agent/, plugin/, gateway/) counts as one module.
"""
import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# aca-core's layers, lowest first: a module may reference its own layer and the ones before it, never a later one.
# Changing this table changes the architecture: do it in the same commit as the code that needs it, and say why.
LAYERS = [
    ("base", ["paths", "i18n", "screen", "key", "acl"]),
    ("storage", ["runtime", "store", "backend", "config", "marks"]),
    ("adapters", ["agent", "proc"]),
    ("environment", ["sandbox", "schedule", "worktree", "trust", "import"]),
    ("plugins", ["event", "plugin", "gateway"]),
    # The top layer works on sessions together and its modules call each other by design: looking at a session's state
    # fills in the hook event an agent didn't report, which goes through the inbox, which looks at the state again
    ("sessions", ["relay", "rex_run", "tern_run", "status", "hook", "launch", "inbox", "session", "adopt", "answer", "thread", "router", "task", "trash", "boot"]),
]
# Pairs below the top layer that reference each other and are meant to: every other cycle there is reported
PAIRS = {("event", "plugin"), ("gateway", "plugin")}


def modules(crate):
    """Top-level module name -> its files."""
    src = ROOT / "crates" / crate / "src"
    out = defaultdict(list)
    for f in sorted(src.rglob("*.rs")):
        rel = f.relative_to(src).parts
        out[rel[0][:-3] if len(rel) == 1 else rel[0]].append(f)
    return out


def code_lines(f):
    """(line number, text) of the lines that count: up to the test module, comment lines dropped. A `#[cfg(test)]` on
    anything other than a module (a helper function) doesn't end the code: it is counted, which can only add references."""
    lines = f.read_text().splitlines()
    out = []
    for i, l in enumerate(lines, 1):
        if l.startswith("#[cfg(test)]"):
            rest = l[len("#[cfg(test)]"):].strip() or next((x.strip() for x in lines[i:] if x.strip()), "")
            if re.match(r"(pub(\([a-z]+\))? )?mod ", rest):
                break
        if not l.lstrip().startswith("//"):
            out.append((i, l))
    return out


def group_at(text, at):
    """The first segment of every path in the `crate::{…}` group whose `{` is at `at`, nested groups included:
    `crate::{a::{b, c}, d}` → a, d."""
    depth, i = 1, at + 1
    while i < len(text) and depth:
        depth += {"{": 1, "}": -1}.get(text[i], 0)
        i += 1
    names, level, part = set(), 0, ""
    for c in text[at + 1 : i - 1] + ",":
        if c == "," and level == 0:
            names.add(part.strip().split("::")[0].split(" ")[0])
            part = ""
            continue
        level += {"{": 1, "}": -1}.get(c, 0)
        part += c
    return names - {"", "self"}


def sites(files, names):
    """module name -> [(file, line number, text)] for every reference to one of `names`."""
    hits = defaultdict(list)
    for f in files:
        lines = code_lines(f)
        text = "\n".join(l for _, l in lines)
        starts, pos = [], 0
        for _, l in lines:
            starts.append(pos)
            pos += len(l) + 1
        # `use crate::{a, b::c};`, also over several lines: the group's names count on the line it starts, and afterwards
        # those modules are written without the `crate::`
        groups = {}
        for m in re.finditer(r"crate::\{", text):
            row = next(k for k in range(len(starts) - 1, -1, -1) if starts[k] <= m.start())
            groups.setdefault(row, set()).update(group_at(text, m.end() - 1))
        bare = set().union(*groups.values()) if groups else set()
        for m in re.finditer(r"use crate::([a-z_0-9]+)(?:::\{self\b|;)", text):
            bare.add(m.group(1))
        for k, (n, l) in enumerate(lines):
            found = set(re.findall(r"crate::([a-z_0-9]+)", l)) | groups.get(k, set())
            found.update(w for w in re.findall(r"(?<![A-Za-z_0-9:])([a-z_0-9]+)::", l) if w in bare)
            for name in found & names:
                hits[name].append((f, n, l.strip()))
    return hits


def graph(crate):
    mods = modules(crate)
    names = set(mods) - {"lib", "main"}
    return mods, {m: {k: v for k, v in sites(files, names - {m}).items()} for m, files in mods.items()}


def cycles(g):
    """Groups of modules that can all reach each other (Tarjan)."""
    index, low, stack, on, out = {}, {}, [], set(), []

    def visit(v):
        index[v] = low[v] = len(index)
        stack.append(v)
        on.add(v)
        for w in g.get(v, {}):
            if w not in index:
                visit(w)
                low[v] = min(low[v], low[w])
            elif w in on:
                low[v] = min(low[v], index[w])
        if low[v] == index[v]:
            group = []
            while True:
                w = stack.pop()
                on.discard(w)
                group.append(w)
                if w == v:
                    break
            if len(group) > 1:
                out.append(sorted(group))

    sys.setrecursionlimit(10000)
    for v in g:
        if v not in index:
            visit(v)
    return out


def report(crate):
    mods, g = graph(crate)
    size = {m: sum(len(f.read_text().splitlines()) for f in fs) for m, fs in mods.items()}
    used_by = defaultdict(set)
    for a, outs in g.items():
        for b in outs:
            used_by[b].add(a)
    print(f"\n=== {crate}: {len(mods)} modules, {sum(size.values())} lines ===")
    for m in sorted(g, key=lambda m: -size[m]):
        print(f"{m:14} {size[m]:6} lines  uses {len(g[m]):2}  used by {len(used_by[m]):2}  -> {' '.join(sorted(g[m]))}")
    pairs = sorted({tuple(sorted((a, b))) for a in g for b in g[a] if a in g.get(b, {})})
    print(f"\nreference each other ({len(pairs)}): " + ", ".join(f"{a}<->{b}" for a, b in pairs))
    for c in cycles(g):
        print(f"in one cycle ({len(c)} of {len(g)}): {' '.join(c)}")


def edge(crate, a, b):
    mods, g = graph(crate)
    for f, n, l in g.get(a, {}).get(b, []):
        print(f"{f.relative_to(ROOT)}:{n}: {l[:160]}")


def check():
    mods, g = graph("aca-core")
    level = {m: i for i, (_, ms) in enumerate(LAYERS) for m in ms}
    bad = 0
    for m in sorted(set(mods) - {"lib"} - set(level)):
        print(f"not in LAYERS: {m}")
        bad += 1
    for a in sorted(g):
        for b in sorted(g[a]):
            if a in level and b in level and level[b] > level[a]:
                f, n, _ = g[a][b][0]
                print(f"upward: {a} ({LAYERS[level[a]][0]}) -> {b} ({LAYERS[level[b]][0]}), {len(g[a][b])} places, first {f.relative_to(ROOT)}:{n}")
                bad += 1
    # Below the top layer, what's left once the upward references and the pairs meant to be are taken out must have no cycle
    top = len(LAYERS) - 1
    rest = {
        a: {b: s for b, s in outs.items() if level.get(b, top) <= level.get(a, top) and tuple(sorted((a, b))) not in PAIRS}
        for a, outs in g.items()
        if level.get(a, top) < top
    }
    for c in cycles(rest):
        print(f"cycle inside a layer: {' '.join(c)}")
        bad += 1
    print("aca-core: layers hold" if not bad else f"aca-core: {bad} to fix")
    return 1 if bad else 0


if __name__ == "__main__":
    args = sys.argv[1:]
    if args[:1] == ["--edge"] and len(args) == 4:
        edge(*args[1:])
    elif args == ["--check"]:
        sys.exit(check())
    elif not args:
        for crate in ("aca-core", "aca-records", "aca-tui", "aca"):
            report(crate)
    else:
        print(__doc__)
        sys.exit(2)
