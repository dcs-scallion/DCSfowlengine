-- Standalone repro: S_EVENT_BIRTH for StaticObject (no Fowl).
-- Expect BIRTH cat=3 for ME statics at start and for ScriptedStatic_BirthTest at t+5s.

local function logBirth(e)
  if e.id ~= world.event.S_EVENT_BIRTH then
    return
  end
  if not e.initiator then
    env.info("BIRTH initiator=nil")
    return
  end
  local ok, cat = pcall(Object.getCategory, e.initiator)
  if not ok then
    cat = "err"
  end
  local name = "?"
  if e.initiator.getName then
    local ok2, n = pcall(function()
      return e.initiator:getName()
    end)
    if ok2 and n then
      name = n
    end
  end
  local typ = "?"
  if e.initiator.getTypeName then
    local ok3, t = pcall(function()
      return e.initiator:getTypeName()
    end)
    if ok3 and t then
      typ = t
    end
  end
  local msg = string.format("BIRTH cat=%s name=%s type=%s", tostring(cat), tostring(name), tostring(typ))
  env.info(msg)
  trigger.action.outText(msg, 20)
end

local H = {}
function H:onEvent(e)
  logBirth(e)
end
world.addEventHandler(H)
env.info("StaticBirth repro: event handler registered")
trigger.action.outText("StaticBirth repro: handler ON. Expect BIRTH cat=3 for ME statics.", 15)

timer.scheduleFunction(function()
  local name = "ScriptedStatic_BirthTest"
  local x, y = -281440, 646860
  local so = StaticObject.getByName("ME_Static_Hangar")
  if so and so:isExist() then
    local p = so:getPoint()
    x, y = p.x + 40, p.z + 40
  end
  coalition.addStaticObject(country.id.USA, {
    name = name,
    type = "iso_container",
    category = "Fortifications",
    shape_name = "iso_container",
    x = x,
    y = y,
    heading = 0,
  })
  env.info("addStaticObject called for " .. name .. " (expect BIRTH cat=3)")
  trigger.action.outText("addStaticObject: " .. name .. " (expect BIRTH cat=3)", 15)
end, {}, timer.getTime() + 5)
