-- Work only on this host's live, unsampled accepts. A sample covering
-- the whole journal can drop that index in O(1), even after a long outage.
local function valid(i,s,l,index,id,process,epoch,stream,region,heartbeat_seq,now)
    if i.runner_id ~= id or i.runner_process_id ~= process or i.region_id ~= region
        or i.stream_epoch ~= stream or l.ledger_epoch ~= epoch
        or s.heartbeat_seq ~= heartbeat_seq or s.health ~= 'ready'
        or not matches(i,s,{'runner_id','runner_process_id','region_id','stream_epoch'})
        or not matches(s,l,{'runner_id','runner_process_id','region_id','stream_epoch','ledger_epoch'})
        or i.control_rev ~= s.applied_control_rev or uint(i.control_rev) == 0
        or i.last_heartbeat ~= s.heartbeat_seq or uint(i.route_until_ms) <= now then return false end
    if uint(i.boot_seq) == 0 or i.rpc_version ~= 'dispatch-v1'
        or not i.binary_digest or not i.image_digest then return false end
    local supported = false
    for _,name in ipairs(cjson.decode(i.supported_wire_formats)) do
        if name == 'prost-v1' then supported = true end
    end
    if not supported then return false end
    local at, expiry = uint(s.heartbeat_at_ms), uint(s.heartbeat_valid_until_ms)
    if at > now or expiry <= now or expiry > at + 60000 or uint(i.route_until_ms) ~= expiry
        or s.snapshot_seq ~= s.heartbeat_seq or s.snapshot_at_ms ~= s.heartbeat_at_ms
        or s.snapshot_valid_until_ms ~= s.heartbeat_valid_until_ms
        or uint(s.snapshot_seq) < uint(l.applied_snapshot_seq or '0')
        or (s.accepting_create ~= '0' and s.accepting_create ~= '1')
        or (s.accepting_start ~= '0' and s.accepting_start ~= '1')
        or (s.retiring ~= '0' and s.retiring ~= '1') or (s.retired ~= '0' and s.retired ~= '1')
        or uint(s.pending_start_disk_bytes) ~= 0 or uint(s.pending_write_bytes) ~= 0 then return false end
    local cut, through = uint(s.sampled_through), uint(l.applied_through)
    local event = uint(s.event_seq)
    if cut > through or cut < uint(l.sampled_through or l.previous_cut or '0')
        or cut > event or uint(s.acked_seq) > event or uint(s.pending_exec_events) > 4294967295
        or uint(s.acked_seq) > through or redis.call('hlen',index) ~= uint(l.uncovered_count)
    then return false end
    for _,d in ipairs(dims) do
        uint(s['usage_'..d])
        uint(s['pending_start_'..d])
        if d ~= 'disk_bytes' then
            uint(s['host_overhead_'..d])
            uint(s['reserved_'..d])
        end
        local allocated = uint(s['allocated_'..d])
        -- The Runner reads allocation at event_seq, possibly after the load
        -- measurement. Only matching journal positions can be compared.
        local physical = uint(s['physical_'..d])
        if physical == 0 or (d ~= 'disk_bytes' and (uint(i['physical_'..d]) ~= physical
            or (event == through and allocated ~= uint(l['allocated_'..d])))) then return false end
    end
    return true
end

local function plan(i,s,l,index,id,process,epoch,stream,region,seq,now,policy)
    if not valid(i,s,l,index,id,process,epoch,stream,region,seq,now) then return nil end
    if s.snapshot_seq == l.applied_snapshot_seq then
        -- A bind can see a sample already adopted by a peer.
        if s.sampled_through ~= l.sampled_through or s.physical_disk_bytes ~= i.physical_disk_bytes
            or uint(l.held_estimate_cpu_milli) ~= uint(l.held_cpu_milli) + uint(l.uncovered_cpu_milli)
            or uint(l.held_estimate_mem_mib) ~= uint(l.held_mem_mib) + uint(l.uncovered_mem_mib)
            or uint(l.held_estimate_disk_bytes) ~= 0 then
            return nil
        end
        return true
    end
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
    local updates = {
        applied_snapshot_seq=s.snapshot_seq, sampled_through=s.sampled_through,
        uncovered_count=decimal(exact and 0 or uint(l.uncovered_count)-#remove),
        uncovered_cpu_milli=decimal(cpu), uncovered_mem_mib=decimal(mem),
        held_estimate_cpu_milli=decimal(uint(l.held_cpu_milli)+cpu),
        held_estimate_mem_mib=decimal(uint(l.held_mem_mib)+mem),
        held_estimate_disk_bytes='0', revision=decimal(uint(l.revision)+1)
    }
    if not l.policy_version and policy ~= '' then updates.policy_version = policy end
    return updates, remove, exact
end

-- The replica and the final reservation use the same host-slot checks.
-- A malformed sample cannot mutate the ledger or acknowledge a journal event.
local function adopt(reg,hb,ledger,index,id,process,epoch,stream,region,seq,now,policy)
    local i, s, l = read(reg), read(hb), read(ledger)
    local clock = redis.call('time')
    local at = math.max(tonumber(now), clock[1]*1000 + math.floor(clock[2]/1000))
    local ok, updates, remove, exact = pcall(plan,i,s,l,index,id,process,epoch,stream,region,seq,at,policy)
    if not ok or not updates then return false end
    if updates == true then return true end
    if exact then redis.call('unlink',index)
    else for _,origin in ipairs(remove) do redis.call('hdel',index,origin) end end
    redis.call('hdel',ledger,'previous_cut')
    redis.call('hset',reg,'physical_disk_bytes',s.physical_disk_bytes)
    write(ledger,updates)
    return true
end
