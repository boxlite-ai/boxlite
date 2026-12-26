-- All keys share the operation bucket. The box ID carries its creation bucket.
local op, checks, creating, queue, limit, holds, owners, pending, quota = unpack(KEYS)
local rev, pod, id, data, due, state, now, deadline, mode, timing, check, projection, charge, box, version, expires = unpack(ARGV)
local create = projection ~= '' and cjson.decode(projection)
if rev == '0' then
    if redis.call('exists',op) == 1 then
        if mode == 'replay' then return redis.call('hget',op,'data') end
        return 'conflict'
    end
    if creating ~= op and redis.call('exists',creating) == 1 then return 'conflict' end
elseif redis.call('hget',op,'pod') ~= pod then
    return 'conflict'
elseif redis.call('hget',op,'rev') ~= rev then
    -- A peer can finish the same cancellation before the HTTP handler.
    -- The bytes include the next revision, attempt and response. Do not
    -- rewrite the record, move the expiry or touch the queue a second time.
    if state == 'done' and redis.call('hget',op,'data') == data then return 'saved' end
    return 'conflict'
end
local clock = redis.call('time')
local at = math.max(tonumber(now), tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000))
if timing == 'live' and at >= tonumber(deadline) then return 'conflict' end

-- Validate both the queue and the quota before changing either one.
local function counter(key, field)
    local value = redis.call('hget',key,field)
    if value and string.match(value,'^%d+$') then
        local n = tonumber(value)
        if n <= 9007199254740991 and string.format('%.0f',n) == value then return n end
    end
end
if version ~= '' then
    if not tonumber(version) then return version end
    if at >= tonumber(expires) then return 'quota_stale' end
    local active = counter(quota, 'quota_version')
    if active and active > tonumber(version) then return 'quota_stale' end
    if active ~= tonumber(version) or redis.call('hget',quota,'frozen') == '1' then return 'quota_refresh' end
end
local waiting = rev ~= '0' and redis.call('hget',op,'state') == 'wait'
if charge ~= '' or waiting or state == 'wait' then
    local revision = counter(quota,'revision')
    if redis.call('hexists',quota,'revision') == 1 and (not revision or revision > M-2) then
        return 'unknown'
    end
    local held = counter(quota,'held')
    local used = counter(quota,'used')
    if not receipts_match(holds, owners, pending, limit, checks, held, used) then
        return 'quota_repair'
    end
    local receipt = redis.call('hget',holds,box)
    if charge == 'check' or charge == 'hold' then
        local granted = counter(quota,'granted')
        if not granted then return 'quota_refresh' end
        if used + held >= granted then return 'quota_depleted' end
        if receipt or redis.call('hexists',owners,box) == 1 then return 'conflict' end
    elseif charge == 'commit' and redis.call('hget',op,'deleted') == box then
        charge = ''
    elseif charge ~= '' and receipt ~= id then
        return 'unknown'
    end
end
-- Each Pod owns its waiters. All Pods in this slice share the organisation's
-- grant. Expiry goes through the owner/revision check like any other exit.
if waiting or state == 'wait' then
    local score = redis.call('zscore',queue,id)
    if not waiting and not score and redis.call('exists',limit) == 0 then
        return 'missing_grant'
    end
    local count = counter(limit,'queued_count')
    if not count then
        if redis.call('exists',limit) == 0 then return 'unknown' end
        return 'quota_repair'
    end
    if waiting ~= (score ~= false) then return 'unknown' end
    if state == 'wait' then
        if at >= tonumber(due) then return 'expired' end
        if not waiting then
            local version, granted = counter(limit,'limit_version'), counter(limit,'queue_granted')
            if not version or version == 0 or not granted then return 'unknown' end
            if count >= granted then return 'full' end
            redis.call('hincrby',limit,'queued_count',1)
            redis.call('zadd',queue,due,id)
            redis.call('hset',pending,id,box)
            redis.call('hincrby',quota,'revision',1)
        end
    else
        if count == 0 then return 'unknown' end
        if timing == 'live' and at >= tonumber(score) then return 'expired' end
        redis.call('hincrby',limit,'queued_count',-1)
        redis.call('zrem',queue,id)
        redis.call('hdel',pending,id)
        redis.call('hincrby',quota,'revision',1)
    end
end
if charge == 'hold' then
    redis.call('hset',holds,box,id)
    redis.call('hset',pending,id,box)
    redis.call('hincrby',quota,'held',1)
    redis.call('hincrby',quota,'revision',1)
elseif charge == 'commit' or charge == 'return' then
    redis.call('hdel',holds,box)
    if state ~= 'wait' then redis.call('hdel',pending,id) end
    redis.call('hincrby',quota,'held',-1)
    if charge == 'commit' then
        redis.call('hset',owners,box,id)
        index_receipts(checks,owners)
        redis.call('hincrby',quota,'used',1)
    end
    redis.call('hincrby',quota,'revision',1)
end
if waiting or state == 'wait' or charge == 'hold' or charge == 'commit' or charge == 'return' then
    index_receipts(checks,pending)
end
if creating ~= op and rev == '0' then redis.call('set',creating,id) end
local previous = redis.call('hget',op,'check')
if previous then redis.call('zrem',checks,previous) end
-- A page read can straddle promotion or requeue. Publish the public
-- operation at the same revision as the index, count and recovery data.
local fields = create or {}
if not fields.quota_hold_id then redis.call('hdel',op,'quota_hold_id') end
if waiting and state ~= 'wait' then
    redis.call('hdel',op,'pod_uid','enqueued_ms','deadline_ms')
elseif state == 'wait' and rev ~= '0' then
    redis.call('hdel',op,'target_region_id','runner_id','hold_id')
end
fields.data, fields.rev, fields.pod, fields.check, fields.state = data, tonumber(rev)+1, pod, check, state
write(op,fields)
if state == 'done' then
    redis.call('expire',op,86400)
    if creating ~= op then redis.call('del',creating) end
else
    redis.call('zadd',checks,due,check)
end
return 'saved'
