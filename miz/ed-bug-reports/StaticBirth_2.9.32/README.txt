StaticBirth S_EVENT_BIRTH repro mission (no Fowl / no bflib)
===========================================================

File: StaticBirth_S_EVENT_BIRTH_repro.miz
Theatre: Caucasus (near Senaki)
Purpose: ED forum bug report — Mission Editor Bugs

How to run
----------
1. Open in DCS Mission Editor or Mission -> Fly.
2. Slot: Combined Arms / Observer (blue) — enabled in mission.
3. Start mission.
4. Watch on-screen messages and Saved Games\DCS\Logs\dcs.log for lines:
     BIRTH cat=...

Expected (2.9.31 and earlier)
-----------------------------
- At mission start: BIRTH cat=3 for ME_Static_Hangar, ME_Static_Tower, ME_Static_AmmoCargo
- At t+5s: BIRTH cat=3 for ScriptedStatic_BirthTest (coalition.addStaticObject)

Actual (2.9.32.30490+ / 2.9.33)
-------------------------------
- Unit / Airbase Birth may still appear
- StaticObject Birth (cat=3) missing for ME statics and for addStaticObject

Rebuild
-------
  python make_miz.py
