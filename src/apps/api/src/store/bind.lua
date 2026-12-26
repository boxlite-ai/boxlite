-- A newer row can still qualify. Recheck the current host before writing.
-- Close also leaves a tombstone if recovery won the race before reservation.
local reg, hb, ledger, attempt = unpack(KEYS)
local command, process, stream, epoch, rev, heartbeat, now, org, box, kind, hold, token, cpu, mem, disk, id, owner, run = unpack(ARGV)
local cpu_bps, mem_bps = tonumber(ARGV[19]), tonumber(ARGV[20])
local ack = ARGV[25]
local policy, control = ARGV[26], ARGV[27]
local function get(k,f) return redis.call('hget',k,f) end
local function inc(k,f,n) redis.call('hincrby',k,f,n) end
local function hold_compute(cpu, mem, count)
    inc(ledger,'held_cpu_milli',cpu)
    inc(ledger,'held_mem_mib',mem)
    inc(ledger,'holds',count)
    if get(ledger,'applied_snapshot_seq') then
        inc(ledger,'held_estimate_cpu_milli',cpu)
        inc(ledger,'held_estimate_mem_mib',mem)
    end
    inc(ledger,'revision',1)
end
if get(ledger,'stream_epoch') ~= stream or get(ledger,'ledger_epoch') ~= epoch then return {-1,0} end
local state = get(attempt,'state')
if state == 'closed' then return {command == 'close' and 1 or 0,0} end
if state and (get(attempt,'token') ~= token or get(attempt,'hold') ~= hold
    or get(attempt,'org') ~= org or get(attempt,'box') ~= box or get(attempt,'op') ~= id
    or get(attempt,'process') ~= process or get(attempt,'kind') ~= kind
    or get(attempt,'owner') ~= owner or get(attempt,'run') ~= run) then return {-1,0} end
if command == 'close' then
    if state and (get(attempt,'terminal') or get(attempt,'occupy_seq') or get(attempt,'release_seq')) then return {-1,0} end
    if state and kind == 'Create' then
        hold_compute(-tonumber(get(attempt,'cpu')),-tonumber(get(attempt,'mem')),-1)
    end
    redis.call('hset',attempt,'state','closed')
    redis.call('expire',attempt,86400)
    return {1,0}
end
if state then return {1,ack} end
if get(reg,'runner_process_id') ~= process or get(ledger,'runner_process_id') ~= process then return {0,0} end
if kind == 'Create' or kind == 'Start' then
    local minimum, required, runner, region = unpack(ARGV,21)
    local function uint(k,f)
        local value = get(k,f)
        if value and string.match(value,'^%d+$') then
            local n = tonumber(value)
            if n <= 9007199254740991 then return n end
        end
    end
    local revision, current = uint(ledger,'revision'), uint(hb,'heartbeat_seq')
    local through, seen = uint(ledger,'applied_through'), uint(hb,'acked_seq')
    if not revision or revision < tonumber(rev) or not current or current < tonumber(heartbeat)
        or not through or through < tonumber(ack) or not seen or seen > through
        or get(reg,'tag') ~= 'default'
        or get(reg,'draining') ~= '0' or get(reg,'retiring') ~= '0'
        or get(reg,'control_rev') ~= control or control == '0'
        or policy == '0' or (get(ledger,'policy_version') and
            (not uint(ledger,'policy_version') or uint(ledger,'policy_version') > tonumber(policy)))
        or get(hb,'draining') ~= '0' or get(hb,'retiring') ~= '0'
        or get(hb,'accepting_'..string.lower(kind)) ~= '1'
    then return {0,0} end
    if get(ledger,'runner_id') ~= runner or get(ledger,'region_id') ~= region
        or route(reg,hb,process,stream,runner,region,tonumber(now)) == 0 then return {0,0} end

    local function array(encoded)
        local ok, items = pcall(cjson.decode,encoded)
        if ok and type(items) == 'table' then return items end
        return {}
    end
    local healthy = {}
    for _,service in ipairs(array(get(hb,'service_health'))) do
        if type(service) == 'table' and type(service.service_name) == 'string'
            and service.healthy == true then healthy[service.service_name] = true end
    end
    if not healthy.runtime or not healthy.disk then return {0,0} end
    local caps = get(reg,'capabilities')
    if not caps or caps ~= get(hb,'capabilities') then return {0,0} end
    local supported = {}
    for _,cap in ipairs(array(caps)) do supported[cap] = true end
    for _,cap in ipairs(cjson.decode(required)) do if not supported[cap] then return {0,0} end end

    local function usage(dim, need, bps)
        local total = uint(reg,'physical_'..dim)
        local fixed, overhead = uint(hb,'reserved_'..dim), uint(hb,'host_overhead_'..dim)
        local allocated, held = uint(ledger,'allocated_'..dim), uint(ledger,'held_'..dim)
        if not total or total <= need or total ~= uint(hb,'physical_'..dim)
            or not fixed or not overhead or not allocated or not held then return nil end
        local net = math.max(0, total - fixed - overhead)
        -- Split before multiplying to preserve integer precision at large capacities.
        local budget = math.floor(net / 10000) * bps + math.floor((net % 10000) * bps / 10000)
        local used = allocated + held
        if budget <= 9007199254740991 and budget - used >= need then
            return used / math.max(1,budget)
        end
    end
    local cpu_usage = usage('cpu_milli',tonumber(cpu),cpu_bps)
    local mem_usage = usage('mem_mib',tonumber(mem),mem_bps)
    if not cpu_usage or not mem_usage then return {0,0} end
    if kind == 'Create' then
        local score = host_score(uint(hb,'cpu_util_pct'), uint(hb,'mem_util_pct'),
            uint(hb,'disk_used_bytes'), uint(hb,'disk_total_bytes'), uint(hb,'cpu_load_avg'),
            cpu_usage, mem_usage, uint(ledger,'holds'))
        if not score or score < tonumber(minimum) then return {0,0} end
    end
    -- This prefix predates the reservation even if ranking lagged behind.
    ack = through
    redis.call('hset',attempt,'policy_version',policy,'control_rev',control)
    if get(ledger,'policy_version') ~= policy then
        redis.call('hset',ledger,'policy_version',policy)
        inc(ledger,'revision',1)
    end
end
redis.call('hset',attempt,'state','bound','op',id,'org',org,'box',box,'process',process,
    'kind',kind,'hold',hold,'token',token,'cpu',cpu,'mem',mem,'disk',disk,'owner',owner,'run',run)
if kind == 'Create' then
    hold_compute(cpu,mem,1)
end
return {1,ack}
