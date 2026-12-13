# Universal: copy numeric/boolean scalars from *-DEPLOYABLES.xlsx into *_CFG
# in this script's folder. Matches by template id. Never recreates deployables.
# Empty / "null" cells = leave CFG unchanged. Does not apply "total crates required".
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location -LiteralPath $scriptDir

$python = Get-Command python -ErrorAction SilentlyContinue
if (-not $python) {
    $python = Get-Command py -ErrorAction SilentlyContinue
}
if (-not $python) {
    Write-Host "ERROR: python / py not found on PATH." -ForegroundColor Red
    Read-Host "Press Enter to close"
    exit 1
}

$pyCode = @'
# -*- coding: utf-8 -*-
from __future__ import annotations

import json
import shutil
import sys
from copy import deepcopy
from pathlib import Path

try:
    from openpyxl import load_workbook
except ImportError:
    print("ERROR: openpyxl is required (pip install openpyxl)")
    sys.exit(1)

# Blue columns (1-based) / Red mirrored columns from Deployables header row 2
BLUE = {
    "category": 1,
    "name": 2,
    "template": 3,
    "limit": 4,
    # "total crates required": 5  -- intentionally not applied
    "weight": 6,
    "cost": 7,
    "repair_cost": 8,
    "repair_rearm_delay_secs": 9,
    "helo_rearm_delay_secs": 10,
    "repair_crate_required": 11,
    "spawn_delay_secs": 12,
    "ewr_range": 13,
    "can_capture": 14,
    "jtac_range": 15,
    "jtac_nolos": 16,
    "fire_range_min_m": 17,
    "fire_range_max_m": 18,
}
RED = {
    "name": 37,
    "template": 36,
    "limit": 35,
    # "total crates required": 34
    "weight": 33,
    "cost": 32,
    "repair_cost": 31,
    "helo_rearm_delay_secs": 30,
    "repair_rearm_delay_secs": 29,
    "repair_crate_required": 28,
    "spawn_delay_secs": 27,
    "ewr_range": 26,
    "can_capture": 25,
    "jtac_range": 24,
    "jtac_nolos": 23,
    "fire_range_min_m": 22,
    "fire_range_max_m": 21,
}


def is_blank(v) -> bool:
    if v is None:
        return True
    if isinstance(v, str):
        s = v.strip()
        return s == "" or s.lower() == "null"
    return False


def as_int(v):
    if is_blank(v):
        return None
    if isinstance(v, bool):
        return int(v)
    if isinstance(v, (int, float)):
        return int(v)
    s = str(v).strip().replace(",", ".")
    try:
        return int(float(s))
    except ValueError:
        return None


def as_bool(v):
    if is_blank(v):
        return None
    if isinstance(v, bool):
        return v
    if isinstance(v, (int, float)):
        return bool(int(v))
    s = str(v).strip().lower()
    if s in ("1", "true", "yes", "y"):
        return True
    if s in ("0", "false", "no", "n"):
        return False
    return None


def cell(ws, row: int, col: int):
    return ws.cell(row, col).value


def collect_templates(dep: dict) -> list[str]:
    """All template ids that can identify this deployable (Group / Objective / legacy)."""
    out: list[str] = []
    kind = dep.get("kind")
    if isinstance(kind, dict):
        group = kind.get("Group")
        if isinstance(group, dict) and group.get("template"):
            out.append(str(group["template"]))
        elif isinstance(group, str) and group:
            out.append(group)
        obj = kind.get("Objective")
        if isinstance(obj, dict):
            for t in obj.get("pad_templates") or []:
                if t:
                    out.append(str(t))
            for key in (
                "defenses_template",
                "ammo_template",
                "fuel_template",
                "barracks_template",
            ):
                if obj.get(key):
                    out.append(str(obj[key]))
    if dep.get("template"):
        out.append(str(dep["template"]))
    logistics = dep.get("logistics")
    if isinstance(logistics, dict):
        for t in logistics.get("pad_templates") or []:
            if t:
                out.append(str(t))
        for key in (
            "defenses_template",
            "ammo_template",
            "fuel_template",
            "barracks_template",
        ):
            if logistics.get(key):
                out.append(str(logistics[key]))
    # unique, preserve order
    seen = set()
    uniq = []
    for t in out:
        k = t.casefold()
        if k not in seen:
            seen.add(k)
            uniq.append(t)
    return uniq


