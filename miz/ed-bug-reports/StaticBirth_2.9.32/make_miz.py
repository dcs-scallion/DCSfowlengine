#!/usr/bin/env python3
"""Build minimal Caucasus .miz reproducing missing StaticObject S_EVENT_BIRTH (2.9.32+)."""
from __future__ import annotations

import zipfile
from pathlib import Path

OUT_DIR = Path(__file__).resolve().parent
MIZ_NAME = "StaticBirth_S_EVENT_BIRTH_repro.miz"

# Near Senaki-Kolkhi (Caucasus) — visible on F10
X1, Y1 = -281500.0, 646800.0
X2, Y2 = -281480.0, 646820.0
X3, Y3 = -281460.0, 646840.0
X4, Y4 = -281440.0, 646860.0

SCRIPT = f"""local function logBirth(e)
  if e.id ~= world.event.S_EVENT_BIRTH then return end
  if not e.initiator then
    env.info("BIRTH initiator=nil")
    return
  end
  local ok, cat = pcall(Object.getCategory, e.initiator)
  if not ok then cat = "err"
  end
  local name = "?"
  if e.initiator.getName then
    local ok2, n = pcall(function() return e.initiator:getName() end)
    if ok2 and n then name = n end
  end
  local typ = "?"
  if e.initiator.getTypeName then
    local ok3, t = pcall(function() return e.initiator:getTypeName() end)
    if ok3 and t then typ = t end
  end
  local msg = string.format("BIRTH cat=%s name=%s type=%s", tostring(cat), tostring(name), tostring(typ))
  env.info(msg)
  trigger.action.outText(msg, 20)
end

local H = {{}}
function H:onEvent(e) logBirth(e) end
world.addEventHandler(H)
env.info("StaticBirth repro: event handler registered")
trigger.action.outText("StaticBirth repro: handler ON. Expect BIRTH cat=3 for ME statics.", 15)

timer.scheduleFunction(function()
  local name = "ScriptedStatic_BirthTest"
  coalition.addStaticObject(country.id.USA, {{
    name = name,
    type = "iso_container",
    category = "Fortifications",
    shape_name = "iso_container",
    x = {X4},
    y = {Y4},
    heading = 0,
  }})
  env.info("addStaticObject called for " .. name .. " (expect BIRTH cat=3)")
  trigger.action.outText("addStaticObject: " .. name .. " (expect BIRTH cat=3)", 15)
end, {{}}, timer.getTime() + 5)
"""


def lua_long_string(s: str) -> str:
    """Wrap in [=[...]=] (script must not contain ]=])."""
    if "]=]" in s:
        raise ValueError("script contains ]=]")
    return f"[=[{s}]=]"


def static_group(gid: int, uid: int, name: str, unit_name: str, x: float, y: float, unit_tbl: str) -> str:
    return f"""							[{gid}] =
							{{
								["heading"] = 0,
								["route"] =
								{{
									["points"] =
									{{
										[1] =
										{{
											["alt"] = 0,
											["type"] = "",
											["name"] = "",
											["y"] = {y},
											["speed"] = 0,
											["x"] = {x},
											["formation_template"] = "",
											["action"] = "",
										}},
									}},
								}},
								["groupId"] = {gid},
								["units"] =
								{{
									[1] =
									{{
{unit_tbl}
										["unitId"] = {uid},
										["rate"] = 1,
										["y"] = {y},
										["x"] = {x},
										["name"] = "{unit_name}",
										["heading"] = 0,
									}},
								}},
								["y"] = {y},
								["x"] = {x},
								["name"] = "{name}",
								["dead"] = false,
							}},"""


hangar_unit = """										["category"] = "Fortifications",
										["shape_name"] = "garage_a",
										["type"] = "Hangar A",
										["tasks"] = {},"""

tower_unit = """										["category"] = "Fortifications",
										["shape_name"] = "tele_bash_m",
										["type"] = "Comms tower M",
										["tasks"] = {},"""

cargo_unit = """										["category"] = "Cargos",
										["shape_name"] = "ammo_box_cargo",
										["type"] = "ammo_cargo",
										["canCargo"] = true,
										["mass"] = 100,
										["tasks"] = {},"""

trig_action = f"a_do_script({lua_long_string(SCRIPT)})"
# Escape for embedding as Lua string value in mission file actions table:
# actions[1] is a Lua string containing the call a_do_script([=[...]=])
trig_action_lit = (
    '"'
    + trig_action.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\r", "")
    + '"'
)

