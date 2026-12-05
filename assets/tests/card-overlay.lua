-- The Up next picture fills its frame in screen pixels and follows the
-- screen size. Runs cattube-osd.lua against a stub mpv:
--   luajit assets/tests/card-overlay.lua

local dir = (arg and arg[0] or ""):match("^(.*)/") or "."
local function noop() end
local function object(fields)
    return setmetatable(fields or {}, { __index = function() return noop end })
end

local dims = { w = 1280, h = 720 }
local observers, messages, overlays = {}, {}, {}
local mp = object({
    get_property = function(_, def) return def end,
    get_property_number = function(_, def) return def end,
    get_property_bool = function(_, def) return def end,
    get_property_native = function(name, def)
        if name == "osd-dimensions" then return dims end
        return def
    end,
    get_time = function() return 0 end,
    observe_property = function(name, _, f) observers[name] = f end,
    register_script_message = function(name, f) messages[name] = f end,
    add_timeout = function() return object() end,
    add_periodic_timer = function() return object() end,
    create_osd_overlay = function() return object() end,
    commandv = function(cmd, id, ...)
        if (cmd == "overlay-add" or cmd == "overlay-remove") and id == 7 then
            overlays[#overlays + 1] = { cmd, ... }
        end
    end,
})
package.preload["mp"] = function() return mp end
package.preload["mp.options"] = function() return object() end
package.preload["mp.utils"] = function() return object() end
package.preload["mp.assdraw"] = function()
    return { ass_new = function() return object({ text = "" }) end }
end
dofile(dir .. "/../cattube-osd.lua")

local failed = false
local function expect(ok, what)
    if not ok then failed = true; print("FAIL " .. what) end
end
local function near(a, b) return math.abs(a - b) <= 1 end

-- Frame on the 1920x1080 canvas: card at x 1144, y 824, picture inset 28.
local function check(w, h, label)
    local o = overlays[#overlays]
    expect(o and o[1] == "overlay-add", label .. ": picture added")
    if not o then return end
    local x, y, path, fw, fh, dw, dh = o[2], o[3], o[4], o[7], o[8], o[10], o[11]
    local sx, sy = w / 1920, h / 1080
    expect(path == "/tmp/next.bgra" and fw == 1024 and fh == 576, label .. ": source kept")
    expect(dw == math.floor(256 * sx + 0.5) and dh == math.floor(144 * sy + 0.5),
        string.format("%s: shown at %sx%s", label, tostring(dw), tostring(dh)))
    expect(near(x, 1172 * sx) and near(y, 852 * sy), string.format("%s: at %d,%d", label, x, y))
    expect(x + dw <= w and y + dh <= h, label .. ": on screen")
end

-- An old, larger source (1024x576) on a 720p screen: 171x96, not raw.
messages["cattube-card"]("next", "Next video", "5", "/tmp/next.bgra", "1024", "576")
check(1280, 720, "720p")
expect(overlays[#overlays][10] == 171 and overlays[#overlays][11] == 96, "720p: 171x96")

-- The screen changes size: redrawn now, not at the next countdown.
for _, size in ipairs({ { 1920, 1080 }, { 3840, 2160 } }) do
    local before = #overlays
    dims = { w = size[1], h = size[2] }
    observers["osd-dimensions"]("osd-dimensions", dims)
    expect(#overlays == before + 1, size[2] .. "p: redrawn once")
    check(size[1], size[2], size[2] .. "p")
end

-- The same size again changes nothing.
local before = #overlays
observers["osd-dimensions"]("osd-dimensions", dims)
messages["cattube-card"]("count", "4")
expect(#overlays == before, "unchanged size: not added again")

messages["cattube-card"]("next", "Waiting for artwork", "5")
expect(overlays[#overlays][1] == "overlay-remove", "missing artwork: previous picture removed")
messages["cattube-card"]("thumb", "/tmp/next.bgra", "1024", "576")
check(3840, 2160, "late artwork")

messages["cattube-card"]("hide")
expect(overlays[#overlays][1] == "overlay-remove", "hidden: picture removed")

if failed then os.exit(1) end
print("ok")
