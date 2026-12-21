local op, quota, limit, queue = unpack(KEYS)
local action, encoded, keyed, body = unpack(ARGV)
local input = cjson.decode(encoded)
local first = action == 'reserve' or action == 'enqueue'
-- Unkeyed clients do not probe the dedupe index. Refuse accidental overwrite.
if first and keyed == '0' and redis.call('EXISTS',op) == 1 then return 'unknown' end
local saved = {}
if not first or keyed == '1' then saved = read(op) end
if saved.org_id then
    if not matches(saved,input,{'org_id','operation_id','request_hash'}) then return 'mismatch' end
    if first then
        if saved.phase == 'started' then return 'replay:' .. saved.response end
        if saved.phase == 'failed' then return 'failed' end
        if saved.phase == 'authorized' or saved.phase == 'queued' or saved.phase == 'bound' then return 'busy' end
        return 'unknown'
    end
elseif not first then return 'unknown' end

if action == 'rebind' then
    if not matches(saved,input,{'box_id','quota_hold_id','round_id'}) or saved.phase~='bound'
        or uint(input.attempt_no)~=uint(saved.attempt_no)+1 or uint(input.op_rev)~=uint(saved.op_rev)+1
        or saved.hold_id~=body then return 'unknown' end
    write(op,input)
    return 'ok'
end

if action == 'authorize' or action == 'settle' or action == 'failed' or action == 'release' then
    if not matches(saved,input,{'box_id','attempt_no','hold_id','runner_id','quota_hold_id'}) then return 'unknown' end
    if action == 'authorize' then
        if saved.phase ~= 'bound' or saved.op_rev ~= input.op_rev then return 'unknown' end
        redis.call('HSET',op,'phase','authorized','op_rev',decimal(uint(saved.op_rev)+1))
        return 'ok'
    end
    local phase = action == 'settle' and 'started' or action
    if saved.phase == phase then return 'ok' end
    if saved.phase ~= (action == 'release' and 'bound' or 'authorized') then return 'unknown' end
    local q = read(quota)
    local held, used = uint(q.held), uint(q.used)
    local next_rev = decimal(uint(saved.op_rev)+1)
    if held == 0 or (phase == 'started' and used == M) then return 'unknown' end
    redis.call('HSET',quota,'held',decimal(held-1),'used',decimal(used+(phase=='started' and 1 or 0)))
    redis.call('HSET',op,'phase',phase,'op_rev',next_rev,'response',body)
    redis.call('EXPIRE',op,86400)
    return 'ok'
end

local q = read(quota)
local held, used, granted = uint(q.held), uint(q.used), uint(q.granted)
local available = q.quota_version == '1' and held < granted-used
if action == 'enqueue' or action == 'take' or action == 'cancel' then
    local l = read(limit)
    local count = uint(l.queued_count)
    if action == 'enqueue' then
        if not available then return 'quota' end
        if l.limit_version ~= '1' or count >= uint(l.queue_granted) then return 'full' end
        local deadline = uint(input.deadline_ms)
        redis.call('ZADD',queue,deadline,input.operation_id)
        redis.call('HSET',limit,'queued_count',decimal(count+1))
        write(op,input)
        return 'ok'
    end
    if saved.phase ~= 'queued' or saved.box_id ~= input.box_id or saved.op_rev ~= input.op_rev or saved.pod_uid ~= ARGV[5]
        or count == 0 or not redis.call('ZSCORE',queue,input.operation_id) then return 'unknown' end
    local expired = uint(saved.deadline_ms) <= uint(ARGV[6])
    local next_rev = decimal(uint(saved.op_rev)+1)
    redis.call('ZREM',queue,input.operation_id)
    redis.call('HSET',limit,'queued_count',decimal(count-1))
    if action == 'cancel' or expired or not available then
        redis.call('HSET',op,'phase','cancelled','op_rev',next_rev)
        redis.call('EXPIRE',op,86400)
        return action=='cancel' and 'ok' or 'quota'
    end
    input.op_rev=next_rev
    redis.call('HDEL',op,'pod_uid','enqueued_ms')
end
if not available then return 'quota' end
write(op,input)
redis.call('HSET',quota,'held',decimal(held+1))
return 'ok'