# For trigs.trig[1].actions[1].text use JSON-like Lua string with newlines as \n
script_lit = (
    '"'
    + SCRIPT.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\r", "")
    + '"'
)

mission = f"""mission =
{{
	["requiredModules"] = {{}},
	["date"] = {{ ["Year"] = 2026, ["Month"] = 11, ["Day"] = 26 }},
	["start_time"] = 43200,
	["theatre"] = "Caucasus",
	["currentKey"] = 5,
	["maxDictId"] = 5,
	["version"] = 23,
	["groundControl"] =
	{{
		["passwords"] =
		{{
			["artillery_commander"] = {{}},
			["instructor"] = {{}},
			["observer"] = {{}},
			["forward_observer"] = {{}},
		}},
		["roles"] =
		{{
			["artillery_commander"] = {{ ["neutrals"] = 0, ["blue"] = 0, ["red"] = 0 }},
			["instructor"] = {{ ["neutrals"] = 0, ["blue"] = 0, ["red"] = 0 }},
			["observer"] = {{ ["neutrals"] = 0, ["blue"] = 1, ["red"] = 0 }},
			["forward_observer"] = {{ ["neutrals"] = 0, ["blue"] = 0, ["red"] = 0 }},
		}},
		["isPilotControlVehicles"] = false,
	}},
	["descriptionText"] = "REPRO: S_EVENT_BIRTH missing for StaticObject since DCS 2.9.32.30490. Use Combined Arms Observer (blue). Watch on-screen text and dcs.log for lines starting with BIRTH cat=.",
	["descriptionBlueTask"] = "Expect BIRTH cat=3 for ME statics at start and for ScriptedStatic_BirthTest at t+5s. On 2.9.32+ those are missing; Unit/Airbase Birth may still appear.",
	["descriptionRedTask"] = "",
	["descriptionNeutralsTask"] = "",
	["sortie"] = "StaticBirth_2.9.32_repro",
	["trig"] =
	{{
		["actions"] =
		{{
			[1] = {trig_action_lit},
		}},
		["events"] = {{}},
		["custom"] = {{}},
		["func"] = {{}},
		["flag"] = {{}},
		["conditions"] =
		{{
			[1] = "return(true)",
		}},
		["customStartup"] = {{}},
		["funcStartup"] =
		{{
			[1] = "if mission.trig.conditions[1]() then mission.trig.actions[1]() end",
		}},
	}},
	["trigs"] =
	{{
		["trig"] =
		{{
			[1] =
			{{
				["rules"] = {{}},
				["eventlist"] = "",
				["predicate"] = "triggerStart",
				["period"] = "",
				["actions"] =
				{{
					[1] =
					{{
						["text"] = {script_lit},
						["predicate"] = "a_do_script",
					}},
				}},
			}},
		}},
	}},
	["triggers"] =
	{{
		["zones"] = {{}},
	}},
	["coalition"] =
	{{
		["blue"] =
		{{
			["bullseye"] = {{ ["x"] = {X1}, ["y"] = {Y1} }},
			["nav_points"] = {{}},
			["name"] = "blue",
			["country"] =
			{{
				[1] =
				{{
					["id"] = 2,
					["name"] = "USA",
					["plane"] = {{ ["group"] = {{}} }},
					["helicopter"] = {{ ["group"] = {{}} }},
					["vehicle"] = {{ ["group"] = {{}} }},
					["ship"] = {{ ["group"] = {{}} }},
					["static"] =
					{{
						["group"] =
						{{
{static_group(1, 1, "ME_Static_Hangar_G", "ME_Static_Hangar", X1, Y1, hangar_unit)}
{static_group(2, 2, "ME_Static_Tower_G", "ME_Static_Tower", X2, Y2, tower_unit)}
{static_group(3, 3, "ME_Static_AmmoCargo_G", "ME_Static_AmmoCargo", X3, Y3, cargo_unit)}
						}},
					}},
				}},
			}},
		}},
		["red"] =
		{{
			["bullseye"] = {{ ["x"] = 0, ["y"] = 0 }},
			["nav_points"] = {{}},
			["name"] = "red",
			["country"] = {{}},
		}},
		["neutrals"] =
		{{
			["bullseye"] = {{ ["x"] = 0, ["y"] = 0 }},
			["nav_points"] = {{}},
			["name"] = "neutrals",
			["country"] = {{}},
		}},
	}},
	["coalitions"] =
	{{
		["blue"] = {{ [1] = 2 }},
		["red"] = {{}},
		["neutrals"] = {{}},
	}},
	["map"] =
	{{
		["centerY"] = {Y1},
		["zoom"] = 50000,
		["centerX"] = {X1},
	}},
	["failures"] = {{}},
	["result"] =
	{{
		["total"] = 0,
		["blue"] = {{ ["conditions"] = {{}}, ["actions"] = {{}}, ["func"] = {{}} }},
		["red"] = {{ ["conditions"] = {{}}, ["actions"] = {{}}, ["func"] = {{}} }},
		["offline"] = {{ ["conditions"] = {{}}, ["actions"] = {{}}, ["func"] = {{}} }},
	}},
	["goals"] = {{}},
	["weather"] =
	{{
		["atmosphere_type"] = 0,
		["wind"] =
		{{
			["at8000"] = {{ ["speed"] = 0, ["dir"] = 0 }},
			["at2000"] = {{ ["speed"] = 0, ["dir"] = 0 }},
			["atGround"] = {{ ["speed"] = 0, ["dir"] = 0 }},
		}},
		["enable_fog"] = false,
		["season"] = {{ ["temperature"] = 20 }},
		["type_weather"] = 0,
		["qnh"] = 760,
		["cyclones"] = {{}},
		["name"] = "Winter",
		["dust_density"] = 0,
		["groundTurbulence"] = 0,
		["fog"] = {{ ["thickness"] = 0, ["visibility"] = 0 }},
		["visibility"] = {{ ["distance"] = 80000 }},
		["clouds"] =
		{{
			["thickness"] = 200,
			["density"] = 0,
			["preset"] = "Preset1",
			["base"] = 1500,
			["iprecptns"] = 0,
		}},
	}},
}}
"""

