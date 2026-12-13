# AI Opposition — CFG reference

Hybrid AI opposition for Fowl 2.0: **ambient** background traffic (mainly BARCAP, rare offense) plus **reactive** scramble against **players only**. AI never counts as a threat — no AI↔AI cascade that drains warehouses.

Configured under the root key `ai_opposition` in the mission `*_CFG` JSON. Source types: `bfprotocols/src/cfg/ai_opposition.rs`. Runtime: `bflib/src/ai_opposition.rs`.

Action names in this block must match keys under `actions.Red` / `actions.Blue` (same names for both sides). Templates are the existing player action AI groups in the `.miz`.

---

## Root: `ai_opposition`

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `false` | Master switch. When false, ambient and reactive do nothing. |
| `min_supply_pct` | `15` | Intended hub supply threshold (%). **V1 does not hard-stop on this yet** — launches still fail via `ai_air` warehouse gate (missing airframes / fuel). |
| `ambient` | object | Background layer (BARCAP + rare offense). |
| `reactive` | object | Scramble layer vs player aircraft only. |

---

## `ambient`

Quiet / low-player servers keep a living air picture without empty skies.

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `true` | Ambient layer on/off (when root `enabled` is true). |
| `check_interval_secs` | `300` | How often a new ambient wave is considered (floor 30 s in code). |
| `max_concurrent_per_side` | `1` | Max ambient flights airborne per coalition at once. |
| `max_sorties_per_hour_per_side` | `2` | Ambient launches per coalition per rolling hour. |
| `max_offense_per_hour_per_side` | `1` | Of those, max offensive (non-BARCAP) launches per hour. |
| `offense_cooldown_secs` | `1800` | After an offensive wave, wait this long before another SEAD/CAS/HELI/etc. |
| `wave_duration_secs` | `900` | Forced one-shot wave length (seconds). Overrides action `duration: null` so the flight RTBs and ends (no endless cycle). |
| `missions` | `[]` | Weighted mission pool (same action keys for Red and Blue). |

### `ambient.missions[]` entries

| Key | Default | Meaning |
|-----|---------|---------|
| `kind` | required | `Barcap`, `Sead`, `Strike`, `Cas`, or `HeliAttack`. Everything except `Barcap` is treated as offense (stricter budgets / cooldown). |
| `action` | required | Key in `actions.Red` / `actions.Blue` (e.g. `"fighters"`, `"interceptors"`). |
| `weight` | `1` | Relative pick weight (higher = more often). |

**Kind → typical use**

| `kind` | Role |
|--------|------|
| `Barcap` | Defensive CAP / patrol over friendly space (default ambient). |
| `Sead` | Rare SEAD against enemy objectives. |
| `Strike` | Rare fixed-wing strike (`Attackers`-style action). |
| `Cas` | Rare fixed-wing CAS. |
| `HeliAttack` | Rare helicopter attack. |

---

## `reactive`

Answers **enemy players** in the air (fixed-wing and/or helicopters). AI flights never trigger reactive — no action/counteraction cascade.

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `true` | Reactive layer on/off. |
| `cap_enabled` | `true` | React to fixed-wing players. |
| `helo_enabled` | `true` | React to helicopter players. |
| `cap_action` | `""` | Action key for CAP response (e.g. `"interceptors"`). Empty = no CAP scramble. |
| `helo_action` | `""` | Action key for helo response (e.g. `"attack-helicopters"`). Empty = no helo scramble. |
| `min_threat` | `1` | Minimum enemy **players** airborne (same airframe class) to scramble on threat. |
| `balance_gap` | `2` | Also scramble when the enemy has this many more players airborne than the defending side. `0` disables balance scramble. |
| `trigger_on_known_players` | `true` | Count known airborne players (not EWR-only). **V1 always uses known players**; the flag is reserved in CFG. |
| `max_concurrent_per_side` | `2` | Max reactive waves per coalition at once. |
| `max_sorties_per_hour_per_side` | `4` | Reactive launches per coalition per rolling hour. |
| `respawn_cooldown_secs` | `1200` | After a reactive wave ends, wait before another for that side. |
| `wave_duration_secs` | `600` | Forced one-shot reactive wave length (seconds). |
| `probability` | `0.5` | Chance to answer immediately; otherwise delay 2–8 minutes. `1.0` = always immediate. |

---

## Example (Caucasus1995-style)

```json
"ai_opposition": {
  "enabled": true,
  "min_supply_pct": 15,
  "ambient": {
    "enabled": true,
    "check_interval_secs": 300,
    "max_concurrent_per_side": 1,
    "max_sorties_per_hour_per_side": 2,
    "max_offense_per_hour_per_side": 1,
    "offense_cooldown_secs": 1800,
    "wave_duration_secs": 900,
    "missions": [
      { "kind": "Barcap", "action": "fighters", "weight": 70 },
      { "kind": "Barcap", "action": "interceptors", "weight": 40 },
      { "kind": "Sead", "action": "sead", "weight": 4 },
      { "kind": "Cas", "action": "attack-planes", "weight": 4 },
      { "kind": "HeliAttack", "action": "attack-helicopters", "weight": 4 }
    ]
  },
  "reactive": {
    "enabled": true,
    "cap_enabled": true,
    "helo_enabled": true,
    "cap_action": "interceptors",
    "helo_action": "attack-helicopters",
    "min_threat": 1,
    "balance_gap": 2,
    "trigger_on_known_players": true,
    "max_concurrent_per_side": 2,
    "max_sorties_per_hour_per_side": 4,
    "respawn_cooldown_secs": 1200,
    "wave_duration_secs": 600,
    "probability": 0.5
  }
}
```

Campaigns without `sead` / `attack-planes` actions use a reduced `missions` list (BARCAP + helo attack only).

---

## Runtime notes

- Waves spawn through existing `ai_air` (parking / warehouse gate, then one-shot duration → RTB → end).
- Deploy: new `bflib.dll` + updated `*_CFG`. No new `.miz` build if action templates already exist in the mission.
- Persistence wipe is not required; opposition state is session runtime, not campaign save.
- Log markers: `ai_opposition ambient:` / `ai_opposition reactive:`.
