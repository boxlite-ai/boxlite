-- Link the receipt to the immutable terminal proof before admitting its
-- Create OCCUPY. A high host-wide acknowledgement alone proves no such link.
local ledger, attempt, box, reg, known = unpack(KEYS)
local epoch, stream, token, id, seq, cpu, mem, disk, residual, release,
    sender, admitted, producer = unpack(ARGV)
local function get(field) return redis.call('hget',attempt,field) end
-- A can admit the job, B finish it during recovery and C replay B's result.
-- Only the current process can send evidence from the registered journal.
if redis.call('hget',ledger,'ledger_epoch') ~= epoch or redis.call('hget',ledger,'stream_epoch') ~= stream
    or redis.call('hget',reg,'runner_process_id') ~= sender or redis.call('hget',reg,'stream_epoch') ~= stream
    or redis.call('hget',ledger,'runner_process_id') ~= sender
    or get('process') ~= admitted or redis.call('sismember',known,producer) ~= 1
    or get('state') ~= 'bound' or get('token') ~= token
    or (get('terminal') and get('terminal') ~= id)
    or (get('expected_seq') and get('expected_seq') ~= seq)
    or (get('occupy_seq') and get('occupy_seq') ~= seq) then return -1 end
if ARGV[14] == 'check' then
    if get('terminal') ~= id or get('expected_seq') ~= seq or get('residual') ~= residual then return -1 end
else
    redis.call('hset',attempt,'terminal',id,'expected_seq',seq,'residual',residual)
end
if seq ~= '0' and get('occupy_seq') ~= seq then return 0 end
if tonumber(get('released_cpu') or 0) < tonumber(cpu)
    or tonumber(get('released_mem') or 0) < tonumber(mem)
    or tonumber(get('released_disk') or 0) < tonumber(disk) then return 0 end
if release == 'prior' then
    if tonumber(get('released_cpu') or 0) ~= 0 or tonumber(get('released_mem') or 0) ~= 0 then return -1 end
    if get('kind') == 'Stop' then
        -- No new event is emitted when Runner already observed the exit.
        local launch = redis.call('hget',box,'launch')
        if not launch or redis.call('hget',box,'released_launch') ~= launch
            or redis.call('hget',box,'owner') ~= get('owner')
            or redis.call('hget',box,'run') ~= get('run')
            or redis.call('hget',box,'cpu') ~= '0'
            or redis.call('hget',box,'mem') ~= '0' then return 0 end
        redis.call('hset',attempt,'released_launch',launch)
    elseif not get('released_launch') then return 0 end
end
return 1
