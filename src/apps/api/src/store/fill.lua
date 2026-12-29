-- Compare the exact GET reply (credentials) or generation field (routes).
-- The caller measured the deadline before acquiring a database connection.
local key, kind, expected = KEYS[1], ARGV[1], ARGV[2]
local clock = redis.call('time')
local now = clock[1]*1000 + math.floor(clock[2]/1000)
local ttl = tonumber(ARGV[3]) - now
if ttl <= 0 then return 0 end
-- A value with a short key lifetime must not expose an absent key to
-- another reader that predates invalidation. Readers check expiry as well.
ttl = math.max(ttl, redis.call('pttl', key))
if kind == 'credential' then
    if (redis.call('get',key) or '') ~= expected then return 0 end
    redis.call('set',key,ARGV[4],'PX',ttl)
else
    if (redis.call('hget',key,'generation') or '') ~= expected then return 0 end
    redis.call('hset',key,unpack(ARGV,4))
    redis.call('pexpire',key,ttl)
end
return 1
