vise.log("[VCC-DIAG] script started; loading helper modules")
local PromptHub = require("prompt_hub")
local ListMenu = require("list_menu_helpers")
vise.log("[VCC-DIAG] helper modules loaded")

local FOCUS_EVENT = "vice_city_companion:focus"
local COMMAND_EVENT = "vice_city_companion:command"

local current_hex: string? = nil
local pending_hex: string? = nil
local focus_pending = false
local menu_target: string? = nil
local menu_page: string? = nil
local prompt: any = nil
local last_logged_focus: string? = nil
local tick_logged = false
local ride_menu_blocked = false
local ride_command_pending = false

local function valid_hex(value: any): boolean
    return type(value) == "string"
        and #value == 32
        and string.match(value, "^[0-9a-fA-F]+$") ~= nil
end

local function decode_handle(value: string): string?
    if not valid_hex(value) then
        return nil
    end

    local bytes = {}
    for index = 1, 32, 2 do
        local byte = tonumber(string.sub(value, index, index + 1), 16)
        if byte == nil then
            return nil
        end
        table.insert(bytes, string.char(byte))
    end

    local handle = table.concat(bytes)
    if #handle ~= 16 then
        return nil
    end
    return handle
end

local function emit(command: string, target: string)
    local ok = vise.events.emit(COMMAND_EVENT, {
        command = command,
        entity = target,
    })
    if not ok then
        vise.log("Vice City Companion: failed to emit " .. command)
    end
end

local function open_main(): boolean
    local ok, why = ListMenu.open({ "Follow", "Stay", "Sit", "Lie Down", "More" })
    if not ok then
        vise.log("Vice City Companion: main menu failed: " .. tostring(why))
        return false
    end
    menu_page = "main"
    return true
end

local function open_more(): boolean
    local ok, why = ListMenu.open({ "Ride / Get out", "Sniff", "Dig", "Back" })
    if not ok then
        vise.log("Vice City Companion: More menu failed: " .. tostring(why))
        return false
    end
    menu_page = "more"
    return true
end

local function finish_menu()
    if ListMenu.is_open() then
        ListMenu.close()
    end

    local old_target = menu_target
    menu_target = nil
    menu_page = nil

    if old_target ~= nil then
        emit("menu_close", old_target)
    end

    if prompt ~= nil then
        prompt:set_enabled(
            not ride_menu_blocked
                and not ride_command_pending
                and current_hex ~= nil
                and current_hex == old_target
        )
    end
end

local function dispatch(command: string)
    local target = menu_target
    -- Dispatch to the companion captured when this menu session opened.
    vise.log("[VCC-DIAG] dispatch command=" .. command .. " target=" .. tostring(target) .. " current=" .. tostring(current_hex))
    if target == nil or target ~= current_hex then
        finish_menu()
        return
    end
    if command == "ride" then
        -- Keep the prompt hidden until Rust confirms the resulting ride state.
        ride_command_pending = true
        prompt:set_enabled(false)
    end

    emit(command, target)
    finish_menu()
end

local function apply_focus(next_hex: string?)
    -- Proximity focus can move between dogs while the list is open.
    -- Freeze the live focus until finish_menu() releases the captured target.
    if menu_target ~= nil then
        return
    end

    if ride_menu_blocked or ride_command_pending then
        current_hex = nil
        prompt:set_enabled(false)
        return
    end

    if next_hex == current_hex then
        prompt:set_enabled(current_hex ~= nil)
        return
    end

    current_hex = next_hex
    if current_hex == nil then
        prompt:set_enabled(false)
        return
    end

    local binary = decode_handle(current_hex)
    if binary == nil then
        current_hex = nil
        prompt:set_enabled(false)
        return
    end

    prompt:set_entity(binary, 0.0, 0.0, 0.0)
    prompt:set_enabled(true)
    vise.log("[VCC-DIAG] prompt enabled for focused companion " .. current_hex)
end

prompt = PromptHub.register({
    id = "vice_city_companion.command",
    text = "COMMAND COMPANION",
    range = 3.0,
    priority = 80,
    group = "world",
    enabled = false,
    on_press = function(_entry)
        if current_hex == nil or menu_target ~= nil then
            return
        end
        -- Capture the focused companion before opening the list. Every
        -- selection in this menu session belongs to this entity.
        menu_target = current_hex
        emit("menu_open", menu_target)
        prompt:set_enabled(false)
        if not open_main() then
            local old_target = menu_target
            menu_target = nil
            menu_page = nil
            emit("menu_close", old_target)
            prompt:set_enabled(current_hex ~= nil)
        end
    end,
})

local focus_listener = vise.events.on(FOCUS_EVENT, function(payload: any)
    if type(payload) ~= "table" then
        vise.log("[VCC-DIAG] focus event had non-table payload")
        return
    end
    -- Rust reports this state when a rider is attached/detached or
    -- when the player enters/leaves a vehicle. Close any existing list
    -- immediately while the rider and player are both in a vehicle.
    local blocked = payload.ride_menu_blocked
    if type(blocked) == "boolean" then
        ride_menu_blocked = blocked
        ride_command_pending = false

        if blocked then
            pending_hex = nil
            focus_pending = true
            if menu_target ~= nil then
                finish_menu()
            else
                current_hex = nil
                prompt:set_enabled(false)
            end
            return
        end
    end

    local entity = payload.entity
    if entity ~= last_logged_focus then
        vise.log("[VCC-DIAG] focus event entity=" .. tostring(entity))
        last_logged_focus = entity
    end
    if entity == "" then
        pending_hex = nil
        focus_pending = true
    elseif valid_hex(entity) then
        pending_hex = entity
        focus_pending = true
    end
end)

local function handle_list(event: string?, row: number?)
    if event == nil or row == nil or event == "blocked" then
        return
    end

    if event == "picked" then
        -- Low-volume trace of the row reported by the list-menu helper.
        vise.log("[VCC-DIAG] picked page=" .. tostring(menu_page) .. " row=" .. tostring(row))
    end

    if menu_page == "main" then
        if event == "back" then
            finish_menu()
        elseif event == "picked" then
            if row == 1 then
                dispatch("follow")
            elseif row == 2 then
                dispatch("stay")
            elseif row == 3 then
                dispatch("sit")
            elseif row == 4 then
                dispatch("lie_down")
            elseif row == 5 and not open_more() then
                finish_menu()
            end
        end
        return
    end

    if menu_page == "more" then
        if event == "back" then
            if not open_main() then
                finish_menu()
            end
        elseif event == "picked" then
            if row == 1 then
                dispatch("ride")
            elseif row == 2 then
                dispatch("sniff")
            elseif row == 3 then
                dispatch("dig")
            elseif row == 4 and not open_main() then
                finish_menu()
            end
        end
    end
end

vise.on_tick(function(dt: number)
    if not tick_logged then
        tick_logged = true
        vise.log("[VCC-DIAG] tick callback running")
    end

    if focus_pending then
        focus_pending = false
        apply_focus(pending_hex)
        pending_hex = nil
    end

    -- VISE requires ListMenu.update on every tick, even while no list is open.
    local event, row = ListMenu.update()
    handle_list(event, row)
    PromptHub.tick(dt)
end)

if type(vise.on_unload) == "function" then
    vise.on_unload(function(reason: string)
        if reason ~= "shutdown" then
            ListMenu.close()
        end
        if focus_listener ~= nil and vise.events.off ~= nil then
            pcall(vise.events.off, focus_listener)
        end
    end)
end
