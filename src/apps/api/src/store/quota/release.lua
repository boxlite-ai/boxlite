-- Only a confirmed Delete can reach this script. The Box identifies one
-- particular candidate even when a client key is reused after expiry.
local holds, owners, quota, creation, pending, queue, checks = unpack(KEYS)
local box, id = unpack(ARGV)
local held = redis.call('hget', holds, box)
local used = redis.call('hget', owners, box)
if (held and held ~= id) or (used and used ~= id) or (held and used) then return 0 end
if not receipts_match(holds,owners,pending,queue,checks,
    tonumber(redis.call('hget',quota,'held')), tonumber(redis.call('hget',quota,'used'))) then
    return -1
end
local revision = redis.call('hget',quota,'revision') or '0'
if not string.match(revision,'^%d+$') or string.format('%.0f',tonumber(revision)) ~= revision
    or tonumber(revision) >= 9007199254740991 then return 0 end
if not held and not used then return 1 end
if held and redis.call('exists', creation) == 0 then return 0 end
if held then
    -- The primary committed before the Create owner settled its grant.
    redis.call('hset', creation, 'deleted', box)
    redis.call('hdel', holds, box)
    redis.call('hdel', pending, id)
    index_receipts(checks,pending)
else
    redis.call('hdel', owners, box)
    index_receipts(checks,owners)
end
redis.call('hset', quota, 'held', redis.call('hlen', holds), 'used', redis.call('hlen', owners))
redis.call('hincrby', quota, 'revision', 1)
return 1
