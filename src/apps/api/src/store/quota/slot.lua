local quota, holds, owners, queue, pending, checks = unpack(KEYS)
local step, version, round, grant = unpack(ARGV)
local epoch = redis.call('hget',quota,'round') or '0'
-- Settlement can repair evidence without waiting for a valid plan. Only
-- a full publication can let this slice issue new admissions again.
if step == 'repair' then
    redis.call('hset',quota,'round',epoch,'frozen',1)
    return {epoch,redis.call('hget',quota,'revision') or '0'}
end
if tonumber(epoch) > tonumber(round)
    or tonumber(redis.call('hget',quota,'quota_version') or '0') > tonumber(version) then return {} end
if step == 'freeze' then
    local held = tonumber(redis.call('hget',quota,'held'))
    local used = tonumber(redis.call('hget',quota,'used'))
    local repair = not receipts_match(holds,owners,pending,queue,checks,held,used)
        or (redis.call('exists',queue) == 1 and not tonumber(redis.call('hget',queue,'queued_count')))
    -- A peer may have installed this round without completing publication.
    -- Close a damaged slice again so its receipts can be rebuilt safely.
    if epoch ~= round or repair then
        redis.call('hset',quota,'round',round,'frozen',1)
    end
    return {repair and 0 or (held + used), redis.call('hget',quota,'revision') or '0', repair and 1 or 0}
end
if epoch ~= round then return {} end
if redis.call('hget',quota,'frozen') == '1' then
    if not receipts_match(holds,owners,pending,queue,checks,
        tonumber(redis.call('hget',quota,'held')), tonumber(redis.call('hget',quota,'used'))) then
        return {}
    end
    redis.call('hset',quota,'quota_version',version,'granted',grant,'frozen',0)
end
return {1,0,0}
