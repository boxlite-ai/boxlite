-- Only the first claim sets the TTL. Heartbeat expiry never grants ownership.
local key = KEYS[1]
local action, token = ARGV[1], ARGV[2]
if action == 'claim' then
    -- Check this key's primary behind Envoy.
    local memory = redis.call('INFO', 'memory')
    if not string.find(memory, '\nmaxmemory_policy:noeviction\r?\n') then
        return 'unavailable'
    end
end
local state, owner, hash, target, heartbeat = unpack(redis.call(
    'HMGET', key, 'state', 'owner', 'hash', 'target', 'heartbeat'))
local now
if state ~= 'complete' then
    local time = redis.call('TIME')
    now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
end
if action == 'claim' then
    if not state then
        if redis.call('EXISTS', key) == 1 then return 'corrupt' end
        redis.call('HSET', key, 'state','pending','owner',token,'hash',ARGV[3],
                   'target',ARGV[4],'heartbeat',now+5000)
        redis.call('PEXPIRE', key, 86400000)
        return 'new'
    end
    if not hash or not target or not owner then return 'corrupt' end
    if hash ~= ARGV[3] then return 'mismatch' end
    if state == 'pending' then
        if not tonumber(heartbeat) then return 'corrupt' end
        if tonumber(heartbeat) > now then return 'busy' end
        redis.call('HSET', key, 'state','unknown')
        return 'unknown'
    end
    if state == 'unknown' or state == 'platform' then return state end
    if target == '' then return 'unknown' end
    if state == 'complete' then
        if #target ~= 12 then return 'corrupt' end
        local response = redis.call('HGET',key,'response')
        -- A stored value must never grant 'new' or 'retry'.
        if not response or response:sub(1,1) ~= '{' or #response > 1048576 then return 'corrupt' end
        if target == ARGV[4] then return response end
        if target:find('%W') then return 'corrupt' end
        return {target, response}
    end
    if ARGV[4] == '' then return 'gone' end
    if target ~= ARGV[4] then return 'changed' end
    if state ~= 'retryable' or redis.call('HEXISTS',key,'response') == 1 then return 'corrupt' end
    redis.call('HSET',key,'owner',token,'state','pending','heartbeat',now+5000)
    return 'retry'
end
if owner ~= token or redis.call('HEXISTS',key,'response') == 1 then return 'lost' end
if action == 'complete' and (state == 'pending' or state == 'unknown') then
    redis.call('HSET',key,'state','complete','response',ARGV[3])
    return 'ok'
end
if state ~= 'pending' then return 'lost' end
if action == 'release' then
    redis.call('DEL',key)
elseif action == 'heartbeat' then
    redis.call('HSET',key,'heartbeat',now+5000)
elseif action == 'retryable' or action == 'platform' or action == 'unknown' then
    redis.call('HSET',key,'state',action)
else
    return 'invalid'
end
return 'ok'
