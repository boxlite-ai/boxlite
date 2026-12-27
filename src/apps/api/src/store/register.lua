local reg, ledger, seen, uncovered = unpack(KEYS)
local encoded, epoch, seq, ack, now, policy, owner = unpack(ARGV)
local h, old, l = cjson.decode(encoded), read(reg), read(ledger)
local process, prior = h.runner_process_id, old.runner_process_id
if prior then
    if not matches(h,old,{'runner_id','project_id','zone','vm_instance_id','data_disk_ref',
                           'region_id','disk_identity','stream_epoch','tag','physical_cpu_milli','physical_mem_mib'})
        or not matches(h,l,{'runner_id','region_id','stream_epoch'})
        or l.runner_process_id ~= prior or l.ledger_epoch ~= epoch
        or redis.call('hlen',uncovered) ~= tonumber(l.uncovered_count)
        or (prior ~= process and (uint(h.boot_seq) <= uint(old.boot_seq)
            or redis.call('sismember',seen,process) == 1))
        or (prior == process and not matches(h,old,{'rpc_addr','capabilities','runtime_version',
            'rpc_version','boot_seq','image_digest','binary_digest','supported_wire_formats'}))
    then return false end
    -- A retry carries the startup configuration. The mounted filesystem can
    -- have grown since the first registration.
    if prior == process then
        if not l.applied_snapshot_seq and h.physical_disk_bytes ~= old.physical_disk_bytes then return false end
        h.physical_disk_bytes = old.physical_disk_bytes
    end
    local through = uint(l.applied_through)
    if through < uint(ack) or through > uint(seq) then return false end
    ack = l.applied_through
    -- A verifier can race a newer stop. Registration never lifts a fence.
    local current, incoming = uint(old.control_rev), uint(h.control_rev)
    if current == 0 or (old.draining ~= '0' and old.draining ~= '1')
        or (old.retiring ~= '0' and old.retiring ~= '1')
        or (current == incoming and not matches(h,old,{'draining','retiring'})) then return false end
    if current > incoming then
        h.control_rev, h.draining, h.retiring = old.control_rev, old.draining, old.retiring
    elseif (old.draining == '1' and h.draining ~= '1') or (old.retiring == '1' and h.retiring ~= '1') then
        return false
    elseif old.draining == '1' and old.drain_plan_id then
        if owner ~= '' and owner ~= old.drain_plan_id then return false end
        owner = old.drain_plan_id
    end
    uint(old.route_until_ms)
    uint(old.last_heartbeat)
    if uint(l.revision) >= M then return false end
else
    -- Never initialize an empty ledger over a nonempty journal.
    if seq ~= '0' or redis.call('exists',reg,ledger,seen,uncovered) ~= 0 then return false end
    redis.call('hset',ledger,'runner_id',h.runner_id,'region_id',h.region_id,
        'ledger_epoch',epoch,'stream_epoch',h.stream_epoch,'applied_through',0,
        'allocated_cpu_milli',0,'allocated_mem_mib',0,'allocated_disk_bytes',0,
        'uncovered_cpu_milli',0,'uncovered_mem_mib',0,'uncovered_count',0,
        'held_cpu_milli',0,'held_mem_mib',0,'held_disk_bytes',0,'holds',0,'revision',0)
    if policy ~= '' then redis.call('hset',ledger,'policy_version',policy) end
end
if old.control_rev ~= h.control_rev then
    if owner ~= '' then h.drain_plan_id = owner else redis.call('hdel',reg,'drain_plan_id') end
end
if prior ~= process or old.control_rev ~= h.control_rev then redis.call('hincrby',ledger,'revision',1) end
if prior ~= process then
    -- Sample numbers are local to the process. The event stream is durable.
    if l.sampled_through then redis.call('hset',ledger,'previous_cut',l.sampled_through) end
    redis.call('hdel',ledger,'applied_snapshot_seq','sampled_through',
        'held_estimate_cpu_milli','held_estimate_mem_mib','held_estimate_disk_bytes')
    redis.call('hset',ledger,'runner_process_id',process)
    h.route_until_ms, h.last_heartbeat = '0','0'
elseif uint(old.route_until_ms) <= uint(now) then
    -- A verified retry allows a new heartbeat to renew the expired route.
    h.route_until_ms = '0'
end
redis.call('sadd',seen,process)
write(reg,h)
return {ack,h.control_rev,h.draining,h.retiring}
