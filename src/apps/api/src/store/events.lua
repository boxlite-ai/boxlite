-- The acknowledgement is the contiguous committed prefix. Replaying any
-- prefix after a lost reply cannot charge the same event twice.
local reg, ledger, known, uncovered = unpack(KEYS)
local process, stream, epoch, events, runner, region = unpack(ARGV)
local function get(k,f) return redis.call('hget',k,f) end
local function number(k,f) return tonumber(get(k,f) or 0) end
local function inc(k,f,n) redis.call('hincrby',k,f,n) end
if get(reg,'runner_id') ~= runner or get(ledger,'runner_id') ~= runner
    or get(reg,'region_id') ~= region or get(ledger,'region_id') ~= region
    or get(reg,'runner_process_id') ~= process or get(ledger,'runner_process_id') ~= process
    or get(reg,'stream_epoch') ~= stream or get(ledger,'stream_epoch') ~= stream
    or get(ledger,'ledger_epoch') ~= epoch
    or redis.call('hlen',uncovered) ~= tonumber(get(ledger,'uncovered_count')) then return {-1,0} end
local cut = tonumber(get(ledger,'sampled_through') or get(ledger,'previous_cut') or '0')
local sampled = get(ledger,'applied_snapshot_seq')
local function estimate(cpu,mem)
    if sampled then
        inc(ledger,'held_estimate_cpu_milli',cpu)
        inc(ledger,'held_estimate_mem_mib',mem)
    end
end
local function vector(cpu,mem)
    return string.format('%.0f:%.0f:0',cpu,mem)
end
local ack = number(ledger,'applied_through')
local first = ack
for i,e in ipairs(cjson.decode(events)) do
    local a, box = KEYS[2*i+3], KEYS[2*i+4]
    if e.seq > ack + 1 then break end
    if e.seq == ack + 1 then
        if get(a,'state') ~= 'bound' or get(a,'box') ~= e.box or get(a,'org') ~= e.org or get(a,'op') ~= e.op
            or get(a,'hold') ~= e.hold or redis.call('sismember',known,e.process) ~= 1 then break end
        local kind = get(a,'kind')
        local owner, run = get(a,'owner'), get(a,'run')
        local cpu, mem, disk = number(box,'cpu'), number(box,'mem'), number(box,'disk')
        if e.occupy then
            if kind ~= 'Create' and kind ~= 'Start' then break end
            if kind == 'Create' and not get(a,'terminal') then break end
            if get(a,'process') ~= e.process or get(a,'occupy_seq')
                or (get(a,'expected_seq') and number(a,'expected_seq') ~= e.seq)
                or cpu ~= 0 or mem ~= 0 or e.cpu ~= number(a,'cpu') or e.mem ~= number(a,'mem')
                or (kind == 'Create' and (disk ~= 0 or e.disk ~= number(a,'disk')))
                or (kind == 'Start' and (e.disk ~= 0 or get(box,'owner') ~= owner
                    or number(box,'run')+1 ~= tonumber(run))) then break end
            -- Create transfers its estimate from the hold. Start has no hold.
            local origin = string.format('%.0f',e.seq)
            if get(uncovered,origin) then break end
            redis.call('hset',uncovered,origin,vector(e.cpu,e.mem))
            inc(ledger,'uncovered_count',1)
            inc(ledger,'uncovered_cpu_milli',e.cpu)
            inc(ledger,'uncovered_mem_mib',e.mem)
            if kind == 'Create' then
                inc(ledger,'held_cpu_milli',-e.cpu)
                inc(ledger,'held_mem_mib',-e.mem)
                inc(ledger,'holds',-1)
            else
                estimate(e.cpu,e.mem)
            end
            redis.call('hset',a,'occupy_seq',origin)
            redis.call('hset',box,'owner',owner,'run',run,'launch',a,'accepted_seq',origin)
            redis.call('hdel',box,'released_launch')
        else
            -- A late release of a retained disk or previous run must never
            -- subtract compute allocated by a newer Start on the same Box.
            if get(box,'owner') ~= owner or get(box,'run') ~= run then break end
            local launch = get(box,'launch')
            if not launch or ((kind == 'Create' or kind == 'Start')
                and (not get(a,'occupy_seq') or a ~= launch)) then break end
            if e.cpu > cpu or e.mem > mem or e.disk > disk
                or (e.cpu == 0 and e.mem == 0 and e.disk == 0)
                or (e.cpu > 0 and (e.cpu ~= cpu or e.mem ~= mem))
                or (e.cpu == 0 and e.mem ~= 0)
                or (kind == 'Stop' and e.disk > 0)
                or (kind == 'Delete' and e.cpu == 0
                    and (cpu ~= 0 or mem ~= 0 or get(box,'released_launch') ~= launch)) then break end
            if e.cpu > 0 then
                local origin = get(box,'accepted_seq')
                if not tonumber(origin) then break end
                if tonumber(origin) > cut then
                    if get(uncovered,origin) ~= vector(e.cpu,e.mem) then break end
                    redis.call('hdel',uncovered,origin)
                    inc(ledger,'uncovered_count',-1)
                    inc(ledger,'uncovered_cpu_milli',-e.cpu)
                    inc(ledger,'uncovered_mem_mib',-e.mem)
                    estimate(-e.cpu,-e.mem)
                end
            end
            redis.call('hset',a,'release_seq',e.seq)
            -- Keep the matched release with the retained disk. A disk-only
            -- Destroy must carry this proof forward before the Box key goes away.
            if e.cpu > 0 then redis.call('hset',box,'released_launch',launch) end
            -- Runner journals a spontaneous exit against the launch itself.
            -- Persist the check in this host slot before advancing the prefix.
            if e.cpu > 0 and e.disk == 0 and a == launch then
                local run_id = table.concat({e.org,e.box,owner,run,stream,epoch},':')
                redis.call('zadd',KEYS[#KEYS],0,run_id..'|'..a)
                redis.call('hset',ledger,'pending_exits','1')
            end
            if e.cpu > 0 or kind == 'Delete' then redis.call('hset',a,'released_launch',launch) end
            inc(a,'released_cpu',e.cpu)
            inc(a,'released_mem',e.mem)
            inc(a,'released_disk',e.disk)
        end
        local sign = e.occupy and 1 or -1
        inc(ledger,'allocated_cpu_milli',sign*e.cpu)
        inc(ledger,'allocated_mem_mib',sign*e.mem)
        -- The per-Box disk balance proves retention and cleanup. Only compute
        -- consumes the host's scheduling budget.
        inc(box,'cpu',sign*e.cpu)
        inc(box,'mem',sign*e.mem)
        inc(box,'disk',sign*e.disk)
        if number(box,'cpu') == 0 and number(box,'disk') == 0 then redis.call('del',box) end
        ack = e.seq
        redis.call('hset',ledger,'applied_through',ack)
        inc(ledger,'revision',1)
    end
end
return {ack,ack-first}