def index_deployables(items: list) -> dict[str, list[tuple[int, dict]]]:
    idx: dict[str, list[tuple[int, dict]]] = {}
    for i, dep in enumerate(items):
        if not isinstance(dep, dict):
            continue
        for t in collect_templates(dep):
            idx.setdefault(t.casefold(), []).append((i, dep))
    return idx


def index_troops(items: list) -> dict[str, list[tuple[int, dict]]]:
    idx: dict[str, list[tuple[int, dict]]] = {}
    for i, troop in enumerate(items):
        if not isinstance(troop, dict):
            continue
        t = troop.get("template")
        if t:
            idx.setdefault(str(t).casefold(), []).append((i, troop))
    return idx


def set_if_changed(obj: dict, key: str, new_val, changes: list, label: str) -> None:
    old = obj.get(key)
    if old != new_val:
        changes.append(f"{label}.{key}: {old!r} -> {new_val!r}")
        obj[key] = new_val


def apply_ewr(dep: dict, range_v, changes: list, label: str) -> None:
    n = as_int(range_v)
    if n is None:
        return
    ewr = dep.get("ewr")
    if not isinstance(ewr, dict):
        ewr = {}
        dep["ewr"] = ewr
        changes.append(f"{label}.ewr: created")
    set_if_changed(ewr, "range", n, changes, f"{label}.ewr")


def apply_jtac(obj: dict, range_v, nolos_v, changes: list, label: str) -> None:
    r = as_int(range_v)
    nolos = as_bool(nolos_v)
    if r is None and nolos is None:
        return
    jtac = obj.get("jtac")
    if not isinstance(jtac, dict):
        jtac = {"range": r if r is not None else 0, "nolos": bool(nolos) if nolos is not None else False}
        obj["jtac"] = jtac
        changes.append(f"{label}.jtac: created {jtac!r}")
        return
    if r is not None:
        set_if_changed(jtac, "range", r, changes, f"{label}.jtac")
    if nolos is not None:
        set_if_changed(jtac, "nolos", nolos, changes, f"{label}.jtac")


def apply_fire_range(obj: dict, min_v, max_v, changes: list, label: str) -> None:
    mn = as_int(min_v)
    mx = as_int(max_v)
    if mn is None and mx is None:
        return
    fr = obj.get("fire_range")
    if not isinstance(fr, dict):
        if mx is None:
            changes.append(f"{label}.fire_range: skip create (max_m empty)")
            return
        fr = {"min_m": mn if mn is not None else 0, "max_m": mx}
        obj["fire_range"] = fr
        changes.append(f"{label}.fire_range: created {fr!r}")
        return
    if mn is not None:
        set_if_changed(fr, "min_m", mn, changes, f"{label}.fire_range")
    if mx is not None:
        set_if_changed(fr, "max_m", mx, changes, f"{label}.fire_range")


def apply_weight_deployable(dep: dict, weight_v, changes: list, label: str) -> None:
    w = as_int(weight_v)
    if w is None:
        return
    for i, cr in enumerate(dep.get("crates") or []):
        if isinstance(cr, dict):
            set_if_changed(cr, "weight", w, changes, f"{label}.crates[{i}]")
    rc = dep.get("repair_crate")
    if isinstance(rc, dict):
        set_if_changed(rc, "weight", w, changes, f"{label}.repair_crate")


def apply_repair_crate_required(dep: dict, req_v, changes: list, label: str) -> None:
    n = as_int(req_v)
    if n is None:
        return
    rc = dep.get("repair_crate")
    if not isinstance(rc, dict):
        changes.append(f"{label}.repair_crate.required: skip (no repair_crate in CFG)")
        return
    set_if_changed(rc, "required", n, changes, f"{label}.repair_crate")


def apply_deployable_scalars(dep: dict, row: dict, changes: list, label: str) -> None:
    for key in (
        "limit",
        "cost",
        "repair_cost",
        "repair_rearm_delay_secs",
        "spawn_delay_secs",
    ):
        n = as_int(row.get(key))
        if n is not None:
            set_if_changed(dep, key, n, changes, label)
    apply_weight_deployable(dep, row.get("weight"), changes, label)
    apply_repair_crate_required(dep, row.get("repair_crate_required"), changes, label)
    apply_ewr(dep, row.get("ewr_range"), changes, label)
    apply_jtac(dep, row.get("jtac_range"), row.get("jtac_nolos"), changes, label)
    apply_fire_range(
        dep, row.get("fire_range_min_m"), row.get("fire_range_max_m"), changes, label
    )