options = """options =
{
	["playerName"] = "Pilot",
	["miscellaneous"] =
	{
		["f11_free_camera"] = true,
		["f10_awacs"] = true,
		["Coordinate_Display"] = "Lat Long",
		["accidental_failures"] = false,
		["autologin"] = true,
		["f5_nearest_ac"] = true,
		["F2_view_effects"] = 1,
	},
	["difficulty"] =
	{
		["fuel"] = false,
		["miniHUD"] = false,
		["optionsView"] = "optview_all",
		["setGlobal"] = true,
		["avionicsLanguage"] = "english",
		["map"] = true,
		["radio"] = false,
		["labels"] = 1,
	},
	["graphics"] = {},
	["plugins"] = {},
	["VR"] = {},
}
"""

warehouses = """warehouses =
{
	["airports"] = {},
	["warehouses"] = {},
}
"""

dictionary = """dictionary =
{
	["DictKey_descriptionText_1"] = "REPRO: S_EVENT_BIRTH missing for StaticObject since DCS 2.9.32.30490.",
	["DictKey_descriptionBlueTask_3"] = "Observer: watch BIRTH cat=3 messages.",
	["DictKey_descriptionRedTask_2"] = "",
	["DictKey_descriptionNeutralsTask_4"] = "",
	["DictKey_sortie_5"] = "StaticBirth_2.9.32_repro",
}
"""

map_resource = """mapResource =
{
}
"""


def main() -> None:
    pack = OUT_DIR / "_pack"
    if pack.exists():
        import shutil

        shutil.rmtree(pack)
    (pack / "l10n" / "DEFAULT").mkdir(parents=True)

    (pack / "mission").write_text(mission, encoding="utf-8", newline="\n")
    (pack / "options").write_text(options, encoding="utf-8", newline="\n")
    (pack / "warehouses").write_text(warehouses, encoding="utf-8", newline="\n")
    (pack / "theatre").write_text("Caucasus", encoding="utf-8", newline="\n")
    (pack / "l10n" / "DEFAULT" / "dictionary").write_text(dictionary, encoding="utf-8", newline="\n")
    (pack / "l10n" / "DEFAULT" / "mapResource").write_text(map_resource, encoding="utf-8", newline="\n")

    miz_path = OUT_DIR / MIZ_NAME
    if miz_path.exists():
        miz_path.unlink()

    with zipfile.ZipFile(miz_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for p in pack.rglob("*"):
            if p.is_file():
                zf.write(p, p.relative_to(pack).as_posix())

    print(f"Wrote {miz_path} ({miz_path.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
