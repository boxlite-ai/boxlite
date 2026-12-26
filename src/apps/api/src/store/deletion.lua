-- Check the failed attempt and its release in the current journal's slot.
-- A later heartbeat or a release belonging to another attempt is insufficient.
local attempt, box, ledger, reg = unpack(KEYS)
local id, org, bid, owner, run, terminal, disk, epoch, stream, sender, process, cpu, mem = unpack(ARGV)
local function get(key, field) return redis.call('hget',key,field) end
if get(reg,'runner_process_id') ~= sender or get(ledger,'runner_process_id') ~= sender
    or get(reg,'stream_epoch') ~= stream or get(ledger,'stream_epoch') ~= stream
    or get(ledger,'ledger_epoch') ~= epoch or redis.call('exists',box) ~= 0 then return 0 end
local function field(name) return get(attempt,name) end
if field('state') ~= 'bound' or field('kind') ~= 'Delete' or field('op') ~= id
    or field('org') ~= org or field('box') ~= bid or field('process') ~= process
    or field('owner') ~= owner or field('run') ~= run or field('terminal') ~= terminal
    or field('cpu') ~= cpu or field('mem') ~= mem or field('disk') ~= disk
    or field('residual') ~= '1' or field('released_disk') ~= disk
    or (field('released_launch') or '') == '' then return 0 end
local c,m = field('released_cpu'), field('released_mem')
if not ((c == cpu and m == mem) or (c == '0' and m == '0')) then return 0 end
local seq = tonumber(field('release_seq'))
if not seq or seq > tonumber(get(ledger,'applied_through') or 0) then return 0 end
return seq
