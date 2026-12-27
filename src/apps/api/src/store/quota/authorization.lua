-- Every API can resume an interrupted distribution. Record one immutable
-- vector before opening any slot. Late writers can only replay that vector.
local control = KEYS[1]
local step, version, value, payload = unpack(ARGV)
local current = tonumber(redis.call('hget',control,'version') or '0')
local epoch = redis.call('hget',control,'round') or '0'
if current > tonumber(version) then return '' end
if step == 'begin' then
    -- Collect requesting slices only until this round has a plan. This
    -- preference can move spare grants, but cannot authorise a request.
    local requested = tonumber(value)
    if current == tonumber(version) and redis.call('hget',control,'ready') == '0' then
        local active = tonumber(redis.call('hget',control,'requested') or '0')
        if bit.band(active,requested) == 0 and redis.call('hexists',control,'plan') == 0 then
            redis.call('hset',control,'requested',bit.bor(active,requested))
        end
        return epoch
    end
    local t = redis.call('time')
    local next = math.max(tonumber(epoch)+1,tonumber(t[1])*1000000+tonumber(t[2]))
    if next > 9007199254740991 then return '' end
    epoch = string.format('%.0f',next)
    redis.call('hset',control,'version',version,'round',epoch,'ready',0,'requested',requested)
    redis.call('hdel',control,'plan')
    return epoch
end
local round = value
if epoch ~= round or current ~= tonumber(version) then return '' end
if step == 'publish' then
    redis.call('hsetnx',control,'plan',payload)
    redis.call('hdel',control,'requested')
    return redis.call('hget',control,'plan')
end
if step == 'finish' and redis.call('hexists',control,'plan') == 1 then
    redis.call('hset',control,'ready',1)
    return 'ok'
end
return ''
