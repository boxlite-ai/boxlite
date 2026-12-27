-- Only a new heartbeat from the registered process can extend a live route.
-- Zero is the first heartbeat after verification. An expired route requires
-- the API to verify the VM again before accepting another heartbeat.
local function route(reg, hb, process, stream, runner, region, epoch, now)
    -- Proxy queuing can outlive a heartbeat after the API reads its clock.
    local clock = redis.call('time')
    now = math.max(now, clock[1]*1000 + math.floor(clock[2]/1000))
    local function get(k,f) return redis.call('hget',k,f) end
    local function uint(k,f)
        local value = get(k,f)
        if value and string.match(value,'^%d+$') and tonumber(value) <= 9007199254740991 then
            return tonumber(value)
        end
    end
    for _,key in ipairs({reg,hb}) do
        if get(key,'runner_id') ~= runner or get(key,'region_id') ~= region
            or get(key,'runner_process_id') ~= process or get(key,'stream_epoch') ~= stream
        then return 0 end
    end
    local seq, last = uint(hb,'heartbeat_seq'), uint(reg,'last_heartbeat')
    local at, expiry = uint(hb,'heartbeat_at_ms'), uint(reg,'route_until_ms')
    local deadline = uint(hb,'heartbeat_valid_until_ms')
    if get(hb,'ledger_epoch') ~= epoch or not seq or seq == 0 or not last or seq < last
        or not at or at > now or not deadline or deadline <= now or deadline > at + 60000
        or seq ~= uint(hb,'snapshot_seq') or at ~= uint(hb,'snapshot_at_ms')
        or deadline ~= uint(hb,'snapshot_valid_until_ms')
        or not expiry or (expiry ~= 0 and expiry <= now) then return 0 end
    if seq == last then
        if deadline ~= expiry then return 0 end
    else
        if deadline < expiry then return 0 end
        redis.call('hset',reg,'last_heartbeat',get(hb,'heartbeat_seq'),
            'route_until_ms',get(hb,'heartbeat_valid_until_ms'))
    end
    return deadline
end
