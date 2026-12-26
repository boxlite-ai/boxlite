local quota, holds, owners, limit, staged_holds, staged_owners, pending, staged_pending, checks = unpack(KEYS)
local round, revision, held, used, waiting, recovered = unpack(ARGV)
if redis.call('hget',quota,'round') ~= round or redis.call('hget',quota,'frozen') ~= '1'
    or (redis.call('hget',quota,'revision') or '0') ~= revision then return -1 end
local count = tonumber(held) + tonumber(waiting)
if -tonumber(redis.call('zscore',checks,pending) or '0') ~= count
    or redis.call('hlen',staged_holds) ~= tonumber(held)
    or redis.call('hlen',staged_owners) ~= tonumber(used)
    or redis.call('hlen',holds) > tonumber(held)
    or tonumber(redis.call('hget',quota,'held') or '0') > tonumber(held)
    or redis.call('hlen',staged_pending) ~= tonumber(recovered)
    or (recovered == '0' and redis.call('hlen',pending) ~= count)
    or (recovered ~= '0' and tonumber(recovered) ~= count) then return 0 end
local function replace(live, staging, count)
    if count == '0' then
        redis.call('del',live)
    else
        redis.call('rename',staging,live)
        redis.call('persist',live)
    end
end
if recovered ~= '0' then replace(pending,staged_pending,recovered) end
replace(holds,staged_holds,held)
replace(owners,staged_owners,used)
index_receipts(checks,owners)
redis.call('hset',quota,'held',held,'used',used)
if redis.call('exists',limit) == 1
    and (tonumber(redis.call('hget',limit,'queued_count')) or -1) < tonumber(waiting) then
    redis.call('hset',limit,'queued_count',waiting)
end
return 1
