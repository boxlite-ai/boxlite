local reg, ledger = unpack(KEYS)
local runner, process, region, epoch, plan, expected, drain = unpack(ARGV)
local function get(f) return redis.call('hget',reg,f) end
for _,key in ipairs(KEYS) do
    if redis.call('hget',key,'runner_id') ~= runner or redis.call('hget',key,'region_id') ~= region
        or redis.call('hget',key,'runner_process_id') ~= process then return 0 end
end
if redis.call('hget',ledger,'ledger_epoch') ~= epoch or get('retiring') ~= '0'
    or redis.call('hget',ledger,'stream_epoch') ~= get('stream_epoch') then return 0 end
local owner, rev = get('drain_plan_id'), get('control_rev')
-- Redis does not roll back an earlier write when a later increment fails.
local revision = redis.call('hget',ledger,'revision')
if not revision or not string.match(revision,'^[1-9]%d*$')
    or tonumber(revision) >= 9007199254740991 then return 0 end
-- A retry delivers the original decision, including after an RPC timeout.
if owner == plan and get('draining') == drain and tonumber(rev) == tonumber(expected)+1 then
    return rev
end
if rev ~= expected or (drain == '1' and get('draining') ~= '0')
    or (drain == '0' and (get('draining') ~= '1' or owner ~= plan)) then return 0 end
local version = redis.call('hincrby',reg,'control_rev',1)
redis.call('hset',reg,'draining',drain,'drain_plan_id',plan)
redis.call('hincrby',ledger,'revision',1)
return version
