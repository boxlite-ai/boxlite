local op, quota, limit, queue = unpack(KEYS)
local action, encoded, keyed, body, pod, now = unpack(ARGV)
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
        if saved.phase == 'cancelled' then return saved.reason or 'unknown' end
        if saved.phase == 'authorized' or saved.phase == 'queued' or saved.phase == 'bound'
            or saved.phase == 'release' then return 'busy' end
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

local binding = {'box_id','attempt_no','hold_id','runner_id'}
if action == 'authorize' or action == 'settle' or action == 'failed' or action == 'release' then
    if not matches(saved,input,binding) then return 'unknown' end
    if action == 'release' and saved.phase == 'release'
        and saved.returned_quota_id == input.quota_hold_id then return 'ok' end
    if saved.quota_hold_id ~= input.quota_hold_id then return 'unknown' end
    if action == 'authorize' then
        if saved.phase ~= 'bound' or saved.op_rev ~= input.op_rev then return 'unknown' end
        redis.call('HSET',op,'phase','authorized','op_rev',decimal(uint(saved.op_rev)+1))
        return 'ok'
    end
    local phase = action == 'settle' and 'started' or action
    if saved.phase == phase then return 'ok' end
    if saved.phase ~= (action == 'release' and 'bound' or 'authorized') then return 'unknown' end
    if action == 'release' and saved.op_rev ~= input.op_rev then return 'unknown' end
    local q = read(quota)
    local held, used = uint(q.held), uint(q.used)
    local next_rev = decimal(uint(saved.op_rev)+1)
    if held == 0 or (phase == 'started' and used == M) then return 'unknown' end
    redis.call('HSET',quota,'held',decimal(held-1),'used',decimal(used+(phase=='started' and 1 or 0)))
    redis.call('HSET',op,'phase',phase,'op_rev',next_rev,'response',body)
    if action == 'release' then
        -- Unresolved until an internal retry or explicit cancellation.
        redis.call('HSET',op,'returned_quota_id',saved.quota_hold_id)
        redis.call('HDEL',op,'quota_hold_id')
    else
        redis.call('EXPIRE',op,86400)
    end
    return 'ok'
end

local q = read(quota)
local held, used, granted = uint(q.held), uint(q.used), uint(q.granted)
local available = q.quota_version == '1' and held < granted-used
if action == 'enqueue' or action == 'requeue' or action == 'take' or action == 'cancel' then
    local l = read(limit)
    local count = uint(l.queued_count)
    if action == 'enqueue' or action == 'requeue' then
        if action == 'requeue' then
            -- The caller verified a terminal closed host record. Fence this
            -- second slot against an intervening attempt or an incomplete refund.
            if saved.phase ~= 'release' or saved.op_rev ~= input.op_rev
                or not matches(saved,input,binding) or saved.quota_hold_id
                or saved.returned_quota_id ~= input.quota_hold_id
                or (saved.origin_pod and saved.origin_pod ~= pod) then return 'unknown' end
            input = {
                phase='queued', op_rev=decimal(uint(saved.op_rev)+1),
                round_id=decimal(uint(saved.round_id)+1), pod_uid=pod, enqueued_ms=now,
                deadline_ms=saved.deadline_ms or input.deadline_ms
            }
        end
        if not available then return 'quota' end
        if l.limit_version ~= '1' or count >= uint(l.queue_granted) then return 'full' end
        local deadline = uint(input.deadline_ms)
        if deadline <= uint(now) then return 'timeout' end
        local id = saved.operation_id or input.operation_id
        if redis.call('ZADD',queue,'NX',deadline,id) ~= 1 then return 'unknown' end
        redis.call('HSET',limit,'queued_count',decimal(count+1))
        if action == 'requeue' then
            redis.call('HDEL',op,'hold_id','runner_id','target_region_id','returned_quota_id','origin_pod','response')
        end
        write(op,input)
        return 'ok'
    end
    if saved.phase ~= 'queued' or saved.box_id ~= input.box_id or saved.op_rev ~= input.op_rev
        or saved.pod_uid ~= pod or count == 0
        or redis.call('ZSCORE',queue,input.operation_id) ~= saved.deadline_ms then return 'unknown' end
    local expired = uint(saved.deadline_ms) <= uint(now)
    local next_rev = decimal(uint(saved.op_rev)+1)
    if action == 'take' and not expired and available then
        if uint(input.attempt_no) ~= uint(saved.attempt_no)+1
            or not matches(saved,input,{'req_cpu_milli','req_mem_mib','req_disk_bytes','required_caps'})
            then return 'unknown' end
        local allowed = false
        for _,region in ipairs(cjson.decode(saved.allowed_regions)) do
            if region == input.target_region_id then allowed = true end
        end
        if not allowed then return 'unknown' end
    end
    redis.call('ZREM',queue,input.operation_id)
    redis.call('HSET',limit,'queued_count',decimal(count-1))
    if action == 'cancel' or expired or not available then
        local reason = action == 'cancel' and 'cancelled' or (expired and 'timeout' or 'quota')
        redis.call('HSET',op,'phase','cancelled','op_rev',next_rev,'reason',reason)
        redis.call('EXPIRE',op,86400)
        return action == 'cancel' and 'ok' or reason
    end
    input = {
        phase='bound', op_rev=next_rev, attempt_no=input.attempt_no,
        quota_hold_id=input.quota_hold_id, target_region_id=input.target_region_id,
        runner_id=input.runner_id, hold_id=input.hold_id, origin_pod=pod
    }
    redis.call('HDEL',op,'pod_uid','enqueued_ms')
end
if not available then return 'quota' end
write(op,input)
redis.call('HSET',quota,'held',decimal(held+1))
return 'ok'
