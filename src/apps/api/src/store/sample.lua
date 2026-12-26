-- Work only on this host's live, unsampled accepts. A sample covering
-- the whole journal can drop that index in O(1), even after a long outage.
local reg, heartbeat, ledger, index = unpack(KEYS)
local id, process, epoch, stream, region, heartbeat_seq, now = unpack(ARGV)
now = tonumber(now)
local i, s, l = read(reg), read(heartbeat), read(ledger)
local function valid()
    if i.runner_id ~= id or i.runner_process_id ~= process or i.region_id ~= region
        or i.stream_epoch ~= stream or l.ledger_epoch ~= epoch
        or s.heartbeat_seq ~= heartbeat_seq or s.health ~= 'ready'
        or not matches(i,s,{'runner_id','runner_process_id','region_id','stream_epoch'})
        or not matches(s,l,{'runner_id','runner_process_id','region_id','stream_epoch','ledger_epoch'})
        or i.control_rev ~= s.applied_control_rev or uint(i.control_rev) == 0
        or i.last_heartbeat ~= s.heartbeat_seq or uint(i.route_until_ms) <= now then return false end
    local at, expiry = uint(s.heartbeat_at_ms), uint(s.heartbeat_valid_until_ms)
    if at > now or expiry <= now or expiry > at + 60000 or uint(i.route_until_ms) > expiry
        or s.snapshot_seq ~= s.heartbeat_seq or s.snapshot_at_ms ~= s.heartbeat_at_ms
        or s.snapshot_valid_until_ms ~= s.heartbeat_valid_until_ms
        or uint(s.snapshot_seq) <= uint(l.applied_snapshot_seq or '0')
        or uint(s.pending_start_disk_bytes) ~= 0 or uint(s.pending_write_bytes) ~= 0 then return false end
    local cut, through = uint(s.sampled_through), uint(l.applied_through)
    if cut > through or cut < uint(l.sampled_through or l.previous_cut or '0')
        or cut > uint(s.event_seq) or uint(s.acked_seq) > uint(s.event_seq)
        or uint(s.acked_seq) > through or redis.call('hlen',index) ~= uint(l.uncovered_count)
    then return false end
    for _,d in ipairs(dims) do
        uint(s['usage_'..d])
        uint(s['pending_start_'..d])
        local allocated = uint(s['allocated_'..d])
        if uint(i['physical_'..d]) ~= uint(s['physical_'..d])
            or (cut == through and allocated ~= uint(l['allocated_'..d])) then return false end
    end
    return true
end

local function plan()
    if not valid() then return nil end
    local cut, through = uint(s.sampled_through), uint(l.applied_through)
    local old = uint(l.sampled_through or l.previous_cut or '0')
    local remove, cpu, mem = {}, uint(l.uncovered_cpu_milli), uint(l.uncovered_mem_mib)
    local exact = cut == through
    if exact then
        cpu, mem = 0, 0
    elseif cut > old then
        local sum_cpu, sum_mem = 0, 0
        for origin, value in pairs(read(index)) do
            local n = uint(origin)
            if n <= old or n > through then return nil end
            local c, m = string.match(value,'^(%d+):(%d+):0$')
            c, m = uint(c), uint(m)
            sum_cpu, sum_mem = sum_cpu + c, sum_mem + m
            if n <= cut then
                cpu, mem = cpu - c, mem - m
                remove[#remove+1] = origin
            end
        end
        if sum_cpu ~= uint(l.uncovered_cpu_milli) or sum_mem ~= uint(l.uncovered_mem_mib) then return nil end
    end
    return {
        applied_snapshot_seq=s.snapshot_seq, sampled_through=s.sampled_through,
        uncovered_count=decimal(exact and 0 or uint(l.uncovered_count)-#remove),
        uncovered_cpu_milli=decimal(cpu), uncovered_mem_mib=decimal(mem),
        held_estimate_cpu_milli=decimal(uint(l.held_cpu_milli)+cpu),
        held_estimate_mem_mib=decimal(uint(l.held_mem_mib)+mem),
        held_estimate_disk_bytes='0', revision=decimal(uint(l.revision)+1)
    }, remove, exact
end

-- Validate all numbers before mutating either hash. A malformed sample
-- cannot invalidate unrelated candidates or acknowledge a journal event.
local ok, updates, remove, exact = pcall(plan)
if not ok or not updates then return false end
if exact then redis.call('unlink',index)
else for _,origin in ipairs(remove) do redis.call('hdel',index,origin) end end
redis.call('hdel',ledger,'previous_cut')
write(ledger,updates)
return redis.call('hgetall',ledger)