def apply_troop_scalars(troop: dict, row: dict, changes: list, label: str) -> None:
    for key in ("limit", "cost", "weight", "helo_rearm_delay_secs"):
        n = as_int(row.get(key))
        if n is not None:
            set_if_changed(troop, key, n, changes, label)
    cap = as_bool(row.get("can_capture"))
    if cap is not None:
        set_if_changed(troop, "can_capture", cap, changes, label)
    apply_jtac(troop, row.get("jtac_range"), row.get("jtac_nolos"), changes, label)
    apply_fire_range(
        troop, row.get("fire_range_min_m"), row.get("fire_range_max_m"), changes, label
    )


def read_side_row(ws, row: int, cols: dict) -> dict | None:
    tmpl = cell(ws, row, cols["template"])
    if is_blank(tmpl):
        return None
    out = {"template": str(tmpl).strip()}
    for k, c in cols.items():
        if k == "template":
            continue
        out[k] = cell(ws, row, c)
    return out


def find_files(folder: Path):
    xlsx = sorted(
        p
        for p in folder.glob("*-DEPLOYABLES.xlsx")
        if not p.name.startswith("~$")
    )
    # Exact *_CFG files only (no extension, no .bak / .7z / .tmp)
    cfgs = sorted(
        p
        for p in folder.iterdir()
        if p.is_file() and p.name.endswith("_CFG") and p.suffix == ""
    )
    return xlsx, cfgs


def pick_pair(folder: Path):
    xlsx_list, cfg_list = find_files(folder)
    if not xlsx_list:
        raise SystemExit(f"No *-DEPLOYABLES.xlsx in {folder}")
    if not cfg_list:
        raise SystemExit(f"No *_CFG in {folder}")

    # Prefer stem match: Foo-DEPLOYABLES.xlsx <-> Foo_CFG
    def stem_of_xlsx(p: Path) -> str:
        name = p.name
        if name.upper().endswith("-DEPLOYABLES.XLSX"):
            return name[: -len("-DEPLOYABLES.xlsx")]
        return p.stem

    if len(xlsx_list) == 1 and len(cfg_list) == 1:
        return xlsx_list[0], cfg_list[0]

    pairs = []
    for x in xlsx_list:
        stem = stem_of_xlsx(x)
        for c in cfg_list:
            if c.name == f"{stem}_CFG":
                pairs.append((x, c))
    if len(pairs) == 1:
        return pairs[0]
    if len(pairs) > 1:
        raise SystemExit(
            "Ambiguous xlsx/CFG pairs:\n"
            + "\n".join(f"  {a.name} -> {b.name}" for a, b in pairs)
        )
    raise SystemExit(
        "Could not pair files. Found:\n  xlsx: "
        + ", ".join(p.name for p in xlsx_list)
        + "\n  CFG: "
        + ", ".join(p.name for p in cfg_list)
    )


def is_troop_category(cat) -> bool:
    return isinstance(cat, str) and "troop" in cat.casefold()


