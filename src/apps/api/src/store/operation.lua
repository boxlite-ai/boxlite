-- All keys share the operation bucket. The box ID carries its creation bucket.
local op, checks, creating, queue, limit = unpack(KEYS)
local rev, pod, id, data, due, state, now, deadline, mode, timing, check = unpack(ARGV)
local create = ARGV[12] ~= '' and cjson.decode(ARGV[12])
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
if timing == 'live' and tonumber(now) >= tonumber(deadline) then return 'conflict' end
-- Each Pod owns its waiters. All Pods in this slice share the organisation's
-- grant. Expiry goes through the owner/revision check like any other exit.
local waiting = rev ~= '0' and redis.call('hget',op,'state') == 'wait'
if waiting or state == 'wait' then
    -- The request can spend its remaining queue budget in transit to this slot.
    local clock = redis.call('time')
    local at = math.max(tonumber(now), tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000))
    local function counter(field)
        local value = redis.call('hget',limit,field)
        if value and string.match(value,'^%d+$') then
            local n = tonumber(value)
            if n <= 9007199254740991 and string.format('%.0f',n) == value then return n end
        end
    end
    local score = redis.call('zscore',queue,id)
    if not waiting and not score and redis.call('exists',limit) == 0 then
        return 'missing_grant'
    end
    local count = counter('queued_count')
    if not count or waiting ~= (score ~= false) then return 'unknown' end
    if state == 'wait' then
        if at >= tonumber(due) then return 'expired' end
        if not waiting then
            local version, granted = counter('limit_version'), counter('queue_granted')
            if not version or version == 0 or not granted then return 'unknown' end
            if count >= granted then return 'full' end
            redis.call('hincrby',limit,'queued_count',1)
            redis.call('zadd',queue,due,id)
        end
    else
        if count == 0 then return 'unknown' end
        if timing == 'live' and at >= tonumber(score) then return 'expired' end
        redis.call('hincrby',limit,'queued_count',-1)
        redis.call('zrem',queue,id)
    end
end
if creating ~= op and rev == '0' then redis.call('set',creating,id) end
local previous = redis.call('hget',op,'check')
if previous then redis.call('zrem',checks,previous) end
-- A page read can straddle promotion or requeue. Publish the public
-- operation at the same revision as the index, count and recovery data.
local fields = create or {}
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
