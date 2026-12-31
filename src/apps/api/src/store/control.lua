local reg, ledger = unpack(KEYS)
local runner, process, region, epoch, plan, expected, drain = unpack(ARGV)
local function get(f) return redis.call('hget',reg,f) end
for _,key in ipairs(KEYS) do
    if redis.call('hget',key,'runner_id') ~= runner or redis.call('hget',key,'region_id') ~= region
        or redis.call('hget',key,'runner_process_id') ~= process then return 0 end
end
if redis.call('hget',ledger,'ledger_epoch') ~= epoch
    or redis.call('hget',ledger,'stream_epoch') ~= get('stream_epoch') then return 0 end
local owner, rev = get('drain_plan_id'), get('control_rev')
-- Redis does not roll back an earlier write when a later increment fails.
local revision = redis.call('hget',ledger,'revision')
if not revision or not string.match(revision,'^[1-9]%d*$')
    or tonumber(revision) >= 9007199254740991 then return 0 end
if KEYS[3] then
    -- Reject changes to the exact registration, ledger and heartbeat that
    -- the caller checked. A second writer must read the first decision.
    for n,key in ipairs(KEYS) do
        local fields = cjson.decode(ARGV[7+n])
        local actual = redis.call('hgetall',key)
        for k=1,#actual,2 do
            if fields[actual[k]] ~= actual[k+1] then return 0 end
            fields[actual[k]] = nil
        end
        if next(fields) then return 0 end
    end
    local clock = redis.call('time')
    local now = clock[1]*1000 + math.floor(clock[2]/1000)
    if tonumber(get('route_until_ms')) <= now
        or tonumber(redis.call('hget',KEYS[3],'snapshot_valid_until_ms')) <= now then return 0 end
    if ARGV[11] then
        if now >= tonumber(ARGV[11]) then return 0 end
    else
        if owner ~= plan or drain ~= '1' or get('draining') ~= '1' then return 0 end
        if get('retiring') == '1' and tonumber(rev) == tonumber(expected)+1 then return rev end
        if rev ~= expected or get('retiring') ~= '0' then return 0 end
        local version = redis.call('hincrby',reg,'control_rev',1)
        redis.call('hset',reg,'retiring',1)
        redis.call('hincrby',ledger,'revision',1)
        return version
    end
end
if get('retiring') ~= '0' then return 0 end
-- A retry delivers the original decision, including after an RPC timeout.
if owner == plan and get('draining') == drain and tonumber(rev) == tonumber(expected)+1 then
    return rev
end
-- A verified cancellation can occupy the next revision before a late
-- stop. A direct library call cannot advance an already open Runner.
local seal = drain == '0' and KEYS[3] and ARGV[11] and get('draining') == '0' and owner ~= plan
if rev ~= expected or (drain == '1' and get('draining') ~= '0')
    or (drain == '0' and not seal and (get('draining') ~= '1' or owner ~= plan)) then return 0 end
local version = redis.call('hincrby',reg,'control_rev',1)
redis.call('hset',reg,'draining',drain,'drain_plan_id',plan)
redis.call('hincrby',ledger,'revision',1)
return version