def main() -> int:
    folder = Path.cwd()
    xlsx_path, cfg_path = pick_pair(folder)
    print(f"Folder: {folder}")
    print(f"XLSX:   {xlsx_path.name}")
    print(f"CFG:    {cfg_path.name}")

    # data_only=False: use stored cell values (works without Excel formula cache)
    wb = load_workbook(xlsx_path, data_only=False)
    if "Deployables" not in wb.sheetnames:
        raise SystemExit("Sheet 'Deployables' not found in xlsx")
    ws = wb["Deployables"]

    raw = cfg_path.read_text(encoding="utf-8")
    try:
        cfg = json.loads(raw)
    except json.JSONDecodeError as e:
        raise SystemExit(f"CFG is not valid JSON: {e}") from e

    original = deepcopy(cfg)
    all_changes: list[str] = []
    unmatched: list[str] = []
    ambiguous: list[str] = []
    matched_xlsx: set[str] = set()

    for side, cols in (("Blue", BLUE), ("Red", RED)):
        deps = cfg.get("deployables", {}).get(side)
        troops = cfg.get("troops", {}).get(side)
        if not isinstance(deps, list):
            print(f"WARN: deployables.{side} missing — skip side")
            continue
        if not isinstance(troops, list):
            troops = []
            cfg.setdefault("troops", {})[side] = troops

        dep_idx = index_deployables(deps)
        troop_idx = index_troops(troops)

        for row in range(3, (ws.max_row or 0) + 1):
            cat = cell(ws, row, BLUE["category"])
            side_row = read_side_row(ws, row, cols)
            if side_row is None:
                continue
            tmpl = side_row["template"]
            key = tmpl.casefold()
            label = f"{side}/{tmpl}"

            if is_troop_category(cat):
                hits = troop_idx.get(key) or []
                if not hits:
                    unmatched.append(f"{label} (troop) — not in CFG")
                    continue
                if len(hits) > 1:
                    ambiguous.append(f"{label} (troop) — {len(hits)} CFG matches")
                    continue
                _i, troop = hits[0]
                before = len(all_changes)
                apply_troop_scalars(troop, side_row, all_changes, label)
                matched_xlsx.add(f"troop:{side}:{key}")
                if len(all_changes) == before:
                    pass  # no scalar diffs
                continue

            hits = dep_idx.get(key) or []
            if not hits:
                unmatched.append(f"{label} (deployable) — not in CFG")
                continue
            # Same object may be indexed under multiple templates; unique by index
            uniq = {}
            for i, dep in hits:
                uniq[i] = dep
            if len(uniq) > 1:
                ambiguous.append(
                    f"{label} (deployable) — {len(uniq)} distinct CFG entries"
                )
                continue
            _i, dep = next(iter(uniq.items()))
            before = len(all_changes)
            apply_deployable_scalars(dep, side_row, all_changes, label)
            matched_xlsx.add(f"dep:{side}:{key}")

    # CFG templates with no xlsx row (informational)
    cfg_only: list[str] = []
    for side in ("Blue", "Red"):
        for dep in cfg.get("deployables", {}).get(side) or []:
            if not isinstance(dep, dict):
                continue
            tmpls = collect_templates(dep)
            if not tmpls:
                continue
            if not any(f"dep:{side}:{t.casefold()}" in matched_xlsx for t in tmpls):
                path = "/".join(dep.get("path") or []) or "?"
                cfg_only.append(f"{side} deployable [{path}] templates={tmpls}")
        for troop in cfg.get("troops", {}).get(side) or []:
            if not isinstance(troop, dict):
                continue
            t = troop.get("template")
            if not t:
                continue
            if f"troop:{side}:{str(t).casefold()}" not in matched_xlsx:
                cfg_only.append(f"{side} troop {troop.get('name')} template={t}")

    print()
    print(f"Changes: {len(all_changes)}")
    for line in all_changes:
        print(f"  {line}")

    if unmatched:
        print()
        print(f"XLSX templates not in CFG ({len(unmatched)}) — skipped:")
        for line in unmatched:
            print(f"  {line}")

    if ambiguous:
        print()
        print(f"Ambiguous matches ({len(ambiguous)}) — skipped:")
        for line in ambiguous:
            print(f"  {line}")

    if cfg_only:
        print()
        print(f"CFG entries with no xlsx template row ({len(cfg_only)}) — untouched:")
        for line in cfg_only:
            print(f"  {line}")

    if cfg == original:
        print()
        print("No CFG changes needed.")
        return 0

    # Safety: never alter kind / path / persist / crate names via this tool
    # (only scalars were written above). Validate JSON round-trip.
    bak = cfg_path.with_name(cfg_path.name + ".bak")
    shutil.copy2(cfg_path, bak)
    print()
    print(f"Backup: {bak.name}")

    text = json.dumps(cfg, indent=2, ensure_ascii=False) + "\n"
    # Verify serialize is valid before replace
    json.loads(text)
    tmp = cfg_path.with_name(cfg_path.name + ".tmp")
    tmp.write_text(text, encoding="utf-8", newline="\n")
    tmp.replace(cfg_path)
    # Re-read check
    json.loads(cfg_path.read_text(encoding="utf-8"))
    print(f"Wrote:  {cfg_path.name}")
    print("Done.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except SystemExit:
        raise
    except Exception as e:
        print(f"ERROR: {e}")
        raise SystemExit(1) from e
'@

$tmpPy = Join-Path $env:TEMP ("fowl-deployables-copy-cfg-" + [guid]::NewGuid().ToString("N") + ".py")
try {
    Set-Content -LiteralPath $tmpPy -Value $pyCode -Encoding UTF8
    & $python.Source $tmpPy
    $code = $LASTEXITCODE
}
finally {
    Remove-Item -LiteralPath $tmpPy -Force -ErrorAction SilentlyContinue
}

if ($code -ne 0) {
    Write-Host "Script finished with exit code $code" -ForegroundColor Red
}
Read-Host "Press Enter to close"
exit $code
