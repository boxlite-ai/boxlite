local reg, ledger, seen = unpack(KEYS)
local process, disk, addr, region, stream, seq, ack, cpu, mem, caps, epoch,
    runner, disk_bytes, runtime, rpc = unpack(ARGV)
local prior = redis.call('hget',reg,'process_id')
if prior then
    if redis.call('hget',reg,'disk_identity') ~= disk
        or redis.call('hget',reg,'runner_id') ~= runner
        or redis.call('hget',ledger,'runner_id') ~= runner
        or redis.call('hget',reg,'region_id') ~= region
        or redis.call('hget',ledger,'region_id') ~= region
        or redis.call('hget',reg,'stream_epoch') ~= stream
        or redis.call('hget',ledger,'stream_epoch') ~= stream
        or (prior ~= process and redis.call('sismember',seen,process) == 1)
        or (prior == process and redis.call('hget',reg,'rpc_addr') ~= addr)
    then return {0,0} end
    local through = tonumber(redis.call('hget',ledger,'applied_through'))
    if not through or through < tonumber(ack) or through > tonumber(seq) then return {0,0} end
    ack = through
    if redis.call('hget',ledger,'ledger_epoch') ~= epoch then return {0,0} end
else
    -- Never initialize an empty ledger over a nonempty journal.
    if seq ~= '0' or redis.call('exists',ledger) == 1 then return {0,0} end
    redis.call('hset',ledger,'runner_id',runner,'region_id',region,
        'ledger_epoch',epoch,'stream_epoch',stream,'applied_through',0,
        'allocated_cpu_milli',0,'allocated_mem_mib',0,'allocated_disk_bytes',0,
        'held_cpu_milli',0,'held_mem_mib',0,'held_disk_bytes',0,'holds',0,'revision',0)
end
redis.call('sadd',seen,process)
redis.call('hset',reg,'runner_id',runner,'process_id',process,'disk_identity',disk,'region_id',region,
    'rpc_addr',addr,'stream_epoch',stream,'tag','default','runtime_version',runtime,'rpc_version',rpc,
    'physical_cpu_milli',cpu,'physical_mem_mib',mem,'physical_disk_bytes',disk_bytes,'capabilities',caps)
if prior ~= process then redis.call('hincrby',ledger,'revision',1) end
return {epoch,ack}
