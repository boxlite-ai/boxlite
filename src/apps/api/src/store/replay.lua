-- The TTL belongs to the original claim. An expired heartbeat never grants
-- another submitter ownership, even if the original response arrives late.
local key = KEYS[1]
local action, token = ARGV[1], ARGV[2]
if action == 'claim' then
    -- Envoy routes this script to the primary for this key. Checking a
    -- separate connection could inspect a different shard.
    local memory = redis.call('INFO', 'memory')
    if not string.find(memory, '\nmaxmemory_policy:noeviction\r?\n') then
        return 'unavailable'
    end
end
local state, owner, hash, target, heartbeat = unpack(redis.call(
    'HMGET', key, 'state', 'owner', 'hash', 'target', 'heartbeat'))
local time = redis.call('TIME')
local now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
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
    if ARGV[4] == '' then return 'gone' end
    if target ~= ARGV[4] then return 'changed' end
    if state == 'complete' then
        local response = redis.call('HGET',key,'response')
        -- A damaged payload must not be interpreted as the "new" or "retry"
        -- response that transfers permission to start a command.
        if not response or string.sub(response,1,1) ~= '{' or #response > 1048576 then return 'corrupt' end
        return response
    end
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
